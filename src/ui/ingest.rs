//! Attachment ingestion from drag-and-drop and copied files.
//!
//! Everything funnels into the same pending-attachment pipeline as clipboard
//! images: bytes are read asynchronously (never on the GTK main thread),
//! capped, and handed to the UI event loop as `UiEvent::ClipboardFile` /
//! `UiEvent::ClipboardImage`. No temporary files are written — the bytes stay
//! in memory until upload or removal.

use gtk4::gdk::{self, DragAction};
use gtk4::prelude::*;
use gtk4::{gio, glib, DropTarget, Widget};

use crate::event::UiEvent;
use crate::pending;

type Tx = crate::session_scope::Sender;

/// Install a drop target on the window: dropping files (from a file manager)
/// or an image (screenshot tools) queues them as pending attachments.
pub fn install_drop_target(window: &Widget, sender: impl Fn() -> Option<Tx> + 'static) {
    let drop = DropTarget::builder().actions(DragAction::COPY).build();
    drop.set_types(&[gdk::FileList::static_type(), gdk::Texture::static_type()]);
    drop.connect_drop(move |_, value, _, _| {
        let Some(tx) = sender() else { return false };
        if let Ok(files) = value.get::<gdk::FileList>() {
            for file in files.files() {
                ingest_file(file, tx.clone());
            }
            return true;
        }
        if let Ok(texture) = value.get::<gdk::Texture>() {
            ingest_texture(texture, tx.clone());
            return true;
        }
        false
    });
    window.add_controller(drop);
}

/// Read a dropped/copied file: query its metadata first (so oversized files
/// are refused before reading), then stream the bytes in 1 MiB chunks with a
/// hard cap. All async; the main thread never blocks.
pub fn ingest_file(file: gio::File, tx: Tx) {
    tx.clone().spawn_local(async move {
        let result = async {
            let _permit = pending::read_permit().await?;
            let info = file
                .query_info_future(
                    "standard::display-name,standard::content-type,standard::size",
                    gio::FileQueryInfoFlags::NONE,
                    glib::Priority::DEFAULT,
                )
                .await
                .map_err(|e| e.message().to_string())?;
            let name = {
                let n = info.display_name().to_string();
                if n.is_empty() {
                    file.basename()
                        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| "attachment".to_string())
                } else {
                    n
                }
            };
            let mime = info
                .content_type()
                .map(|m| m.to_string())
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let size = info.size().max(0) as u64;
            if size > pending::MAX_PENDING_FILE_BYTES {
                return Err(format!(
                    "'{name}' is {} MiB, over the {} MiB limit",
                    size / (1024 * 1024),
                    pending::MAX_PENDING_FILE_BYTES / (1024 * 1024)
                ));
            }
            let stream = file
                .read_future(glib::Priority::DEFAULT)
                .await
                .map_err(|e| e.message().to_string())?;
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
                if buf.len() as u64 > pending::MAX_PENDING_FILE_BYTES {
                    return Err(format!(
                        "'{name}' is over the {} MiB limit",
                        pending::MAX_PENDING_FILE_BYTES / (1024 * 1024)
                    ));
                }
            }
            Ok::<_, String>((name, mime, buf))
        }
        .await;

        match result {
            Ok((name, mime, bytes)) => {
                let _ = tx.unbounded_send(UiEvent::ClipboardFile { name, mime, bytes });
            }
            Err(e) => {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not attach the file: {e}"),
                });
            }
        }
    });
}

/// Materialize a dropped image texture: encode it to PNG on a worker thread
/// (encoding can take a moment for large screenshots, so keep it off the main
/// loop), then stage the bytes like a pasted clipboard image.
pub fn ingest_texture(texture: gdk::Texture, tx: Tx) {
    if let Err(reason) = crate::image_decode::validate_dimensions(
        texture.width() as u32,
        texture.height() as u32,
        crate::image_decode::MESSAGE,
    ) {
        let _ = tx.unbounded_send(UiEvent::Notice {
            text: format!("Could not attach dropped image: {reason}"),
        });
        return;
    }
    let scope = tx.scope.clone();
    let permit = match pending::try_read_permit() {
        Ok(permit) => permit,
        Err(reason) => {
            let _ = tx.unbounded_send(UiEvent::Notice { text: reason });
            return;
        }
    };
    std::thread::spawn(move || {
        let _permit = permit;
        if scope.is_cancelled() {
            return;
        }
        let bytes = texture.save_to_png_bytes().to_vec();
        if bytes.len() as u64 > pending::MAX_CLIPBOARD_IMAGE_BYTES {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!(
                    "The dropped image is over {} MiB",
                    pending::MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
                ),
            });
            return;
        }
        let _ = tx.unbounded_send(UiEvent::ClipboardImage {
            name: "dropped.png".to_string(),
            mime: "image/png".to_string(),
            bytes,
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("zalogtk-ingest-{}-{name}", std::process::id()))
    }

    use crate::ui::test_support::{pump_until, run_gtk_test};

    #[test]
    fn reads_a_small_file_and_stages_its_bytes() {
        run_gtk_test(|| {
            let path = temp_path("small.txt");
            std::fs::write(&path, b"hello attachment").unwrap();
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();
            let tx: Tx = tx.into();

            ingest_file(gio::File::for_path(&path), tx);
            let mut event = None;
            pump_until(|| match rx.try_recv() {
                Ok(ev) => {
                    event = Some(ev);
                    true
                }
                Err(_) => false,
            });

            match event.expect("file ingestion event") {
                UiEvent::ClipboardFile { name, mime, bytes } => {
                    assert_eq!(name, path.file_name().unwrap().to_string_lossy());
                    assert!(mime.starts_with("text/"));
                    assert_eq!(bytes, b"hello attachment");
                }
                _ => panic!("expected ClipboardFile"),
            }
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn rejects_an_oversized_file_from_metadata_before_reading_it() {
        run_gtk_test(|| {
            let path = temp_path("oversized.bin");
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(pending::MAX_PENDING_FILE_BYTES + 1).unwrap();
            drop(file);
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();
            let tx: Tx = tx.into();

            ingest_file(gio::File::for_path(&path), tx);
            let mut event = None;
            pump_until(|| match rx.try_recv() {
                Ok(ev) => {
                    event = Some(ev);
                    true
                }
                Err(_) => false,
            });

            match event.expect("oversize notice") {
                UiEvent::Notice { text } => {
                    assert!(text.contains("over the 256 MiB limit"), "{text}");
                }
                _ => panic!("expected Notice"),
            }
            assert!(rx.try_recv().is_err(), "no file bytes should be staged");
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn dropped_texture_is_encoded_as_a_png_attachment() {
        run_gtk_test(|| {
            const PNG_1PX: [u8; 67] = [
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
                0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
                0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
                0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ];
            let texture =
                gdk::Texture::from_bytes(&glib::Bytes::from(&PNG_1PX[..])).expect("decode 1px png");
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();
            let tx: Tx = tx.into();

            ingest_texture(texture, tx);
            let mut event = None;
            pump_until(|| match rx.try_recv() {
                Ok(ev) => {
                    event = Some(ev);
                    true
                }
                Err(_) => false,
            });

            match event.expect("texture ingestion event") {
                UiEvent::ClipboardImage { name, mime, bytes } => {
                    assert_eq!(name, "dropped.png");
                    assert_eq!(mime, "image/png");
                    assert!(!bytes.is_empty());
                }
                _ => panic!("expected ClipboardImage"),
            }
        });
    }
}
