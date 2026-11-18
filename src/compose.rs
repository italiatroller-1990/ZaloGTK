//! Pure composer-side logic: upload planning against Zalo's share limits,
//! quote metadata for replies, recall eligibility and duplicate-upload
//! protection. No GTK here — everything is unit-testable without a display.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use zca_rust::{Content, ShareLimits, UploadKind, ZaloMessage};

/// What will be sent for a chosen file, after the local pre-flight checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadPlan {
    /// The file on disk.
    pub path: PathBuf,
    /// How zca-rs will send it (picked by extension, as `send_attachment` does).
    pub kind: UploadKind,
    /// The name Zalo will show.
    pub file_name: String,
    /// Size in bytes.
    pub size: u64,
}

impl UploadPlan {
    /// A short human label for progress feedback ("photo", "GIF", "file").
    pub fn kind_label(&self) -> &'static str {
        match self.kind {
            UploadKind::Image => "photo",
            UploadKind::Gif => "GIF",
            _ => "file",
        }
    }
}

/// Classify a picked file and check it against Zalo's share limits *before*
/// anything is uploaded. `limits` is `None` when the login settings carry no
/// `sharefile` block; then only the local checks run (zca-rs would refuse the
/// send later, with a less clear error).
pub fn plan_upload(path: &Path, limits: Option<&ShareLimits>) -> Result<UploadPlan, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("{} has no file name", path.display()))?;
    let ext = Path::new(&file_name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let kind = UploadKind::of_extension(&ext);
    if let Some(l) = limits {
        if meta.len() == 0 {
            return Err(format!("{file_name} is empty"));
        }
        if meta.len() > l.max_bytes() {
            return Err(format!(
                "{file_name} is {} MB, over the {} MB limit",
                meta.len() / (1024 * 1024),
                l.max_size_mb
            ));
        }
        // zca-rs does not apply the extension blacklist on the GIF path.
        if kind != UploadKind::Gif
            && l.restricted_ext
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&ext))
        {
            return Err(format!("Files of type .{ext} are not allowed"));
        }
    }
    Ok(UploadPlan {
        path: path.to_path_buf(),
        kind,
        file_name,
        size: meta.len(),
    })
}

/// Tracks uploads in flight so the same file cannot be sent twice by accident
/// (double-click on the paperclip, or picking the same file again while the
/// first upload is still running).
#[derive(Debug, Default)]
pub struct UploadGuard {
    in_flight: HashSet<PathBuf>,
}

impl UploadGuard {
    /// Try to start an upload of `path`. False when one is already running.
    pub fn try_begin(&mut self, path: &Path) -> bool {
        self.in_flight.insert(path.to_path_buf())
    }

    /// An upload of `path` ended (success, failure or cancellation).
    pub fn finish(&mut self, path: &Path) {
        self.in_flight.remove(path);
    }

    /// Whether any upload is running (the attach button is disabled then).
    pub fn is_busy(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// How many uploads are running.
    pub fn len(&self) -> usize {
        self.in_flight.len()
    }
}

/// Collapse whitespace and truncate to `max_chars` characters (with an
/// ellipsis) for one-line previews.
pub fn excerpt(text: &str, max_chars: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// A one-line description of any message content, for quote cards, reply
/// banners and sidebar previews ("[Photo]", "[Sticker]", the text, …).
pub fn content_excerpt(content: &Content) -> String {
    use zca_rust::AttachmentKind;
    match content {
        Content::Text(t) => excerpt(t, 120),
        Content::Sticker(_) => "[Sticker]".into(),
        Content::Gif(_) => "[GIF]".into(),
        Content::Attachment(a) => match a.kind {
            AttachmentKind::Image => "[Photo]".into(),
            AttachmentKind::Video => "[Video]".into(),
            AttachmentKind::Audio => "[Voice message]".into(),
            AttachmentKind::File => a
                .card
                .title
                .as_deref()
                .map(|t| format!("[File] {t}"))
                .unwrap_or_else(|| "[File]".into()),
            _ => "[Attachment]".into(),
        },
        Content::Link(c) => c.title.as_deref().unwrap_or("[Link]").to_string(),
        Content::Call {
            duration_secs: Some(s),
        } => format!("[Call] {}:{:02}", s / 60, s % 60),
        Content::Call { .. } => "[Call]".into(),
        Content::Notice { title } => format!("[{title}]"),
        _ => "[Unsupported message]".into(),
    }
}

/// The (sender, excerpt) a reply banner or quote card shows for `m`.
pub fn quote_preview(m: &ZaloMessage) -> (String, String) {
    let sender = if m.is_self {
        "You".to_string()
    } else if m.d_name.is_empty() {
        m.uid_from.clone()
    } else {
        m.d_name.clone()
    };
    (sender, content_excerpt(&m.content))
}

/// The zca-rs `Quote` for the local echo of a reply to `m`. Only the fields
/// Zalo's quote card needs are filled; the full reference goes to
/// `Client::send_quote` via `ZaloMessage::reference()`.
pub fn build_quote(m: &ZaloMessage) -> zca_rust::Quote {
    zca_rust::Quote {
        owner_id: Some(m.uid_from.clone()),
        from_name: Some(if m.is_self {
            "You".to_string()
        } else {
            m.d_name.clone()
        }),
        text: match &m.content {
            Content::Text(t) => Some(t.clone()),
            _ => None,
        },
        msg_id: Some(m.msg_id.clone()),
        cli_msg_id: Some(m.cli_msg_id.clone()),
    }
}

/// Whether the logged-in user may recall `m`: only their own messages, and
/// only ones with a server-assigned global id (a message that was never
/// accepted has nothing to undo). `undo()` needs the global id; the client
/// id may be empty for messages restored from the cache.
pub fn can_recall(m: &ZaloMessage) -> bool {
    m.is_self && !m.msg_id.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use zca_rust::ThreadType;

    fn limits() -> ShareLimits {
        ShareLimits {
            max_files: 20,
            max_size_mb: 1,
            chunk_size: 4,
            restricted_ext: vec!["exe".into(), "bat".into()],
        }
    }

    fn tmp_file(name: &str, bytes: usize) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zalogtk-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, vec![b'x'; bytes]).unwrap();
        p
    }

