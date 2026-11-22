//! Pending attachment staging and composer-strip rendering.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Align, Box, Button, Orientation, Overflow, Picture, Spinner, Widget};

use crate::event::UiEvent;
use crate::pending::{self, PendingAttachment, PendingState};

use super::AppState;

/// Rebuild the pending-attachment strip above the composer from state.
pub(crate) fn render_pending(me: &Rc<RefCell<AppState>>) {
    render_pending_state(&me.borrow());
}

pub(super) fn render_pending_state(s: &AppState) {
    let Some(main) = &s.main else { return };
    let container = &main.pending_box;
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    let Some(tid) = &s.selected else {
        main.pending_scroll.set_visible(false);
        return;
    };
    let composer = s.composers.get(tid);
    if let Some(composer) = composer {
        for att in composer.pending.items() {
            container.append(&pending_item_widget(
                att,
                composer.previews.get(&att.id),
                tid,
                &s.tx,
            ));
        }
    }
    main.pending_scroll
        .set_visible(composer.is_some_and(|c| !c.pending.is_empty()));
}

pub(super) fn reload_previews(st: &AppState) {
    for (thread_id, composer) in &st.composers {
        for attachment in
            composer.pending.items().iter().filter(|a| {
                pending::is_image_mime(&a.mime) && !composer.previews.contains_key(&a.id)
            })
        {
            let (thread_id, id, bytes, tx) = (
                thread_id.clone(),
                attachment.id,
                attachment.bytes.clone(),
                st.tx.clone(),
            );
            st.rt.spawn(async move {
                match crate::image_decode::on_worker(
                    bytes,
                    crate::image_decode::PREVIEW,
                    tx.scope.clone(),
                )
                .await
                {
                    Ok(pixels) => {
                        let _ = tx.unbounded_send(UiEvent::PreviewLoaded {
                            thread_id,
                            id,
                            pixels,
                        });
                    }
                    Err(reason) => {
                        let _ = tx.unbounded_send(UiEvent::PreviewFailed {
                            thread_id,
                            id,
                            reason,
                        });
                    }
                }
            });
        }
    }
}

/// Stage a clipboard/dropped attachment: enforce Zalo's share limits, add it
/// to the pending list, and decode a preview texture for images. Returns
/// whether the pending strip needs re-rendering.
pub(crate) fn add_pending_attachment(
    st: &mut AppState,
    thread_id: Option<String>,
    name: String,
    mime: String,
    bytes: Vec<u8>,
    max_bytes: u64,
) -> bool {
    let pending_count: usize = st.composers.values().map(|c| c.pending.items().len()).sum();
    if pending_count >= 100 {
        st.set_status("At most 100 attachments can be pending across all conversations");
        return false;
    }
    let pending_bytes: usize = st
        .composers
        .values()
        .flat_map(|c| c.pending.items())
        .map(|a| a.bytes.len())
        .sum();
    if pending_bytes.saturating_add(bytes.len()) > pending::MAX_PENDING_FILE_BYTES as usize {
        st.set_status(
            "Pending attachments exceed the 256 MiB memory budget; send or remove some files first",
        );
        return false;
    }
    // Refuse early when Zalo's share limits would reject the size.
    if let Some(client) = &st.client {
        if let Ok(limits) = client.share_limits() {
            if bytes.len() as u64 > limits.max_bytes() {
                st.set_status(&format!(
                    "'{name}' is {:.1} MB, over the {} MB limit",
                    bytes.len() as f64 / (1024.0 * 1024.0),
                    limits.max_size_mb
                ));
                return false;
            }
        }
    }
    let Some(tid) = thread_id.or_else(|| st.selected.clone()) else {
        st.set_status("Select a conversation before attaching a file");
        return false;
    };
    let composer = st.composers.entry(tid.clone()).or_default();
    let is_image = pending::is_image_mime(&mime);
    match composer.pending.add(name, mime, bytes, max_bytes) {
        Ok(id) => {
            if is_image {
                let bytes = composer
                    .pending
                    .get(id)
                    .expect("new attachment")
                    .bytes
                    .clone();
                let tx = st.tx.clone();
                let thread_id = tid.clone();
                st.rt.spawn(async move {
                    match crate::image_decode::on_worker(
                        bytes,
                        crate::image_decode::PREVIEW,
                        tx.scope.clone(),
                    )
                    .await
                    {
                        Ok(pixels) => {
                            let _ = tx.unbounded_send(UiEvent::PreviewLoaded {
                                thread_id,
                                id,
                                pixels,
                            });
                        }
                        Err(reason) => {
                            let _ = tx.unbounded_send(UiEvent::PreviewFailed {
                                thread_id,
                                id,
                                reason,
                            });
                        }
                    }
                });
            }
            st.selected.as_deref() == Some(&tid)
        }
        Err(e) => {
            st.set_status(&e);
            false
        }
    }
}

/// One pending attachment in the composer strip: a 72×72 thumbnail (image
/// preview, or a mime-type icon for other files) with a remove button, a
/// spinner while uploading, and an error frame on failure.
pub(crate) fn pending_item_widget(
    att: &PendingAttachment,
    texture: Option<&gtk4::gdk::Texture>,
    thread_id: &str,
    tx: &crate::session_scope::Sender,
) -> Box {
    let thumb: Widget = match texture {
        Some(t) => {
            let pic = Picture::for_paintable(t);
            pic.set_content_fit(gtk4::ContentFit::Cover);
            pic.set_size_request(72, 72);
            pic.add_css_class("pending-thumb");
            pic.set_overflow(Overflow::Hidden);
            pic.upcast()
        }
        None => {
            let icon = gtk4::Image::from_icon_name(pending::mime_icon(&att.mime));
            icon.set_pixel_size(32);
            icon.set_size_request(72, 72);
            icon.set_halign(Align::Center);
            icon.set_valign(Align::Center);
            icon.add_css_class("pending-thumb");
            icon.upcast()
        }
    };

    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&thumb));

    if matches!(att.state, PendingState::Uploading) {
        let spinner = Spinner::new();
        spinner.set_halign(Align::Center);
        spinner.set_valign(Align::Center);
        spinner.start();
        overlay.add_overlay(&spinner);
    }

    let remove = Button::from_icon_name("window-close-symbolic");
    remove.add_css_class("flat");
    remove.add_css_class("circular");
    remove.add_css_class("pending-remove");
    remove.set_halign(Align::End);
    remove.set_valign(Align::Start);
    remove.set_tooltip_text(Some("Remove"));
    let id = att.id;
    let thread_id = thread_id.to_string();
    let tx = tx.clone();
    remove.connect_clicked(move |_| {
        let _ = tx.unbounded_send(UiEvent::RemovePending {
            thread_id: thread_id.clone(),
            id,
        });
    });
    overlay.add_overlay(&remove);

    let frame = Box::new(Orientation::Vertical, 0);
    if matches!(att.state, PendingState::Failed(_)) {
        frame.add_css_class("pending-failed");
        if let PendingState::Failed(reason) = &att.state {
            frame.set_tooltip_text(Some(&format!(
                "Upload failed: {reason} — press Send to retry, or remove"
            )));
        }
    } else {
        frame.set_tooltip_text(Some(&att.name));
    }
    frame.append(&overlay);
    frame
}
