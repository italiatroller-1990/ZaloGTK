//! Clipboard attachments: Ctrl+V and right-click Paste in the composer.
//!
//! A global-scope shortcut controller on the main window watches for Ctrl+V,
//! and the entry's own `paste-clipboard` signal covers the right-click menu's
//! Paste item. Both run the same check: when the composer has focus and the
//! clipboard advertises an image mime type or a file list (files copied in a
//! file manager), the content is read asynchronously (never blocking the main
//! thread), kept in memory and added to the pending attachment list; the key
//! event / signal is consumed so no binary data ever reaches the text entry.
//! When the clipboard holds neither, the event propagates and the entry's
//! normal text paste runs unchanged.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::gdk::{self, Key, ModifierType};
use gtk4::prelude::*;
use gtk4::{
    glib, CallbackAction, Entry, KeyvalTrigger, Shortcut, ShortcutController, ShortcutScope, Widget,
};

use crate::event::UiEvent;
use crate::pending;
use crate::ui::ingest;
use crate::ui::AppState;

type Tx = crate::session_scope::Sender;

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
        let Some(tx) = me.borrow().composer_sender() else {
            return glib::Propagation::Proceed;
        };
        if try_handle_clipboard(&tx, &display.clipboard()) {
            glib::Propagation::Stop
        } else {
            // No image or files on the clipboard: let the entry paste text.
            glib::Propagation::Proceed
        }
    });

    let shortcut = Shortcut::new(
        Some(KeyvalTrigger::new(Key::v, ModifierType::CONTROL_MASK)),
        Some(action),
    );
    controller.add_shortcut(shortcut);
    window.add_controller(controller);
}

/// Intercept the entry's `paste-clipboard` signal (right-click menu → Paste,
/// and the entry's own Ctrl+V binding when our global shortcut propagated).
/// When we stage an attachment, the signal emission is stopped so the entry
/// never inserts binary data; otherwise text pasting proceeds normally.
pub fn install_paste_signal(me: &Rc<RefCell<AppState>>, entry: &Entry) {
    let me = me.clone();
    install_paste_provider(entry, move || me.borrow().composer_sender());
}

#[cfg(test)]
fn install_paste_signal_tx(tx: &Tx, entry: &Entry) {
    let tx = tx.clone();
    install_paste_provider(entry, move || Some(tx.clone()));
}

fn install_paste_provider(entry: &Entry, sender: impl Fn() -> Option<Tx> + 'static) {
    let Some(delegate) = entry
        .delegate()
        .and_then(|editable| editable.downcast::<gtk4::Text>().ok())
    else {
        return;
    };
    delegate.connect_local("paste-clipboard", false, move |args| {
        let text = args[0].get::<gtk4::Text>().ok()?;
        let display = gdk::Display::default()?;
        let tx = sender()?;
        if try_handle_clipboard(&tx, &display.clipboard()) {
            glib::signal_stop_emission_by_name(&text, "paste-clipboard");
        }
        None
    });
}

/// Check the clipboard for attachable content and start reading it.
/// Returns true when something was claimed (image or file list).
fn try_handle_clipboard(tx: &Tx, clipboard: &gdk::Clipboard) -> bool {
    let formats = clipboard.formats();
    let available: Vec<String> = formats.mime_types().iter().map(|m| m.to_string()).collect();
    if let Some(mime) = pending::clipboard_image_mime(&available) {
        read_clipboard_image(tx, clipboard, mime);
        return true;
    }
    // Files copied in a file manager advertise the GdkFileList GType. A bare
    // text/uri-list is NOT treated as a file (copying a link in a browser
    // would otherwise become an attachment).
    if formats.contains_type(gdk::FileList::static_type()) {
        read_clipboard_files(tx, clipboard);
        return true;
    }
    false
}

