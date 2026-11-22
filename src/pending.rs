//! Pending composer attachments (clipboard images) and the pure rules around
//! them: which clipboard mime types count as an image, what file name an image
//! is sent under, size caps and the pending list itself. No GTK here —
//! everything is unit-testable without a display.

/// Hard cap when reading an image off the clipboard (32 MiB). Larger payloads
/// are refused before they are buffered, so a huge clipboard cannot stall the
/// UI or exhaust memory.
pub const MAX_CLIPBOARD_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// Hard cap when reading a copied/dropped file into memory (256 MiB, matching
/// the attachment download limit). The file's size is known from its metadata
/// before reading, so oversized files are refused without buffering them.
pub const MAX_PENDING_FILE_BYTES: u64 = 256 * 1024 * 1024;

fn readers() -> std::sync::Arc<tokio::sync::Semaphore> {
    static READERS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    READERS
        .get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
        .clone()
}

pub async fn read_permit() -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    readers()
        .acquire_owned()
        .await
        .map_err(|_| "attachment reader stopped".into())
}

pub fn try_read_permit() -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    readers()
        .try_acquire_owned()
        .map_err(|_| "Attachment readers are busy; try again shortly".into())
}

/// Whether a MIME type should use a decoded image preview rather than the
/// generic symbolic file icon.
pub fn is_image_mime(mime: &str) -> bool {
    mime.to_ascii_lowercase().starts_with("image/")
}

/// A symbolic icon for a pending attachment's mime type, used when there is no
/// preview texture (non-image files).
pub fn mime_icon(mime: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.starts_with("image/") {
        "image-x-generic-symbolic"
    } else if m.starts_with("video/") {
        "video-x-generic-symbolic"
    } else if m.starts_with("audio/") {
        "audio-x-generic-symbolic"
    } else {
        "text-x-generic-symbolic"
    }
}

/// Clipboard mime types we accept as images, in the order we prefer them.
/// PNG and JPEG are the guaranteed ones (every GDK image loader handles them);
/// WebP is included because Zalo sends WebP photos and GDK ships a WebP
/// loader on most distros.
pub const CLIPBOARD_IMAGE_MIMES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// Pick the best clipboard image mime type out of the formats the clipboard
/// advertises. `available` is the clipboard's mime type list. Returns the
/// first of [`CLIPBOARD_IMAGE_MIMES`] that is present, or `None` when the
/// clipboard holds no image (then a normal text paste must happen instead).
pub fn clipboard_image_mime(available: &[String]) -> Option<&'static str> {
    CLIPBOARD_IMAGE_MIMES
        .iter()
        .copied()
        .find(|m| available.iter().any(|a| a.eq_ignore_ascii_case(m)))
}

/// The file name a clipboard image is uploaded under. The extension picks the
/// upload kind in zca-rs (`png`/`jpeg`/`webp` are all photos), so it must
/// match the actual mime type.
pub fn clipboard_image_name(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    let ext = match lower.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        other => {
            // Unknown image type: keep the subtype if it looks like an
            // extension, otherwise fall back to png (the bytes are decoded
            // by GDK anyway; the name only steers the upload kind).
            let sub = other.rsplit('/').next().unwrap_or("png");
            if !sub.is_empty()
                && sub
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '+')
            {
                sub
            } else {
                "png"
            }
        }
    };
    format!("clipboard.{ext}")
}

/// Lifecycle of one pending attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingState {
    /// Read from the clipboard, waiting to be sent.
    Ready,
    /// Upload in flight.
    Uploading,
    /// The last upload attempt failed; the item stays so it can be retried or
    /// removed manually.
    Failed(String),
}

/// One image waiting in the composer.
#[derive(Debug, Clone)]
pub struct PendingAttachment {
    pub id: u64,
    /// File name the upload is sent under (extension picks the kind).
    pub name: String,
    /// Clipboard mime type the bytes came in as.
    pub mime: String,
    /// The raw image bytes, kept until the upload succeeds or the item is
    /// removed — no temporary file is written.
    pub bytes: std::sync::Arc<[u8]>,
    pub state: PendingState,
}

