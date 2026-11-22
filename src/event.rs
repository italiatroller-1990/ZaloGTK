//! UI-facing events, produced by tokio tasks and consumed on the GTK main loop.

use zca_rust::{Client, ThreadType, ZaloMessage};

pub enum UiEvent {
    Conversation {
        thread_id: String,
        event: Box<UiEvent>,
    },
    /// Every production event is stamped by the sender that owns its session.
    Session {
        generation: u64,
        event: Box<UiEvent>,
    },
    RetryLogin,
    LogoutFailed {
        reason: String,
    },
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
    /// Authentication installs a fresh scope before any account work starts.
    ActivateSession {
        uid: String,
        sender: crate::session_scope::Sender,
        shutdown: tokio::sync::watch::Sender<bool>,
        activated: tokio::sync::oneshot::Sender<Vec<crate::session_scope::Scope>>,
    },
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
        avatars: Vec<(String, Option<String>)>,
    },
    CacheRestored(Box<crate::account_cache::AccountCache>),
    OpenOffline,

    // New conversations
    /// Look up a Zalo user by phone number.
    FindUser {
        phone: String,
    },
    /// The phone lookup finished. `None` means no account was found.
    UserFound {
        user: Option<zca_rust::UserBasic>,
    },
    UserLookupFailed {
        reason: String,
    },
    /// Open a direct chat with a found user.
    OpenDirect {
        uid: String,
        name: String,
    },
    /// Send a friend request to a found user.
    SendFriendRequest {
        uid: String,
        message: String,
    },
    FriendRequestFinished {
        reason: String,
    },
    /// Create a group with the selected member uids.
    CreateGroup {
        name: Option<String>,
        members: Vec<String>,
        avatar_path: Option<std::path::PathBuf>,
    },
    GroupCreated {
        group_id: String,
        name: String,
        avatar_error: Option<String>,
    },
    GroupCreationFailed {
        reason: String,
    },

    // History + realtime
    History {
        request_id: u64,
        thread_type: ThreadType,
        messages: Vec<ZaloMessage>,
    },
    HistoryFailed {
        request_id: u64,
        thread_type: ThreadType,
    },
    HistoryStored {
        request_id: u64,
        thread_type: ThreadType,
        messages: Vec<ZaloMessage>,
        checkpoint: Option<crate::db::HistoryState>,
        cache_error: Option<String>,
    },
    HistoryTimeout {
        request_id: u64,
        thread_type: ThreadType,
    },
    Message(Box<ZaloMessage>),
    Undo {
        thread_id: String,
        msg_id: Option<String>,
        cli_msg_id: Option<String>,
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
    RetryRecovery,
    ViewChanged,
    Connected,
    Disconnected {
        reason: String,
    },
    Reconnecting {
        attempt: u32,
    },
    ListenerStopped {
        reason: String,
        terminal: bool,
    },
    Notice {
        text: String,
    },

    // Local SQLite cache
    /// Cached conversations found at startup (thread id, type, last activity,
    /// read cursor).
    /// A conversation's cached messages, restored from disk.
    ThreadCacheLoaded {
        generation: u64,
        thread_id: String,
        messages: Vec<crate::db::StoredMessage>,
    },
    OlderCacheLoaded {
        generation: u64,
        thread_id: String,
        messages: Vec<crate::db::StoredMessage>,
    },
    ThreadCacheFailed {
        generation: u64,
        thread_id: String,
        reason: String,
    },
    MessageStored {
        thread_id: String,
        msg_id: String,
        metadata: Vec<crate::db::StoredConversation>,
        saved: bool,
        notification: Option<Box<ZaloMessage>>,
    },
    CacheMetadata(Vec<crate::db::StoredConversation>),
    SearchResults {
        request_id: u64,
        thread_id: String,
        result: Result<Vec<crate::db::StoredMessage>, String>,
    },
    JumpToMessage {
        thread_id: String,
        msg_id: String,
    },
    WindowLoaded {
        request_id: u64,
        thread_id: String,
        request: crate::db::WindowRequest,
        result: Result<Vec<crate::db::StoredMessage>, String>,
    },

    // Reply and composer controls
    SetReplyingTo(Box<ZaloMessage>),
    /// Forward a received message into another conversation (text only; the
    /// Zalo Web protocol carries text in forwards). Opens the target picker.
    ForwardMessage(Box<ZaloMessage>),
    /// Forward target chosen: send the text into that conversation.
    ForwardTo {
        message: Box<ZaloMessage>,
        to_tid: String,
        to_ttype: ThreadType,
    },
    /// A text send succeeded; the composer can be cleared.
    SendSucceeded {
        thread_id: String,
        send_id: u64,
    },
    /// A text send failed; restore the draft if the composer is unchanged.
    SendFailed {
        thread_id: String,
        send_id: u64,
        reason: String,
    },

    // Sending attachments & stickers
    /// A file was picked in the file dialog and passed the local checks.
    SendAttachment {
        path: std::path::PathBuf,
    },
    SendSticker(Box<zca_rust::Sticker>),
    StickerSearchResults {
        request_id: u64,
        result: Result<Vec<zca_rust::Sticker>, String>,
    },
    RecentStickersLoaded(Vec<zca_rust::Sticker>),
    StickerSent(Box<zca_rust::Sticker>),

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

    // Decoded still image or animation frames for a message bubble
    ImageLoaded {
        view_generation: u64,
        msg_id: String,
        url: String,
        image: crate::image_decode::MessageImage,
    },
    OpenPhoto {
        msg_id: String,
        url: String,
    },
    PhotoLoaded {
        pixels: crate::image_decode::Pixels,
    },
    /// The full-size photo could not be fetched (offline, expired URL); the
    /// UI opens the conversation's cached thumbnail instead.
    PhotoFailed {
        msg_id: String,
        url: String,
        reason: String,
    },
    PreviewLoaded {
        thread_id: String,
        id: u64,
        pixels: crate::image_decode::Pixels,
    },
    PreviewFailed {
        thread_id: String,
        id: u64,
        reason: String,
    },
    /// An image download failed; the request is removed from tracking so it
    /// can be retried when the row is rebuilt.
    ImageFailed {
        view_generation: u64,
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
    /// A file was copied to the clipboard (file manager) or dropped onto the
    /// window; its bytes were read asynchronously and are staged in memory.
    ClipboardFile {
        name: String,
        mime: String,
        bytes: Vec<u8>,
    },
    /// A pending attachment upload succeeded; remove it from the composer.
    AttachmentSent {
        thread_id: String,
        id: u64,
        file_name: String,
    },
    /// A pending attachment upload failed; the item stays pending.
    AttachmentSendFailed {
        thread_id: String,
        id: u64,
        reason: String,
    },
    /// The user removed a pending attachment from the composer strip.
    RemovePending {
        thread_id: String,
        id: u64,
    },
    /// In-app playback: a voice message or video was downloaded to a
    /// temporary file and can now be played.
    MediaReady {
        msg_id: String,
        path: String,
        is_video: bool,
    },
    /// In-app playback failed to download or store the media.
    MediaFailed {
        msg_id: String,
        reason: String,
    },
    /// The user clicked a failed image in a message row to retry the download.
    RetryImage {
        msg_id: String,
        url: String,
    },
}