/// Read the clipboard image asynchronously and hand the raw bytes to the UI
/// event loop. The stream is read in 1 MiB chunks with a hard size cap, so a
/// huge clipboard payload cannot stall the main thread or exhaust memory.
fn read_clipboard_image(tx: &Tx, clipboard: &gdk::Clipboard, mime: &'static str) {
    let tx = tx.clone();
    let read = clipboard.read_future(&[mime], glib::Priority::DEFAULT);
    tx.clone().spawn_local(async move {
        let result = async {
            let _permit = pending::read_permit().await?;
            let (stream, actual_mime) = read.await.map_err(|e| e.message().to_string())?;
            let mut buf: Vec<u8> = Vec::new();
            loop {
                let chunk = stream
                    .read_bytes_future(1024 * 1024, glib::Priority::DEFAULT)
                    .await
                    .map_err(|e| e.message().to_string())?;
                if chunk.is_empty() {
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

/// Read a copied file list off the clipboard and ingest each file (metadata
/// check + capped async read) into the pending attachment pipeline.
fn read_clipboard_files(tx: &Tx, clipboard: &gdk::Clipboard) {
    let tx = tx.clone();
    let read = clipboard.read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT);
    tx.clone().spawn_local(async move {
        match read.await {
            Ok(value) => match value.get::<gdk::FileList>() {
                Ok(files) => {
                    for file in files.files() {
                        ingest::ingest_file(file, tx.clone());
                    }
                }
                Err(_) => {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: "Could not read the copied files from the clipboard".to_string(),
                    });
                }
            },
            Err(e) => {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not read the clipboard files: {}", e.message()),
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1x1 transparent PNG.
    const PNG_1PX: [u8; 67] = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    use crate::ui::test_support::{pump_until, run_gtk_test};

    /// Text on the clipboard must reach the entry unchanged (paste not
    /// consumed), and an image on the clipboard must be consumed and staged
    /// as a ClipboardImage event without touching the entry's text.
    #[test]
    fn text_paste_flows_through_and_image_paste_is_staged() {
        run_gtk_test(|| {
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();
            let tx: Tx = tx.into();
            let entry = Entry::new();
            let win = gtk4::Window::new();
            win.set_child(Some(&entry));
            win.present();
            super::install_paste_signal_tx(&tx, &entry);
            let display = gdk::Display::default().expect("default display");
            let clipboard = display.clipboard();

            // 1) Plain text clipboard: the entry's own paste must run.
            clipboard.set_text("hello zalo");
            entry.set_text("");
            entry
                .delegate()
                .unwrap()
                .emit_by_name::<()>("paste-clipboard", &[]);
            pump_until(|| entry.text() == "hello zalo");
            assert_eq!(
                entry.text().as_str(),
                "hello zalo",
                "text paste must not be consumed"
            );
            assert!(
                rx.try_recv().is_err(),
                "no attachment event for a text clipboard"
            );

            // 2) Image clipboard: consumed, staged as an event, entry untouched.
            let tex =
                gdk::Texture::from_bytes(&glib::Bytes::from(&PNG_1PX[..])).expect("decode 1px png");
            clipboard.set_texture(&tex);
            entry.set_text("");
            entry
                .delegate()
                .unwrap()
                .emit_by_name::<()>("paste-clipboard", &[]);
            let mut got = None;
            pump_until(|| match rx.try_recv() {
                Ok(ev) => {
                    got = Some(ev);
                    true
                }
                _ => false,
            });
            match got.expect("a ClipboardImage event should arrive") {
                UiEvent::ClipboardImage { name, mime, bytes } => {
                    assert!(name.ends_with(".png"), "name: {name}");
                    assert_eq!(mime, "image/png");
                    assert!(!bytes.is_empty());
                }
                _ => panic!("expected ClipboardImage"),
            }
            assert_eq!(
                entry.text().as_str(),
                "",
                "image bytes must never enter the text entry"
            );
        });
    }

    #[test]
    fn copied_file_list_is_staged_as_a_file_attachment() {
        run_gtk_test(|| {
            let path = std::env::temp_dir()
                .join(format!("zalogtk-clipboard-file-{}.txt", std::process::id()));
            std::fs::write(&path, b"copied file").unwrap();
            let file = gtk4::gio::File::for_path(&path);
            let files = gdk::FileList::from_array(&[file]);
            let value = glib::Value::from(files);
            let provider = gdk::ContentProvider::for_value(&value);
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();
            let tx: Tx = tx.into();
            let display = gdk::Display::default().expect("default display");
            let clipboard = display.clipboard();
            clipboard
                .set_content(Some(&provider))
                .expect("set file list");

            assert!(try_handle_clipboard(&tx, &clipboard));
            let mut event = None;
            pump_until(|| match rx.try_recv() {
                Ok(ev) => {
                    event = Some(ev);
                    true
                }
                Err(_) => false,
            });
            match event.expect("copied file event") {
                UiEvent::ClipboardFile { name, bytes, .. } => {
                    assert_eq!(name, path.file_name().unwrap().to_string_lossy());
                    assert_eq!(bytes, b"copied file");
                }
                _ => panic!("expected ClipboardFile"),
            }
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn empty_and_unsupported_clipboards_are_not_claimed() {
        run_gtk_test(|| {
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();
            let tx: Tx = tx.into();
            let display = gdk::Display::default().expect("default display");
            let clipboard = display.clipboard();

            clipboard.set_text("");
            assert!(!try_handle_clipboard(&tx, &clipboard));

            clipboard.set_text("https://example.com/not-an-attachment");
            assert!(!try_handle_clipboard(&tx, &clipboard));
            assert!(rx.try_recv().is_err());
        });
    }
}

#[cfg(test)]
mod override_probe {
    use gtk4::gio;
    use gtk4::prelude::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn probe_action_group_overrides_class_action() {
        crate::ui::test_support::run_gtk_test(|| {
            let entry = gtk4::Entry::new();
            let win = gtk4::Window::new();
            win.set_child(Some(&entry));
            win.present();
            let fired = Rc::new(Cell::new(false));
            let f2 = fired.clone();
            let group = gio::SimpleActionGroup::new();
            let action = gio::SimpleAction::new("paste", None);
            action.connect_activate(move |_, _| f2.set(true));
            group.add_action(&action);
            entry.insert_action_group("clipboard", Some(&group));
            entry.set_text("abc");
            let ok = entry.activate_action("clipboard.paste", None);
            println!(
                "activate_action returned {ok:?}, override fired = {}",
                fired.get()
            );
            assert!(
                fired.get(),
                "inserted group must take precedence over the class action"
            );
        });
    }
}