/// The composer's pending attachment list: insertion order, unique ids,
/// capped length. Pure data.
#[derive(Debug, Default)]
pub struct PendingList {
    items: Vec<PendingAttachment>,
    next_id: u64,
    max_items: usize,
}

impl PendingList {
    pub fn new(max_items: usize) -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
            max_items: max_items.max(1),
        }
    }

    /// Add a pending attachment. Refused when the list is full or the payload
    /// is over `max_bytes`; the id of the new item is returned on success.
    pub fn add(
        &mut self,
        name: String,
        mime: String,
        bytes: Vec<u8>,
        max_bytes: u64,
    ) -> Result<u64, String> {
        if self.items.len() >= self.max_items {
            return Err(format!(
                "At most {} attachments can be pending",
                self.max_items
            ));
        }
        if bytes.is_empty() {
            return Err("The attachment is empty".into());
        }
        if bytes.len() as u64 > max_bytes {
            return Err(format!(
                "The attachment is {} MiB, over the {} MiB limit",
                bytes.len() / (1024 * 1024),
                max_bytes / (1024 * 1024)
            ));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(PendingAttachment {
            id,
            name,
            mime,
            bytes: bytes.into(),
            state: PendingState::Ready,
        });
        Ok(id)
    }

    /// Remove an item (its remove button). True when it existed.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|a| a.id != id);
        self.items.len() != before
    }

    /// Mark an item uploading / failed / ready again.
    pub fn set_state(&mut self, id: u64, state: PendingState) -> bool {
        match self.items.iter_mut().find(|a| a.id == id) {
            Some(a) => {
                a.state = state;
                true
            }
            None => false,
        }
    }

    pub fn get(&self, id: u64) -> Option<&PendingAttachment> {
        self.items.iter().find(|a| a.id == id)
    }

    pub fn items(&self) -> &[PendingAttachment] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Ids of the items that still need sending (ready or previously failed).
    pub fn unsent_ids(&self) -> Vec<u64> {
        self.items
            .iter()
            .filter(|a| !matches!(a.state, PendingState::Uploading))
            .map(|a| a.id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn image_mime_prefers_png_then_jpeg_then_webp() {
        assert_eq!(
            clipboard_image_mime(&mimes(&["text/plain", "image/jpeg", "image/png"])),
            Some("image/png")
        );
        assert_eq!(
            clipboard_image_mime(&mimes(&["text/html", "image/jpeg"])),
            Some("image/jpeg")
        );
        assert_eq!(
            clipboard_image_mime(&mimes(&["image/webp", "text/plain"])),
            Some("image/webp")
        );
        // Case-insensitive match.
        assert_eq!(
            clipboard_image_mime(&mimes(&["IMAGE/PNG"])),
            Some("image/png")
        );
    }

    #[test]
    fn text_only_clipboard_has_no_image_mime() {
        assert_eq!(
            clipboard_image_mime(&mimes(&["text/plain", "UTF8_STRING"])),
            None
        );
        assert_eq!(clipboard_image_mime(&mimes(&[])), None);
        assert_eq!(
            clipboard_image_mime(&mimes(&["text/html", "text/uri-list"])),
            None,
            "a copied link is not an image"
        );
    }

    #[test]
    fn clipboard_name_matches_mime_extension() {
        assert_eq!(clipboard_image_name("image/png"), "clipboard.png");
        assert_eq!(clipboard_image_name("image/jpeg"), "clipboard.jpg");
        assert_eq!(clipboard_image_name("image/jpg"), "clipboard.jpg");
        assert_eq!(clipboard_image_name("image/webp"), "clipboard.webp");
        assert_eq!(
            clipboard_image_name("image/x-unknown"),
            "clipboard.x-unknown"
        );
        assert_eq!(clipboard_image_name("image/"), "clipboard.png");
    }

    #[test]
    fn pending_list_adds_removes_and_caps() {
        let mut l = PendingList::new(2);
        let a = l
            .add(
                "clipboard.png".into(),
                "image/png".into(),
                vec![1, 2, 3],
                MAX_CLIPBOARD_IMAGE_BYTES,
            )
            .unwrap();
        let b = l
            .add(
                "clipboard.jpg".into(),
                "image/jpeg".into(),
                vec![4],
                MAX_CLIPBOARD_IMAGE_BYTES,
            )
            .unwrap();
        assert_ne!(a, b);
        assert_eq!(l.items.len(), 2);
        assert!(
            l.add(
                "c.png".into(),
                "image/png".into(),
                vec![5],
                MAX_CLIPBOARD_IMAGE_BYTES
            )
            .is_err(),
            "cap reached"
        );
        assert!(l.remove(a));
        assert!(!l.remove(a), "already gone");
        assert_eq!(l.items.len(), 1);
        assert!(
            l.add(
                "c.png".into(),
                "image/png".into(),
                vec![5],
                MAX_CLIPBOARD_IMAGE_BYTES
            )
            .is_ok(),
            "room again"
        );
    }

    #[test]
    fn pending_list_rejects_empty_and_oversize() {
        let mut l = PendingList::new(4);
        assert!(l
            .add(
                "c.png".into(),
                "image/png".into(),
                vec![],
                MAX_CLIPBOARD_IMAGE_BYTES
            )
            .is_err());
        let big = vec![0u8; MAX_CLIPBOARD_IMAGE_BYTES as usize + 1];
        let err = l
            .add(
                "c.png".into(),
                "image/png".into(),
                big,
                MAX_CLIPBOARD_IMAGE_BYTES,
            )
            .unwrap_err();
        assert!(err.contains("over the"), "{err}");
        assert!(l.is_empty());
    }

    #[test]
    fn unsent_ids_skip_uploading_items() {
        let mut l = PendingList::new(4);
        let a = l
            .add(
                "a.png".into(),
                "image/png".into(),
                vec![1],
                MAX_CLIPBOARD_IMAGE_BYTES,
            )
            .unwrap();
        let b = l
            .add(
                "b.png".into(),
                "image/png".into(),
                vec![2],
                MAX_CLIPBOARD_IMAGE_BYTES,
            )
            .unwrap();
        let c = l
            .add(
                "c.png".into(),
                "image/png".into(),
                vec![3],
                MAX_CLIPBOARD_IMAGE_BYTES,
            )
            .unwrap();
        l.set_state(b, PendingState::Uploading);
        l.set_state(c, PendingState::Failed("boom".into()));
        assert_eq!(l.unsent_ids(), vec![a, c]);
        assert!(!l.set_state(999, PendingState::Ready));
        l.items.clear();
        assert!(l.is_empty());
    }

    #[test]
    fn mime_icon_picks_a_symbolic_icon() {
        assert!(is_image_mime("image/png"));
        assert!(is_image_mime("IMAGE/JPEG"));
        assert!(!is_image_mime("application/pdf"));
        assert_eq!(mime_icon("image/png"), "image-x-generic-symbolic");
        assert_eq!(mime_icon("VIDEO/MP4"), "video-x-generic-symbolic");
        assert_eq!(mime_icon("audio/ogg"), "audio-x-generic-symbolic");
        assert_eq!(mime_icon("application/pdf"), "text-x-generic-symbolic");
        assert_eq!(mime_icon("text/plain"), "text-x-generic-symbolic");
    }

    #[test]
    fn file_attachments_can_use_a_larger_cap_than_images() {
        let mut l = PendingList::new(4);
        // 40 MiB: over the image cap, fine for a file.
        let big = vec![0u8; 40 * 1024 * 1024];
        assert!(l
            .add(
                "big.png".into(),
                "image/png".into(),
                big.clone(),
                MAX_CLIPBOARD_IMAGE_BYTES
            )
            .is_err());
        assert!(l
            .add(
                "big.png".into(),
                "image/png".into(),
                big,
                MAX_PENDING_FILE_BYTES
            )
            .is_ok());
    }
}
