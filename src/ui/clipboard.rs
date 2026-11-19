//! Clipboard image attachments: Ctrl+V in the composer.
//!
//! A global-scope shortcut controller on the main window watches for Ctrl+V.
//! When the composer entry has focus and the clipboard advertises an image
//! mime type, the image is read asynchronously (never blocking the main
//! thread), kept in memory and added to the pending attachment list; the key
//! event is consumed so no binary data ever reaches the text entry. When the
//! clipboard holds no image, the shortcut propagates and the entry's normal
//! text paste runs unchanged.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::gdk::{self, Key, ModifierType};
use gtk4::prelude::*;
use gtk4::{
    glib, CallbackAction, Entry, KeyvalTrigger, Shortcut, ShortcutController, ShortcutScope, Widget,
};

use crate::event::UiEvent;
use crate::pending;
use crate::ui::AppState;

/// Install the Ctrl+V handler on `window`, scoped to `entry` (the composer).
pub fn install_paste_shortcut(me: &Rc<RefCell<AppState>>, window: &Widget, entry: &Entry) {
    let controller = ShortcutController::new();
    controller.set_scope(ShortcutScope::Global);

    let me = me.clone();
    let entry = entry.clone();
    let action = CallbackAction::new(move |widget, _args| {
        // Only the composer: everywhere else Ctrl+V keeps its normal meaning.
        if !(entry.is_focus() || entry.has_focus()) {
            return glib::Propagation::Proceed;
        }
        let _ = widget;
        let Some(display) = gdk::Display::default() else {
            return glib::Propagation::Proceed;
        };
        let clipboard = display.clipboard();
        let formats = clipboard.formats();
        let available: Vec<String> = formats.mime_types().iter().map(|m| m.to_string()).collect();
        let Some(mime) = pending::clipboard_image_mime(&available) else {
            // No image on the clipboard: let the entry paste text normally.
            return glib::Propagation::Proceed;
        };
        read_clipboard_image(&me, &clipboard, mime);
        glib::Propagation::Stop
    });

    let shortcut = Shortcut::new(
        Some(KeyvalTrigger::new(Key::v, ModifierType::CONTROL_MASK)),
        Some(action),
    );
    controller.add_shortcut(shortcut);
    window.add_controller(controller);
}

/// Read the clipboard image asynchronously and hand the raw bytes to the UI
/// event loop. The stream is read in 1 MiB chunks with a hard size cap, so a
/// huge clipboard payload cannot stall the main thread or exhaust memory.
fn read_clipboard_image(
    me: &Rc<RefCell<AppState>>,
    clipboard: &gdk::Clipboard,
    mime: &'static str,
) {
    let tx = me.borrow().tx.clone();
    let read = clipboard.read_future(&[mime], glib::Priority::DEFAULT);
    glib::MainContext::default().spawn_local(async move {
        let result = async {
            let (stream, actual_mime) = read.await.map_err(|e| e.message().to_string())?;
            let mut buf: Vec<u8> = Vec::new();
            loop {
                let chunk = stream
                    .read_bytes_future(1024 * 1024, glib::Priority::DEFAULT)
                    .await
                    .map_err(|e| e.message().to_string())?;
                if chunk.len() == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk);
                if buf.len() as u64 > pending::MAX_CLIPBOARD_IMAGE_BYTES {
                    return Err(format!(
                        "the clipboard image is over {} MiB",
                        pending::MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
                    ));
                }
            }
            Ok::<_, String>((actual_mime.to_string(), buf))
        }
        .await;

        match result {
            Ok((mime, bytes)) => {
                let name = pending::clipboard_image_name(&mime);
                let _ = tx.unbounded_send(UiEvent::ClipboardImage { name, mime, bytes });
            }
            Err(e) => {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not read the clipboard image: {e}"),
                });
            }
        }
    });
}
