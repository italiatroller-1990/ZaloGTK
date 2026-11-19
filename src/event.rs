//! UI-facing events, produced by tokio tasks and consumed on the GTK main loop.

use zca_rust::{Client, ThreadType, ZaloMessage};

pub enum UiEvent {
    // QR login progress
    QrGenerated {
        png: Vec<u8>,
    },
    QrScanned {
        display_name: String,
    },
    QrExpired,
    QrFailed {
        reason: String,
    },

    // Session lifecycle
    /// Login finished (QR or saved cookies) and the session is usable.
    Ready {
        client: Client,
        uid: String,
    },
    /// A saved session existed but is expired/unusable; a QR login is needed.
    SessionExpired,
    SessionFailed {
        reason: String,
    },
    /// An update for the login window's status line (what the background
    /// task is currently doing, e.g. keyring vs QR).
    LoginStatus {
        text: String,
    },

    // Contacts
    Contacts {
        friends: Vec<(String, String)>,
        groups: Vec<(String, String)>,
    },

    // History + realtime
    History {
        thread_type: ThreadType,
        messages: Vec<ZaloMessage>,
    },
    HistoryFailed {
        thread_type: ThreadType,
    },
    Message(Box<ZaloMessage>),
    Undo {
        thread_id: String,
        msg_id: Option<String>,
    },
    /// One of our messages reached someone's device.
    Delivered {
        thread_id: String,
        msg_id: String,
    },
    /// Someone saw our messages.
    Seen {
        thread_id: String,
        msg_ids: Vec<String>,
    },
    /// A reaction was put on (None code = taken off) a message.
    Reaction {
        thread_id: String,
        msg_id: String,
        user_id: String,
        icon_code: Option<String>,
    },

    // Connection state / misc
    Connected,
    Reconnecting {
        attempt: u32,
    },
    ListenerStopped {
        reason: String,
    },
    Notice {
        text: String,
    },

    // Local SQLite cache
    /// Cached conversations found at startup (thread id, type, last activity,
    /// read cursor).
    CacheConversations {
        convs: Vec<crate::db::StoredConversation>,
    },
    /// A conversation's cached messages, restored from disk.
    ThreadCacheLoaded {
        thread_id: String,
        messages: Vec<crate::db::StoredMessage>,
    },

    // Reply and composer controls
    SetReplyingTo(Box<ZaloMessage>),
    ClearReplyingTo,
    /// A text send succeeded; the composer can be cleared.
    SendSucceeded {
        text: String,
    },
    /// A text send failed; restore the draft if the composer is unchanged.
    SendFailed {
        draft: String,
        reason: String,
    },

    // Sending attachments & stickers
    /// A file was picked in the file dialog and passed the local checks.
    SendAttachment {
        path: std::path::PathBuf,
    },
    /// An upload started (progress feedback on).
    UploadStarted {
        path: std::path::PathBuf,
        label: String,
    },
    /// An upload finished, successfully or not (progress feedback off).
    UploadDone {
        path: std::path::PathBuf,
        result: Result<String, String>,
    },
    SendSticker(Box<zca_rust::Sticker>),
    StickerSearchResults(Vec<zca_rust::Sticker>),
    StickerSearchFailed {
        keyword: String,
        reason: String,
    },

    // Group details panel
    GroupInfoLoaded {
        thread_id: String,
        info: Box<zca_rust::GroupInfo>,
        members: Vec<zca_rust::Member>,
    },
    GroupInfoFailed {
        thread_id: String,
        reason: String,
    },

    // Loaded image bytes for a message bubble
    ImageLoaded {
        msg_id: String,
        url: String,
        bytes: Vec<u8>,
    },
    /// An image download failed; the request is removed from tracking so it
    /// can be retried when the row is rebuilt.
    ImageFailed {
        msg_id: String,
        url: String,
        reason: String,
    },
    /// An attachment was saved to disk.
    FileSaved {
        msg_id: String,
        path: String,
    },
    /// An attachment download failed.
    FileSaveFailed {
        msg_id: String,
        reason: String,
    },

    // Clipboard image attachments
    /// An image was read off the system clipboard (Ctrl+V in the composer).
    /// `bytes` are the raw image bytes; the UI decodes the preview texture.
    ClipboardImage {
        name: String,
        mime: String,
        bytes: Vec<u8>,
    },
    /// A pending attachment upload succeeded; remove it from the composer.
    AttachmentSent {
        id: u64,
        file_name: String,
    },
    /// A pending attachment upload failed; the item stays pending.
    AttachmentSendFailed {
        id: u64,
        reason: String,
    },
    /// The user removed a pending attachment from the composer strip.
    RemovePending {
        id: u64,
    },
    /// The user clicked a failed image in a message row to retry the download.
    RetryImage {
        msg_id: String,
        url: String,
    },
}
