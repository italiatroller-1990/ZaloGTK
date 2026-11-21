//! Pending attachment staging and composer-strip rendering.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{glib, Align, Box, Button, Orientation, Overflow, Picture, Spinner, Widget};

use crate::event::UiEvent;
use crate::pending::{self, PendingAttachment, PendingState};

use super::AppState;

/// Rebuild the pending-attachment strip above the composer from state.
pub(crate) fn render_pending(me: &Rc<RefCell<AppState>>) {
    let s = me.borrow();
    let Some(main) = &s.main else { return };
    let container = main.pending_box.clone();
    let scroll = main.pending_scroll.clone();
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    for att in s.pending.items() {
        let texture = s.pending_textures.get(&att.id);
        container.append(&pending_item_widget(att, texture, &s.tx));
    }
    scroll.set_visible(!s.pending.is_empty());
}

/// Stage a clipboard/dropped attachment: enforce Zalo's share limits, add it
/// to the pending list, and decode a preview texture for images. Returns
/// whether the pending strip needs re-rendering.
pub(crate) fn add_pending_attachment(
    st: &mut AppState,
    name: String,
    mime: String,
    bytes: Vec<u8>,
    max_bytes: u64,
) -> bool {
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
    let is_image = pending::is_image_mime(&mime);
    match st.pending.add(name, mime, bytes, max_bytes) {
        Ok(id) => {
            // Decode the preview texture once, keep it with the item.
            if is_image {
                if let Some(att) = st.pending.get(id) {
                    if let Ok(tex) =
                        gtk4::gdk::Texture::from_bytes(&glib::Bytes::from_owned(att.bytes.clone()))
                    {
                        st.pending_textures.insert(id, tex);
                    }
                }
            }
            true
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
    tx: &futures_channel::mpsc::UnboundedSender<UiEvent>,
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
    let tx = tx.clone();
    remove.connect_clicked(move |_| {
        let _ = tx.unbounded_send(UiEvent::RemovePending { id });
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