    #[test]
    fn upload_plan_classifies_by_extension() {
        let jpg = tmp_file("photo.JPG", 10);
        let gif = tmp_file("anim.gif", 10);
        let pdf = tmp_file("doc.pdf", 10);
        assert_eq!(plan_upload(&jpg, None).unwrap().kind, UploadKind::Image);
        assert_eq!(plan_upload(&gif, None).unwrap().kind, UploadKind::Gif);
        assert_eq!(plan_upload(&pdf, None).unwrap().kind, UploadKind::File);
        assert_eq!(plan_upload(&pdf, None).unwrap().file_name, "doc.pdf");
    }

    #[test]
    fn upload_plan_rejects_oversize_empty_and_restricted_files() {
        let big = tmp_file("big.png", 2 * 1024 * 1024);
        let err = plan_upload(&big, Some(&limits())).unwrap_err();
        assert!(err.contains("over the 1 MB limit"), "{err}");

        let empty = tmp_file("empty.png", 0);
        assert!(plan_upload(&empty, Some(&limits()))
            .unwrap_err()
            .contains("empty"));

        let exe = tmp_file("virus.exe", 10);
        let err = plan_upload(&exe, Some(&limits())).unwrap_err();
        assert!(err.contains("not allowed"), "{err}");

        // The blacklist does not apply to GIFs (zca-rs behavior).
        let gif = tmp_file("ok.gif", 10);
        assert!(plan_upload(&gif, Some(&limits())).is_ok());

        // Without limits only the local checks run.
        assert!(plan_upload(&big, None).is_ok());
        assert!(plan_upload(&exe, None).is_ok());
    }

    #[test]
    fn upload_plan_rejects_missing_files_and_directories() {
        let missing = Path::new("/nonexistent/definitely-not-here.png");
        assert!(plan_upload(missing, None).is_err());
        let dir = std::env::temp_dir();
        assert!(plan_upload(&dir, None).unwrap_err().contains("not a file"));
    }

    #[test]
    fn upload_guard_prevents_duplicate_uploads() {
        let mut g = UploadGuard::default();
        let p = tmp_file("a.png", 1);
        assert!(g.try_begin(&p));
        assert!(!g.try_begin(&p), "same file twice is refused");
        assert!(g.is_busy());
        assert_eq!(g.len(), 1);
        let other = tmp_file("b.png", 1);
        assert!(
            g.try_begin(&other),
            "a different file may upload in parallel"
        );
        g.finish(&p);
        assert!(g.is_busy());
        assert!(
            g.try_begin(&p),
            "after finishing, the file may be sent again"
        );
        g.finish(&p);
        g.finish(&other);
        assert!(!g.is_busy());
    }

    #[test]
    fn excerpt_collapses_whitespace_and_truncates() {
        assert_eq!(excerpt("hello   world\nagain", 100), "hello world again");
        assert_eq!(excerpt("abcdef", 3), "abc…");
        assert_eq!(excerpt("abc", 3), "abc");
        assert_eq!(excerpt("", 5), "");
    }

    fn msg(id: &str, text: &str, is_self: bool) -> ZaloMessage {
        let raw = json!({
            "uidFrom": if is_self { "me1" } else { "friend1" },
            "idTo": if is_self { "friend1" } else { "me1" },
            "msgId": id, "cliMsgId": format!("c{id}"), "ts": 100, "msgType": "webchat",
            "dName": if is_self { "" } else { "Friend" },
            "content": text,
        });
        ZaloMessage::from_json(&raw, ThreadType::User, "me1").unwrap()
    }

    #[test]
    fn quote_preview_shows_sender_and_excerpt() {
        let (sender, body) = quote_preview(&msg("1", "hello there", false));
        assert_eq!(sender, "Friend");
        assert_eq!(body, "hello there");
        let (sender, _) = quote_preview(&msg("2", "hi", true));
        assert_eq!(sender, "You");
    }

    #[test]
    fn build_quote_carries_ids_and_text() {
        let m = msg("42", "quoted text", false);
        let q = build_quote(&m);
        assert_eq!(q.msg_id.as_deref(), Some("42"));
        assert_eq!(q.cli_msg_id.as_deref(), Some("c42"));
        assert_eq!(q.owner_id.as_deref(), Some("friend1"));
        assert_eq!(q.text.as_deref(), Some("quoted text"));
        assert_eq!(q.from_name.as_deref(), Some("Friend"));
    }

    #[test]
    fn recall_is_allowed_only_for_own_messages_with_a_server_id() {
        assert!(can_recall(&msg("1", "mine", true)));
        assert!(!can_recall(&msg("1", "theirs", false)), "not ours");
        let mut no_id = msg("1", "mine", true);
        no_id.msg_id = String::new();
        assert!(!can_recall(&no_id), "no server id yet");
    }
}
