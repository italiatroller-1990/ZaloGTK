//! UI-facing events, produced by tokio tasks and consumed on the GTK main loop.

use zca_rust::{Client, ThreadType, ZaloMessage};

pub enum UiEvent {
    // QR login progress
    QrGenerated { png: Vec<u8> },
    QrScanned { display_name: String },
    QrExpired,
    QrFailed { reason: String },

    // Session lifecycle
    /// Login finished (QR or saved cookies) and the session is usable.
    Ready { client: Client, uid: String },
    /// A saved session existed but is expired/unusable; a QR login is needed.
    SessionExpired,
    SessionFailed { reason: String },

    // Contacts
    Contacts { friends: Vec<(String, String)>, groups: Vec<(String, String)> },

    // History + realtime
    History { thread_type: ThreadType, messages: Vec<ZaloMessage> },
    HistoryFailed { thread_type: ThreadType },
    Message(Box<ZaloMessage>),
    Undo { thread_id: String, msg_id: Option<String> },

    // Connection state / misc
    Connected,
    Reconnecting { attempt: u32 },
    ListenerStopped { reason: String },
    Notice { text: String },

    // Local SQLite cache
    /// Cached conversations found at startup (thread id, type code, last activity).
    CacheConversations { convs: Vec<(String, u8, i64)> },
    /// A conversation's cached messages, restored from disk.
    ThreadCacheLoaded { thread_id: String, messages: Vec<crate::db::StoredMessage> },

    // Loaded image bytes for a message bubble
    ImageLoaded { msg_id: String, bytes: Vec<u8> },
}
