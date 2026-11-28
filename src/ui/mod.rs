//! The GTK side: the application state, event handling and message rendering.

pub mod avatars;
mod cache_io;
pub mod chat_status;
pub mod clipboard;
pub mod composer;
pub mod dialogs;
mod history_io;
mod history_view;
pub mod ingest;
pub mod login;
pub mod mainwin;
pub mod media;
pub mod message_rows;
pub mod new_chat;
pub mod pending_ui;
pub mod sidebar;
mod sticker_picker;
#[cfg(test)]
pub(crate) mod test_support;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{glib, Adjustment, Button, Stack, Widget};
use zca_rust::{Client, ThreadType, ZaloMessage};

use crate::db::{self, Db, StoredMessage};
use crate::event::UiEvent;
use crate::history::{HistoryStore, ReqKind};
use crate::model::{Receipt, Thread};
use crate::pending::{self, PendingState};
use crate::tasks;
use chat_status::ChatStatus;
use login::LoginUi;
use mainwin::{DisplayNames, MainUi};
use media::ImageSlot;
use message_rows::{message_row, RowCtx, RowDeco, SaveTarget};
use new_chat::NewChatDialog;
use sidebar::{conv_row, conv_row_content, Conversation, Sidebar};

/// A scroll position this close to the top of the message list counts as
/// "the user wants older messages".
const SCROLL_TOP_PX: f64 = 30.0;
/// Pages fetched automatically when a conversation is opened; deeper history
/// loads on scroll-up (bounded by the global type budget).
const AUTO_OPEN_PAGES: u32 = 3;
/// How many cached messages a conversation restores from disk.
const CACHE_RESTORE_LIMIT: u32 = 200;
pub struct AppState {
    app: gtk4::Application,
    tx: crate::session_scope::Sender,
    rt: crate::session_scope::Runtime,
    login: Option<LoginUi>,
    main: Option<MainUi>,
    new_chat: Option<NewChatDialog>,
    client: Option<Client>,
    own_uid: String,
    cache_uid: String,
    cache_generation: u64,
    connected: bool,
    friends: DisplayNames,
    avatars: Rc<RefCell<avatars::AvatarStore>>,
    groups: DisplayNames,
    cached_contacts: Option<crate::contacts::Snapshot>,
    recalls: Vec<db::Recall>,
    history_requests: HashMap<ThreadType, u64>,
    cache_exhausted: HashSet<String>,
    convs: Vec<Conversation>,
    threads: HashMap<String, Thread>,
    /// Cached conversation metadata (last activity, read cursor) for threads
    /// whose messages are still on disk only.
    cached_meta: HashMap<String, (ThreadType, i64, i64)>,
    /// Local-only conversation flags (muted, pinned) by thread id. Persisted
    /// in the cache's conversations table; applied to notifications and the
    /// sidebar order.
    conv_flags: HashMap<String, (bool, bool)>,
    /// Threads whose disk restore is running.
    cache_loading: HashSet<String>,
    selected: Option<String>,
    /// Sidebar filter text (lowercased, empty = everything).
    search: String,
    /// In-conversation search query (lowercased, None = show everything).
    chat_search: Option<String>,
    recent_stickers: crate::stickers::RecentStickers,
    recent_stickers_loaded: bool,
    sticker_request: u64,
    sticker_keyword: String,
    sticker_scope: crate::session_scope::Scope,
    search_request: u64,
    search_scope: crate::session_scope::Scope,
    window_request: u64,
    window_loading: bool,
    view_start: usize,
    view_latest: bool,
    jump_anchor: Option<String>,
    image_requests: HashSet<String>,
    image_generation: u64,
    image_scope: crate::session_scope::Scope,
    /// Downloaded image textures, keyed by "msg_id:url". Survives chat
    /// rebuilds so returning to a conversation shows images instantly.
    image_cache: crate::texture_cache::TextureCache<media::CachedImage>,
    /// Image slots of the currently displayed chat, by msg id.
    image_rows: HashMap<String, Vec<ImageSlot>>,
    auxiliary_windows: Vec<glib::WeakRef<gtk4::Window>>,
    /// "Save" buttons of the currently displayed chat, by msg id.
    save_buttons: HashMap<String, Button>,
    composers: HashMap<String, crate::composer_state::ComposerState>,
    restoring_composer: Rc<std::cell::Cell<bool>>,

    // ---- history paging (zca-rs history() is global per thread type) ----
    /// One global page request per thread type at a time, per-conversation
    /// budgets and page cursors; the pure logic lives in `history`.
    history: HistoryStore,
    /// Oldest message id of the last fetched page, per thread type.
    history_cursor: HashMap<ThreadType, String>,
    history_watermarks: HashMap<ThreadType, i64>,
    durable_history: HashMap<ThreadType, db::HistoryState>,
    history_cache_failed: HashSet<ThreadType>,
    catchups: HashMap<ThreadType, crate::history::Catchup>,

    // ---- local SQLite cache ----
    db: Option<Arc<Db>>,

    // ---- background task control ----
    /// Set on application shutdown; listener and its reconnect loop watch it.
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    retired_scopes: Vec<crate::session_scope::Scope>,

    // ---- incremental chat rendering ----
    /// Thread currently rendered in the chat view.
    chat_selected: Option<String>,
    /// Message ids already rendered, in display order.
    chat_rendered: Vec<String>,
    /// Decoration signature (receipts + reactions) of the rendered rows;
    /// a change forces a re-render of those decorations.
    chat_sig: u64,
    /// True while the sidebar is being rebuilt (programmatic selection changes).
    suppress_selection: Arc<AtomicBool>,
}

impl AppState {
    pub fn new(
        app: gtk4::Application,
        tx: impl Into<crate::session_scope::Sender>,
        rt: tokio::runtime::Handle,
        db: Option<Db>,
        shutdown: tokio::sync::watch::Sender<bool>,
    ) -> Self {
        let tx = tx.into();
        let rt = crate::session_scope::Runtime::new(rt, tx.scope.clone());
        Self {
            app,
            tx,
            avatars: avatars::AvatarStore::new(rt.clone()),
            rt,
            login: None,
            main: None,
            new_chat: None,
            client: None,
            own_uid: String::new(),
            cache_uid: String::new(),
            cache_generation: 0,
            connected: false,
            friends: HashMap::new(),
            groups: HashMap::new(),
            cached_contacts: None,
            recalls: Vec::new(),
            history_requests: HashMap::new(),
            cache_exhausted: HashSet::new(),
            convs: Vec::new(),
            threads: HashMap::new(),
            cached_meta: HashMap::new(),
            conv_flags: HashMap::new(),
            cache_loading: HashSet::new(),
            selected: None,
            search: String::new(),
            chat_search: None,
            recent_stickers: crate::stickers::RecentStickers::default(),
            recent_stickers_loaded: false,
            sticker_request: 0,
            sticker_keyword: String::new(),
            sticker_scope: crate::session_scope::Scope::new(),
            search_request: 0,
            search_scope: crate::session_scope::Scope::new(),
            window_request: 0,
            window_loading: false,
            view_start: 0,
            view_latest: true,
            jump_anchor: None,
            image_requests: HashSet::new(),
            image_generation: 0,
            image_scope: crate::session_scope::Scope::new(),
            image_cache: crate::texture_cache::TextureCache::default(),
            image_rows: HashMap::new(),
            auxiliary_windows: Vec::new(),
            save_buttons: HashMap::new(),
            composers: HashMap::new(),
            restoring_composer: Rc::new(std::cell::Cell::new(false)),
            history: HistoryStore::default(),
            history_cursor: HashMap::new(),
            history_watermarks: HashMap::new(),
            durable_history: HashMap::new(),
            history_cache_failed: HashSet::new(),
            catchups: HashMap::new(),
            db: db.map(Arc::new),
            shutdown_tx: shutdown,
            retired_scopes: Vec::new(),
            chat_selected: None,
            chat_rendered: Vec::new(),
            chat_sig: 0,
            suppress_selection: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn handle(me: &Rc<RefCell<AppState>>, ev: UiEvent) {
        let ev = match ev {
            UiEvent::Session { generation, event } => {
                let st = me.borrow();
                if generation != st.tx.generation || st.tx.scope.is_cancelled() {
                    return;
                }
                *event
            }
            event => event,
        };
        let (ev, event_thread) = match ev {
            UiEvent::Conversation { thread_id, event } => (*event, Some(thread_id)),
            event => (event, None),
        };
        if let UiEvent::ActivateSession {
            uid,
            sender,
            shutdown,
            activated,
        } = ev
        {
            let mut st = me.borrow_mut();
            if sender.generation
                != st
                    .tx
                    .generation
                    .checked_add(1)
                    .expect("session generation overflow")
                || sender.scope.is_cancelled()
            {
                return;
            }
            st.shutdown();
            let old_scope = st.tx.scope.clone();
            st.retired_scopes.push(old_scope);
            st.tx = sender;
            st.rt = st.rt.with_scope(st.tx.scope.clone());
            st.shutdown_tx = shutdown;
            if st.cache_uid == uid {
                let rt = st.rt.clone();
                avatars::AvatarStore::set_runtime(&st.avatars, rt);
                st.client = None;
                st.connected = false;
                st.invalidate_history_requests();
                st.cache_generation += 1;
                st.cache_loading.clear();
                st.image_scope.cancel();
                st.image_scope = crate::session_scope::Scope::new();
                st.image_generation += 1;
                st.image_requests.clear();
                st.chat_selected = None;
                st.chat_rendered.clear();
                for composer in st.composers.values_mut() {
                    composer.cancel_inflight();
                }
                st.restore_composer();
            } else {
                st.reset_account(&uid);
            }
            if st.main.is_none() {
                st.open_login("Signing in…");
            }
            if activated.send(st.retired_scopes.clone()).is_err() {
                st.set_status("Authentication was cancelled before the account could start");
            }
            return;
        }
        if matches!(ev, UiEvent::RetryLogin) {
            Self::retry_login(me);
            return;
        }
        match &ev {
            UiEvent::ThreadCacheLoaded { generation, .. }
            | UiEvent::OlderCacheLoaded { generation, .. }
            | UiEvent::ThreadCacheFailed { generation, .. }
                if *generation != me.borrow().cache_generation =>
            {
                return
            }
            _ => {}
        }
        if let UiEvent::Ready { client, uid } = ev {
            on_ready(me, client, uid);
            return;
        }

        if matches!(ev, UiEvent::OpenOffline) {
            open_offline(me);
            return;
        }
        if let UiEvent::ForwardMessage(message) = ev {
            open_forward_dialog(me, *message);
            return;
        }
        if me.borrow().main.is_some()
            && me.borrow().client.is_none()
            && matches!(
                ev,
                UiEvent::QrGenerated { .. }
                    | UiEvent::QrExpired
                    | UiEvent::QrScanned { .. }
                    | UiEvent::QrFailed { .. }
                    | UiEvent::SessionExpired
                    | UiEvent::SessionFailed { .. }
                    | UiEvent::LoginStatus { .. }
            )
        {
            match &ev {
                UiEvent::QrFailed { reason } | UiEvent::SessionFailed { reason } => {
                    me.borrow().set_status(&format!("Sign-in failed: {reason}"))
                }
                UiEvent::SessionExpired => me
                    .borrow()
                    .set_status("Saved session expired — use Log out to retry QR login"),
                _ => {}
            }
            return;
        }

        // Login-window events: make sure the window exists to show them.
        match &ev {
            UiEvent::QrGenerated { .. }
            | UiEvent::QrExpired
            | UiEvent::QrScanned { .. }
            | UiEvent::QrFailed { .. }
            | UiEvent::SessionExpired
            | UiEvent::SessionFailed { .. }
            | UiEvent::LoginStatus { .. } => {
                let needs_login = me.borrow().login.is_none();
                if needs_login {
                    me.borrow_mut().open_login("Starting login…");
                }
            }
            _ => {}
        }

        let mut pending_dirty = false;
        {
            let mut st = me.borrow_mut();
            match ev {
                UiEvent::Ready { .. }
                | UiEvent::OpenOffline
                | UiEvent::Session { .. }
                | UiEvent::Conversation { .. }
                | UiEvent::ActivateSession { .. }
                | UiEvent::RetryLogin => unreachable!(),
                UiEvent::LogoutFailed { reason } => {
                    if let Some(login) = &st.login {
                        login.set_error(format!(
                            "Could not log out: {reason}. Retry to remove the saved session."
                        ));
                    }
                }
                UiEvent::CacheRestored(cache) => {
                    pending_dirty = st.cache_uid != cache.uid;
                    st.restore_account_cache(*cache);
                }
                UiEvent::HistoryTimeout {
                    request_id,
                    thread_type,
                } => {
                    if st.history_requests.get(&thread_type) == Some(&request_id)
                        && st.history.type_state(thread_type).inflight_for.is_some()
                    {
                        st.apply_history_failed(thread_type);
                        st.invalidate_history_requests();
                        st.connected = false;
                        if let Some(client) = st.client.clone() {
                            let tx = st.tx.clone();
                            st.rt.spawn(async move {
                                if let Err(error) = client.reset_history_connection().await {
                                    let _ = tx.unbounded_send(UiEvent::Notice {
                                        text: format!(
                                            "Could not reset timed-out history connection: {error}"
                                        ),
                                    });
                                }
                            });
                        }
                        st.set_status("Loading messages timed out — select the chat or use Retry to try again");
                    }
                }
                UiEvent::HistoryStored {
                    request_id,
                    thread_type,
                    messages,
                    checkpoint,
                    cache_error,
                } => {
                    if st.history_requests.get(&thread_type) == Some(&request_id)
                        && st.history.type_state(thread_type).inflight_for.is_some()
                    {
                        let saved: Vec<_> = if cache_error.is_none() {
                            messages
                                .iter()
                                .map(|m| (m.thread_id.clone(), m.msg_id.clone()))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        if let Some(error) = cache_error {
                            st.history_cache_failed.insert(thread_type);
                            st.set_status(&format!("Could not save history: {error}. Messages remain available in memory."));
                        }
                        if let Some(checkpoint) = checkpoint {
                            st.durable_history.insert(thread_type, checkpoint);
                        }
                        st.apply_history_page(thread_type, messages);
                        st.saved_messages(&saved);
                        st.reload_metadata();
                        st.refresh_chat();
                    }
                }
                UiEvent::MessageStored {
                    thread_id,
                    msg_id,
                    metadata,
                    saved,
                    notification,
                } => {
                    if saved {
                        if let Some(thread) = st.threads.get_mut(&thread_id) {
                            thread.mark_saved(&msg_id);
                        }
                    }
                    if let Some(message) = notification {
                        st.notify_incoming(&message);
                    }
                    st.apply_metadata(metadata);
                    st.prune_memory();
                    st.refresh_chat();
                }
                UiEvent::CacheMetadata(metadata) => st.apply_metadata(metadata),
                UiEvent::SearchResults {
                    request_id,
                    thread_id,
                    result,
                } => st.search_results(request_id, &thread_id, result),
                UiEvent::JumpToMessage { thread_id, msg_id } => {
                    st.jump_to_message(&thread_id, &msg_id)
                }
                UiEvent::WindowLoaded {
                    request_id,
                    thread_id,
                    request,
                    result,
                } => st.window_loaded(request_id, &thread_id, request, result),
                UiEvent::OlderCacheLoaded {
                    thread_id,
                    messages,
                    ..
                } => {
                    if messages.len() < CACHE_RESTORE_LIMIT as usize {
                        st.cache_exhausted.insert(thread_id.clone());
                    }
                    if st.selected.as_deref() == Some(&thread_id) && !st.view_latest {
                        st.view_start = messages
                            .len()
                            .saturating_sub(history_view::RENDER_LIMIT / 2);
                    }
                    st.apply_cached_messages(&thread_id, messages);
                }
                UiEvent::ThreadCacheFailed {
                    thread_id, reason, ..
                } => {
                    st.cache_loading.remove(&thread_id);
                    if let Some(thread) = st.threads.get_mut(&thread_id) {
                        thread.history.finish_failure();
                    }
                    st.set_status(&format!("Could not restore cached messages: {reason}"));
                    st.refresh_chat();
                }
                UiEvent::QrGenerated { png, .. } => {
                    let l = st.login.as_ref().unwrap();
                    l.set_qr_png(&png);
                    l.set_status("Scan with the Zalo app on your phone");
                }
                UiEvent::QrExpired => {
                    st.login
                        .as_ref()
                        .unwrap()
                        .set_status("Code expired, generating a new one…");
                }
                UiEvent::QrScanned { display_name } => {
                    st.login.as_ref().unwrap().set_status(&format!(
                        "{display_name} scanned the code — confirm on your phone"
                    ));
                }
                UiEvent::QrFailed { reason } => {
                    let l = st.login.as_ref().unwrap();
                    l.set_status("Login failed");
                    l.set_error(reason);
                }
                UiEvent::SessionExpired => {
                    let login = st.login.as_ref().unwrap();
                    login.set_status("The saved session expired. Retry to log in by QR.");
                    login.retry.set_visible(true);
                }
                UiEvent::SessionFailed { reason } => {
                    st.login
                        .as_ref()
                        .unwrap()
                        .set_error(format!("Login failed: {reason}"));
                }
                UiEvent::LoginStatus { text } => {
                    st.login.as_ref().unwrap().set_status(&text);
                }
                UiEvent::Contacts {
                    friends,
                    groups,
                    avatars,
                } => {
                    avatars::AvatarStore::update(&st.avatars, avatars);
                    st.friends.extend(friends);
                    st.groups.extend(groups);
                    st.rebuild_sidebar();
                    if let Some(dialog) = &st.new_chat {
                        dialog.refresh_friends(&st.friends);
                    }
                }
                UiEvent::FindUser { phone } => {
                    if let Some(client) = st.client.clone() {
                        if let Some(dialog) = &st.new_chat {
                            dialog.set_status("Looking up user…");
                            dialog.set_busy(true);
                        }
                        let rt = st.rt.clone();
                        let tx = st.tx.clone();
                        rt.spawn(tasks::find_user(client, phone, tx));
                    }
                }
                UiEvent::UserFound { user } => {
                    if let Some(user) = &user {
                        avatars::AvatarStore::update(
                            &st.avatars,
                            [(user.uid.clone(), Some(user.avatar.clone()))],
                        );
                    }
                    if let Some(dialog) = &st.new_chat {
                        dialog.set_busy(false);
                        dialog.set_lookup_result(user);
                    }
                }
                UiEvent::UserLookupFailed { reason } => {
                    if let Some(dialog) = &st.new_chat {
                        dialog.set_busy(false);
                        dialog.set_status(&format!("User lookup failed: {reason}"));
                    }
                }
                UiEvent::OpenDirect { uid, name } => {
                    st.open_direct_conversation(&uid, &name);
                    if let Some(dialog) = &mut st.new_chat {
                        dialog.dialog().close();
                    }
                }
                UiEvent::SendFriendRequest { uid, message } => {
                    if let Some(client) = st.client.clone() {
                        if let Some(dialog) = &st.new_chat {
                            dialog.set_busy(true);
                        }
                        let rt = st.rt.clone();
                        let tx = st.tx.clone();
                        rt.spawn(tasks::send_friend_request(client, uid, message, tx));
                    }
                }
                UiEvent::FriendRequestFinished { reason } => {
                    st.set_status(&reason);
                    if let Some(dialog) = &st.new_chat {
                        dialog.set_busy(false);
                        dialog.set_status(&reason);
                    }
                }
                UiEvent::CreateGroup {
                    name,
                    members,
                    avatar_path,
                } => {
                    if let Some(client) = st.client.clone() {
                        if let Some(dialog) = &st.new_chat {
                            dialog.set_status("Creating group…");
                            dialog.set_busy(true);
                        }
                        let rt = st.rt.clone();
                        let tx = st.tx.clone();
                        rt.spawn(tasks::create_group(client, name, members, avatar_path, tx));
                    }
                }
                UiEvent::GroupCreated {
                    group_id,
                    name,
                    avatar_error,
                } => {
                    st.open_group_conversation(&group_id, &name);
                    if let Some(dialog) = &mut st.new_chat {
                        dialog.dialog().close();
                    }
                    if let Some(error) = avatar_error {
                        st.set_status(&format!("Group created, but avatar upload failed: {error}"));
                    } else {
                        st.set_status(&format!("Created group {name}"));
                    }
                }
                UiEvent::GroupCreationFailed { reason } => {
                    st.set_status(&format!("Could not create group: {reason}"));
                    if let Some(dialog) = &st.new_chat {
                        dialog.set_busy(false);
                        dialog.set_status(&format!("Could not create group: {reason}"));
                    }
                }
                UiEvent::ThreadCacheLoaded {
                    thread_id,
                    messages,
                    ..
                } => {
                    if messages.len() < CACHE_RESTORE_LIMIT as usize {
                        st.cache_exhausted.insert(thread_id.clone());
                    }
                    st.apply_cached_messages(&thread_id, messages);
                }
                UiEvent::History {
                    request_id,
                    thread_type,
                    messages,
                } => {
                    if st.history_requests.get(&thread_type) == Some(&request_id) {
                        st.apply_history(thread_type, messages);
                    }
                }
                UiEvent::HistoryFailed {
                    request_id,
                    thread_type,
                } => {
                    if st.history_requests.get(&thread_type) == Some(&request_id)
                        && st.history.type_state(thread_type).inflight_for.is_some()
                    {
                        st.apply_history_failed(thread_type);
                    }
                }
                UiEvent::Message(m) => st.ingest(*m, true),
                UiEvent::Undo {
                    thread_id,
                    msg_id,
                    cli_msg_id,
                } => st.apply_undo(&thread_id, msg_id, cli_msg_id),
                UiEvent::Delivered { thread_id, msg_id } => {
                    st.apply_receipt(&thread_id, &[msg_id], Receipt::Delivered)
                }
                UiEvent::Seen { thread_id, msg_ids } if !st.own_uid.is_empty() => {
                    st.apply_receipt(&thread_id, &msg_ids, Receipt::Seen)
                }
                UiEvent::Seen { .. } => {}
                UiEvent::Reaction {
                    thread_id,
                    msg_id,
                    user_id,
                    icon_code,
                } => st.apply_reaction_event(&thread_id, &msg_id, &user_id, icon_code),
                UiEvent::FileSaved { msg_id, path } => {
                    if let Some(b) = st.save_buttons.get(&msg_id) {
                        b.set_label("Saved");
                        b.set_sensitive(false);
                    }
                    st.set_status(&format!("Saved to {path}"));
                }
                UiEvent::FileSaveFailed { msg_id, reason } => {
                    if let Some(b) = st.save_buttons.get(&msg_id) {
                        b.set_sensitive(true);
                    }
                    st.set_status(&format!(
                        "Could not save attachment (msg {msg_id}): {reason}"
                    ));
                }
                UiEvent::RetryRecovery => st.resume_catchups(),
                UiEvent::ViewChanged => {
                    if let Some(tid) = st.selected.clone() {
                        st.mark_read(&tid);
                        st.update_conv_row(&tid);
                    }
                }
                UiEvent::Connected => {
                    st.connected = true;
                    st.set_status("Connected");
                    st.start_catchup();
                }
                UiEvent::Disconnected { reason } => {
                    st.connected = false;
                    st.set_status(&format!("Disconnected: {reason}"));
                }
                UiEvent::Reconnecting { attempt } => {
                    st.connected = false;
                    st.set_status(&format!("Reconnecting… (attempt {attempt})"));
                }
                UiEvent::ListenerStopped { reason, terminal } => {
                    st.connected = false;
                    // Nothing more will arrive until the supervisor retries.
                    st.history.reset_inflight();
                    st.set_status(&if terminal {
                        format!("Connection stopped: {reason}. Log out and sign in to reconnect.")
                    } else {
                        format!("Connection closed: {reason} — retrying soon")
                    });
                    st.refresh_chat();
                }
                UiEvent::Notice { text } => st.set_status(&text),
                UiEvent::SetReplyingTo(m) => {
                    if st.selected.as_deref() == Some(&m.thread_id) {
                        st.composers
                            .entry(m.thread_id.clone())
                            .or_default()
                            .set_reply(Some(*m));
                        st.restore_composer();
                    }
                }
                UiEvent::SendSucceeded { thread_id, send_id } => {
                    if let Some(composer) = st.composers.get_mut(&thread_id) {
                        composer.finish_send(send_id, true);
                    }
                    if st.selected.as_deref() == Some(&thread_id) {
                        st.restore_composer();
                    }
                }
                UiEvent::SendFailed {
                    thread_id,
                    send_id,
                    reason,
                } => {
                    if let Some(composer) = st.composers.get_mut(&thread_id) {
                        composer.finish_send(send_id, false);
                    }
                    if st.selected.as_deref() == Some(&thread_id) {
                        st.restore_composer();
                    }
                    st.set_status(&format!(
                        "Send failed: {reason}{}",
                        self_send_failure_hint(&st.own_uid, &thread_id)
                    ));
                }
                UiEvent::SendAttachment { path } => {
                    if let (Some(selected), Some(client)) = (
                        event_thread.clone().or_else(|| st.selected.clone()),
                        st.client.clone(),
                    ) {
                        if let Some(t) = st.threads.get(&selected) {
                            let ttype = t.thread_type;
                            let rt = st.rt.clone();
                            let tx = st.tx.clone();
                            let tid = selected.clone();
                            rt.spawn(async move {
                                let upload = zca_rust::Upload::path(&path);
                                match client.send_attachment(&tid, ttype, upload, "").await {
                                    Ok(sent) => {
                                        let _ = tx.unbounded_send(UiEvent::Notice {
                                            text: format!("Sent file: {}", sent.file_name),
                                        });
                                    }
                                    Err(e) => {
                                        let _ = tx.unbounded_send(UiEvent::Notice {
                                            text: format!("Upload failed: {e}"),
                                        });
                                    }
                                }
                            });
                        }
                    }
                }
                UiEvent::SendSticker(sticker) => {
                    if let (Some(selected), Some(client)) = (
                        event_thread.clone().or_else(|| st.selected.clone()),
                        st.client.clone(),
                    ) {
                        if let Some(t) = st.threads.get(&selected) {
                            let ttype = t.thread_type;
                            let rt = st.rt.clone();
                            let tx = st.tx.clone();
                            let tid = selected.clone();
                            let own_uid = st.own_uid.clone();
                            rt.spawn(async move {
                                match client.send_sticker(&tid, ttype, &sticker).await {
                                    Ok(sent) => {
                                        let _ = tx
                                            .unbounded_send(UiEvent::StickerSent(sticker.clone()));
                                        if let Some(msg_id) =
                                            sent.msg_id.filter(|id| !id.is_empty())
                                        {
                                            let msg = ZaloMessage {
                                                msg_id,
                                                cli_msg_id: sent.client_id.to_string(),
                                                uid_from: own_uid,
                                                id_to: tid.clone(),
                                                d_name: String::new(),
                                                ts: chrono::Utc::now().timestamp_millis(),
                                                msg_type: "chat.sticker".into(),
                                                thread_id: tid.clone(),
                                                thread_type: ttype,
                                                is_self: true,
                                                content: zca_rust::Content::Sticker(
                                                    zca_rust::StickerContent {
                                                        id: Some(sticker.id),
                                                        cat_id: Some(sticker.cate_id),
                                                        kind: Some(sticker.kind as i64),
                                                        url: Some(sticker.url.clone()),
                                                        card: zca_rust::Card {
                                                            title: None,
                                                            description: None,
                                                            href: None,
                                                            hd: None,
                                                            thumb: None,
                                                            params: serde_json::Value::Null,
                                                        },
                                                    },
                                                ),
                                                quote: None,
                                                mentions: Vec::new(),
                                                mentions_me: false,
                                                ttl: 0,
                                                property_ext: serde_json::Value::Null,
                                                raw: sent.raw,
                                            };
                                            let _ = tx.unbounded_send(UiEvent::Message(
                                                std::boxed::Box::new(msg),
                                            ));
                                        }
                                    }
                                    Err(e) => {
                                        let _ = tx.unbounded_send(UiEvent::Notice {
                                            text: format!(
                                                "Sticker send failed: {e}{}",
                                                self_send_failure_hint(&own_uid, &tid)
                                            ),
                                        });
                                    }
                                }
                            });
                        }
                    }
                }
                UiEvent::StickerSearchResults { request_id, result } => {
                    st.sticker_results(request_id, result)
                }
                UiEvent::RecentStickersLoaded(stickers) => {
                    let current = st.recent_stickers.list().to_vec();
                    let mut recent = crate::stickers::RecentStickers::default();
                    for sticker in stickers.into_iter().rev().chain(current.into_iter().rev()) {
                        recent.add(sticker);
                    }
                    st.recent_stickers = recent;
                    if st.sticker_keyword.is_empty() {
                        st.show_recent_stickers();
                    }
                }
                UiEvent::StickerSent(sticker) => st.record_sticker(*sticker),
                UiEvent::ImageLoaded {
                    view_generation,
                    msg_id,
                    url,
                    image,
                } => {
                    if view_generation != st.image_generation
                        || !st.image_requests.remove(&format!("{msg_id}:{url}"))
                    {
                        return;
                    }
                    {
                        let image = media::CachedImage::new(image);
                        let key = format!("{msg_id}:{url}");
                        let bytes = image.bytes();
                        let evicted = st.image_cache.insert(key.clone(), image.clone(), bytes);
                        let retained = !evicted.contains(&key);
                        for evicted_key in evicted {
                            for slot in st
                                .image_rows
                                .values()
                                .flatten()
                                .filter(|slot| slot.key == evicted_key)
                            {
                                slot.clear();
                                slot.pic.set_tooltip_text(Some("Click to reload photo"));
                            }
                        }
                        if let Some(slots) = st.image_rows.get(&msg_id) {
                            for slot in slots.iter().filter(|slot| slot.key == key) {
                                slot.spinner.stop();
                                slot.spinner.set_visible(false);
                                if retained {
                                    slot.show(&image);
                                }
                            }
                        }
                        // The row heights changed once the texture arrived:
                        // make the whole list re-measure and re-allocate rows.
                        if let Some(main) = st.main.as_ref() {
                            main.messages.queue_resize();
                        }
                    }
                }
                UiEvent::OpenPhoto { msg_id, url } => {
                    st.rt.spawn(tasks::open_photo(msg_id, url, st.tx.clone()));
                }
                UiEvent::PhotoLoaded { pixels } => {
                    if let Some(main) = &st.main {
                        let window = message_rows::open_lightbox(
                            &main.window,
                            &crate::image_decode::texture(pixels),
                        );
                        st.track_viewer(&window);
                    }
                }
                UiEvent::PhotoFailed {
                    msg_id,
                    url,
                    reason,
                } => {
                    // Offline or an expired media URL: open the thumbnail the
                    // row already downloaded instead of failing outright.
                    let texture = st.image_cache.get(&format!("{msg_id}:{url}")).cloned();
                    let window = st.main.as_ref().map(|main| main.window.clone());
                    match (texture, window) {
                        (Some(texture), Some(parent)) => {
                            let viewer = message_rows::open_lightbox(&parent, texture.first());
                            st.track_viewer(&viewer);
                            st.set_status(&format!(
                                "Showing the cached preview — full photo unavailable: {reason}"
                            ));
                        }
                        _ => st.set_status(&format!("Could not open photo: {reason}")),
                    }
                }
                UiEvent::PreviewLoaded {
                    thread_id,
                    id,
                    pixels,
                } => {
                    if let Some(composer) = st.composers.get_mut(&thread_id) {
                        if composer.pending.get(id).is_some() {
                            composer
                                .previews
                                .insert(id, crate::image_decode::texture(pixels));
                            pending_dirty = st.selected.as_deref() == Some(&thread_id);
                        }
                    }
                }
                UiEvent::PreviewFailed {
                    thread_id,
                    id,
                    reason,
                } => {
                    if st
                        .composers
                        .get(&thread_id)
                        .is_some_and(|c| c.pending.get(id).is_some())
                    {
                        st.set_status(&format!("Could not create attachment preview: {reason}"));
                    }
                }
                UiEvent::ImageFailed {
                    view_generation,
                    msg_id,
                    url,
                    reason,
                } => {
                    if view_generation != st.image_generation {
                        return;
                    }
                    // Untrack the failed request so a rebuild (or a click on the
                    // placeholder) can retry it.
                    st.image_requests.remove(&format!("{msg_id}:{url}"));
                    if let Some(slots) = st.image_rows.get(&msg_id) {
                        for slot in slots {
                            slot.spinner.stop();
                            slot.spinner.set_visible(false);
                            slot.pic.set_tooltip_text(Some(
                                "Could not load the image — click to retry",
                            ));
                        }
                    }
                    st.set_status(&format!("Image load failed: {reason}"));
                }
                UiEvent::GroupInfoLoaded {
                    thread_id,
                    info,
                    members,
                } => {
                    let (window, name) = {
                        let known = st.name_of(&thread_id, ThreadType::Group, "");
                        let window = st.main.as_ref().map(|main| main.window.clone());
                        (window, known)
                    };
                    if let Some(window) = window {
                        dialogs::show_group_info(&window, &name, &members);
                    }
                    let _ = info;
                }
                UiEvent::GroupInfoFailed { thread_id, reason } => {
                    st.set_status(&format!(
                        "Failed to load group info for {thread_id}: {reason}"
                    ));
                }
                UiEvent::RetryImage { msg_id, url } => {
                    // The user clicked a failed image: untrack and fetch again.
                    let key = format!("{msg_id}:{url}");
                    st.image_requests.remove(&key);
                    if !st.image_cache.contains_key(&key) && st.image_requests.insert(key) {
                        let tx = st.tx.clone();
                        st.rt.spawn_in(
                            st.image_scope.clone(),
                            tasks::fetch_image(url, msg_id.clone(), st.image_generation, tx),
                        );
                    }
                    if let Some(slots) = st.image_rows.get(&msg_id) {
                        for slot in slots {
                            slot.spinner.set_visible(true);
                            slot.spinner.start();
                            slot.pic.set_tooltip_text(None);
                            // Back to the placeholder box while reloading, so
                            // no stale height from a previous attempt lingers.
                            slot.pic.set_size_request(slot.max_w, slot.min_h.max(96));
                            slot.pic.queue_resize();
                        }
                    }
                }
                UiEvent::ClipboardImage { name, mime, bytes } => {
                    pending_dirty = pending_ui::add_pending_attachment(
                        &mut st,
                        event_thread.clone(),
                        name,
                        mime,
                        bytes,
                        pending::MAX_CLIPBOARD_IMAGE_BYTES,
                    );
                }
                UiEvent::ClipboardFile { name, mime, bytes } => {
                    pending_dirty = pending_ui::add_pending_attachment(
                        &mut st,
                        event_thread.clone(),
                        name,
                        mime,
                        bytes,
                        pending::MAX_PENDING_FILE_BYTES,
                    );
                }
                UiEvent::ForwardTo {
                    message,
                    to_tid,
                    to_ttype,
                } => {
                    if let Some(client) = st.client.clone() {
                        let text = match &message.content {
                            zca_rust::Content::Text(text) => text.clone(),
                            _ => String::new(),
                        };
                        let rt = st.rt.clone();
                        let tx = st.tx.clone();
                        let own_uid = st.own_uid.clone();
                        rt.spawn(async move {
                            match client.forward(&to_tid, to_ttype, &text).await {
                                Ok(_) => {
                                    let _ = tx.unbounded_send(UiEvent::Notice {
                                        text: "Forwarded".into(),
                                    });
                                }
                                Err(e) => {
                                    let _ = tx.unbounded_send(UiEvent::Notice {
                                        text: format!(
                                            "Forward failed: {e}{}",
                                            self_send_failure_hint(&own_uid, &to_tid)
                                        ),
                                    });
                                }
                            }
                        });
                    }
                }
                UiEvent::ForwardMessage(_) => {
                    // Handled above (before the state borrow), never reaches here.
                }
                UiEvent::MediaReady {
                    msg_id,
                    path,
                    is_video,
                } => {
                    let _ = msg_id; // kept in the event for future use
                    if let Some(main) = &st.main {
                        let window = media::open_player(&main.window, &path, is_video);
                        st.track_viewer(&window);
                    }
                }
                UiEvent::MediaFailed { msg_id, reason } => {
                    let _ = msg_id;
                    st.set_status(&format!("Playback failed: {reason}"));
                }
                UiEvent::RemovePending { thread_id, id } => {
                    if let Some(composer) = st.composers.get_mut(&thread_id) {
                        composer.pending.remove(id);
                        composer.previews.remove(&id);
                    }
                    pending_dirty = st.selected.as_deref() == Some(&thread_id);
                }
                UiEvent::AttachmentSent {
                    thread_id,
                    id,
                    file_name,
                } => {
                    if let Some(composer) = st.composers.get_mut(&thread_id) {
                        composer.pending.remove(id);
                        composer.previews.remove(&id);
                    }
                    pending_dirty = st.selected.as_deref() == Some(&thread_id);
                    st.set_status(&format!("Sent {file_name}"));
                }
                UiEvent::AttachmentSendFailed {
                    thread_id,
                    id,
                    reason,
                } => {
                    if let Some(composer) = st.composers.get_mut(&thread_id) {
                        composer
                            .pending
                            .set_state(id, PendingState::Failed(reason.clone()));
                    }
                    pending_dirty = st.selected.as_deref() == Some(&thread_id);
                    st.set_status(&format!(
                        "Upload failed: {reason}{}",
                        self_send_failure_hint(&st.own_uid, &thread_id)
                    ));
                }
            }
        }
        if pending_dirty {
            pending_ui::render_pending(me);
        }
    }

    /// Show the login window, with an initial status text.
    pub fn open_login(&mut self, status: &str) {
        let ui = LoginUi::new(&self.app);
        let tx = self.tx.clone();
        ui.offline.connect_clicked(move |_| {
            let _ = tx.unbounded_send(UiEvent::OpenOffline);
        });
        ui.offline
            .set_sensitive(self.db.is_some() && !self.threads.is_empty());
        ui.set_status(status);
        let tx = self.tx.clone();
        ui.retry.connect_clicked(move |_| {
            let _ = tx.unbounded_send(UiEvent::RetryLogin);
        });
        if let Some(old) = self.login.take() {
            old.window.destroy();
        }
        self.login = Some(ui);
    }

    /// Open the New Chat / New Group dialog.
    pub fn open_new_chat_dialog(&mut self) {
        let Some(window) = self.main.as_ref().map(|main| main.window.clone()) else {
            return;
        };
        self.new_chat = Some(NewChatDialog::new(
            &window,
            &self.friends,
            self.avatars.clone(),
            self.tx.clone(),
        ));
    }

    fn open_direct_conversation(&mut self, uid: &str, name: &str) {
        self.friends.insert(uid.to_string(), name.to_string());
        self.threads
            .entry(uid.to_string())
            .or_insert_with(|| Thread::new(ThreadType::User));
        self.persist_empty_conversation(uid, ThreadType::User);
        self.rebuild_sidebar();
        self.select_thread(uid);
    }

    fn open_group_conversation(&mut self, group_id: &str, name: &str) {
        self.groups.insert(group_id.to_string(), name.to_string());
        self.threads
            .entry(group_id.to_string())
            .or_insert_with(|| Thread::new(ThreadType::Group));
        self.persist_empty_conversation(group_id, ThreadType::Group);
        self.rebuild_sidebar();
        self.select_thread(group_id);
    }

    fn persist_empty_conversation(&self, thread_id: &str, thread_type: ThreadType) {
        if let Some(db) = &self.db {
            let db = db.clone();
            let thread_id = thread_id.to_string();
            let thread_type = db::thread_type_code(thread_type);
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                if let Err(error) = db
                    .upsert_conversation(
                        &thread_id,
                        thread_type,
                        chrono::Utc::now().timestamp_millis(),
                    )
                    .await
                {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Cache write failed: {error}"),
                    });
                }
            });
        }
    }

    /// Stop the background listener and its reconnect loop (app shutdown).
    pub fn event_sender(&self) -> crate::session_scope::Sender {
        self.tx.clone()
    }

    pub fn task_runtime(&self) -> crate::session_scope::Runtime {
        self.rt.clone()
    }

    pub fn shutdown(&self) {
        self.tx.scope.cancel();
        let _ = self.shutdown_tx.send(true);
        for window in self
            .auxiliary_windows
            .iter()
            .filter_map(|weak| weak.upgrade())
        {
            window.set_visible(false);
            window.destroy();
        }
    }

    fn track_viewer(&mut self, window: &gtk4::Window) {
        self.auxiliary_windows
            .retain(|weak| weak.upgrade().is_some());
        self.auxiliary_windows.push(window.downgrade());
    }

    /// The main window, for actions that must reopen it (notifications).
    pub fn main_window(&self) -> Option<libadwaita::ApplicationWindow> {
        self.main.as_ref().map(|main| main.window.clone())
    }

    pub fn notification_thread(&self, target: &glib::Variant) -> Option<String> {
        crate::notify::open_target(target, self.tx.generation, &self.own_uid)
    }

    fn set_status(&self, text: &str) {
        if let Some(m) = &self.main {
            m.set_status(Some(text.to_string()));
        } else if let Some(login) = &self.login {
            login.set_status(text);
        }
    }

    // ================= unified message path =================

    /// The single ingest path for every message: history pages, listener
    /// events, locally sent echoes and the disk cache all go through here.
    /// Deduplicates, keeps the thread sorted, persists to the cache and
    /// updates exactly the UI pieces that changed.
    fn ingest(&mut self, m: ZaloMessage, persist: bool) {
        self.ingest_with_render(m, persist, true);
    }

    fn ingest_with_render(&mut self, m: ZaloMessage, persist: bool, render: bool) {
        let tid = m.thread_id.clone();
        if self.recalls.iter().any(|recall| {
            recall.thread_id == tid
                && ((!recall.msg_id.is_empty() && recall.msg_id == m.msg_id)
                    || (!recall.cli_msg_id.is_empty() && recall.cli_msg_id == m.cli_msg_id))
        }) {
            return;
        }
        let selected = self.selected.as_deref() == Some(tid.as_str());
        let for_db = if persist {
            Some(StoredMessage::from_message(&m))
        } else {
            None
        };
        // Snapshot for the notification before the message moves into the
        // thread store (realtime only: history pages and cache restores come
        // in with persist == false).
        let notify_m = (persist && !m.is_self).then(|| m.clone());

        let is_new = {
            let t = self
                .threads
                .entry(tid.clone())
                .or_insert_with(|| Thread::new(m.thread_type));
            let unread = t.unread_total;
            let inserted = t.insert(m);
            if !persist {
                t.unread_total = unread;
            }
            inserted
        };
        if !is_new {
            return;
        }
        if self.db.is_none() {
            if let Some(m) = &notify_m {
                self.notify_incoming(m);
            }
        }
        if selected && render {
            // The open conversation is being read; the unread cursor follows.
            self.mark_read(&tid);
        }
        let read_up_to = self
            .is_reading(&tid)
            .then(|| self.threads.get(&tid).map(|thread| thread.last_read_ts))
            .flatten();
        if let Some(row) = for_db {
            if let Some(db) = self.db.clone() {
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    // Write failures degrade to "cache off"; the app keeps
                    // working from memory, so only tell the user once.
                    match db.put_message_with_read(&row, read_up_to).await {
                        Err(e) => {
                            let _ = tx.unbounded_send(UiEvent::Notice {
                                text: format!("Cache write failed: {e}"),
                            });
                            let _ = tx.unbounded_send(UiEvent::MessageStored {
                                thread_id: row.thread_id,
                                msg_id: row.msg_id,
                                metadata: Vec::new(),
                                saved: false,
                                notification: notify_m.map(Box::new),
                            });
                        }
                        Ok(inserted) => {
                            let metadata = db
                                .load_metadata(Some(&row.thread_id))
                                .await
                                .unwrap_or_default();
                            let _ = tx.unbounded_send(UiEvent::MessageStored {
                                thread_id: row.thread_id,
                                msg_id: row.msg_id,
                                metadata,
                                saved: true,
                                notification: notify_m.filter(|_| inserted).map(Box::new),
                            });
                        }
                    }
                });
            }
        }
        if render {
            self.update_conv_row(&tid);
        }
        if selected && render {
            self.refresh_chat();
        }
    }

    /// Mark the conversation as read up to its newest message (and persist
    /// the cursor).
    fn mark_read(&mut self, tid: &str) {
        if !self.is_reading(tid) {
            return;
        }
        crate::notify::clear(&self.app, tid);
        let ts = self
            .threads
            .get_mut(tid)
            .map(|t| t.mark_read())
            .unwrap_or(0);
        if let Some(db) = self.db.clone() {
            let tx = self.tx.clone();
            let tid = tid.to_string();
            self.rt.spawn(async move {
                if let Err(e) = db.set_last_read(&tid, ts).await {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Cache write failed: {e}"),
                    });
                }
            });
        }
    }

    /// Announce one incoming message in the desktop notification center.
    /// Skipped for muted conversations and when the window is focused on the
    /// same conversation (the user is reading it).
    fn is_reading(&self, tid: &str) -> bool {
        let Some(main) = &self.main else { return false };
        crate::notify::viewing(
            self.selected.as_deref() == Some(tid),
            main.window.is_visible(),
            main.window.is_active(),
            !main.split.is_collapsed() || main.split.shows_content(),
        )
    }

    fn notify_incoming(&self, m: &ZaloMessage) {
        let (muted, _) = self
            .conv_flags
            .get(&m.thread_id)
            .copied()
            .unwrap_or((false, false));
        if muted {
            return;
        }
        if self.main.is_none() || self.is_reading(&m.thread_id) {
            return;
        }
        let title = self.name_of(&m.thread_id, m.thread_type, &m.d_name);
        let body = preview_text(&m.content, false);
        let body = if m.thread_type == ThreadType::Group && !m.d_name.is_empty() {
            format!("{}: {}", m.d_name, body)
        } else {
            body
        };
        crate::notify::incoming(
            &self.app,
            self.tx.generation,
            &self.own_uid,
            &m.thread_id,
            &title,
            &body,
        );
    }

    /// Flip one of the local-only conversation flags (muted / pinned),
    /// persist it and rebuild the sidebar order.
    fn toggle_conv_flag(&mut self, tid: &str, flag: db::ConvFlag) {
        let (muted, pinned) = self.conv_flags.get(tid).copied().unwrap_or((false, false));
        let mut next = (muted, pinned);
        match flag {
            db::ConvFlag::Muted => next.0 = !next.0,
            db::ConvFlag::Pinned => next.1 = !next.1,
        }
        self.conv_flags.insert(tid.to_string(), next);
        let value = match flag {
            db::ConvFlag::Muted => next.0,
            db::ConvFlag::Pinned => next.1,
        };
        if let Some(db) = self.db.clone() {
            let db = db.clone();
            let tid = tid.to_string();
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                if let Err(e) = db.set_conv_flag(&tid, flag, value).await {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Cache write failed: {e}"),
                    });
                }
            });
        }
        self.rebuild_sidebar();
    }

    /// Log out: stop the listener, forget the stored session and return to
    /// the login window. A fresh login task starts afterwards.
    pub fn logout(me: &Rc<RefCell<AppState>>) {
        {
            let mut st = me.borrow_mut();
            if st.main.is_none() {
                return;
            }
            st.shutdown();
            let old_scope = st.tx.scope.clone();
            st.retired_scopes.push(old_scope);
            for conversation in &st.convs {
                crate::notify::clear(&st.app, &conversation.thread_id);
            }
            if let Some(main) = st.main.take() {
                main.window.destroy();
            }
            st.reset_account("");
            st.tx = st.tx.next();
            // The runtime shares exactly the sender's new cancellation scope.
            st.rt = st.rt.with_scope(st.tx.scope.clone());
            st.open_login("Removing the saved session…");
        }
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        me.borrow_mut().shutdown_tx = shutdown_tx;
        let (tx, rt, retired) = {
            let st = me.borrow();
            (st.tx.clone(), st.rt.clone(), st.retired_scopes.clone())
        };
        rt.spawn(async move {
            tasks::login_after_clear(tx, retired, shutdown_rx).await;
        });
    }

    fn retry_login(me: &Rc<RefCell<AppState>>) {
        let (tx, rt, shutdown_rx) = {
            let mut st = me.borrow_mut();
            if st.main.is_some() {
                return;
            }
            st.shutdown();
            let old_scope = st.tx.scope.clone();
            st.retired_scopes.push(old_scope);
            st.tx = st.tx.next();
            st.rt = st.rt.with_scope(st.tx.scope.clone());
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            st.shutdown_tx = shutdown_tx;
            st.open_login("Removing the saved session…");
            (st.tx.clone(), st.rt.clone(), shutdown_rx)
        };
        let retired = me.borrow().retired_scopes.clone();
        rt.spawn(async move {
            tasks::login_after_clear(tx, retired, shutdown_rx).await;
        });
    }

    fn apply_receipt(&mut self, tid: &str, msg_ids: &[String], receipt: Receipt) {
        let mut changed = false;
        if let Some(thread) = self.threads.get_mut(tid) {
            for id in msg_ids {
                if thread.is_own(id) {
                    changed |= thread.set_receipt(id, receipt);
                }
            }
        }
        if let Some(db) = self.db.clone() {
            for msg_id in msg_ids {
                let db = db.clone();
                let tx = self.tx.clone();
                let msg_id = msg_id.clone();
                self.rt.spawn(async move {
                    if let Err(e) = db.set_receipt(&msg_id, receipt.code()).await {
                        let _ = tx.unbounded_send(UiEvent::Notice {
                            text: format!("Cache write failed: {e}"),
                        });
                    }
                });
            }
        }
        if changed && self.selected.as_deref() == Some(tid) {
            self.refresh_chat();
        }
    }

    fn apply_reaction_event(
        &mut self,
        tid: &str,
        msg_id: &str,
        user_id: &str,
        icon_code: Option<String>,
    ) {
        let changed = self
            .threads
            .get_mut(tid)
            .filter(|t| t.contains_msg(msg_id))
            .map(|t| t.apply_reaction(msg_id, user_id, icon_code.as_deref()))
            .unwrap_or(false);
        if let Some(db) = self.db.clone() {
            let (tid, msg_id, user_id) = (tid.to_string(), msg_id.to_string(), user_id.to_string());
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                if let Err(e) = db.apply_reaction(&tid, &msg_id, &user_id, icon_code).await {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Cache write failed: {e}"),
                    });
                }
            });
        }
        if changed && self.selected.as_deref() == Some(tid) {
            self.refresh_chat();
        }
    }

    // ================= history paging =================

    /// A global history page arrived (or the request failed / returned empty).
    fn apply_history_page(&mut self, tt: ThreadType, messages: Vec<ZaloMessage>) {
        if self.catchups.contains_key(&tt) {
            self.apply_catchup_page(tt, messages);
            return;
        }
        let page_is_empty = messages.is_empty();
        let requested_for = self.history.type_state(tt).inflight_for.clone();
        self.history.finish_page(tt, page_is_empty);

        if page_is_empty {
            // No older messages of this kind exist on the server. This is the
            // only situation that may mark conversations as done paging.
            self.refresh_chat();
            return;
        }

        // The next page continues from the oldest message of this one.
        if let Some(oldest) = messages
            .iter()
            .min_by_key(|m| m.ts)
            .filter(|m| !m.msg_id.is_empty())
        {
            self.history_cursor.insert(tt, oldest.msg_id.clone());
        }

        // Ingest every message (dedup happens per thread); track which
        // conversations received something.
        let mut touched: HashSet<String> = HashSet::new();
        for m in messages {
            touched.insert(m.thread_id.clone());
            self.ingest_with_render(m, false, false);
        }

        // Per-conversation progress for the conversation we paged for.
        if let Some(req_tid) = requested_for {
            if let Some(t) = self.threads.get_mut(&req_tid) {
                let oldest = t.messages.first().map(|m| m.msg_id.clone());
                let had = touched.contains(&req_tid);
                t.history.finish_page(had, oldest);
            }
        }

        if let Some(selected) = self.selected.clone() {
            if touched.contains(&selected) {
                self.mark_read(&selected);
            }
        }
        self.rebuild_sidebar();
        self.refresh_chat();

        // A scroll-up run may need more global pages before this conversation's
        // older messages appear; keep going until the quiet-page cap stops it.
        if let Some(sel) = self.selected.clone() {
            let keep_going = self
                .threads
                .get(&sel)
                .map(|t| t.thread_type == tt && t.history.quiet_pages > 0)
                .unwrap_or(false);
            if keep_going {
                self.request_history(&sel, true, ReqKind::Older);
            }
        }
    }

    fn apply_history_failed(&mut self, tt: ThreadType) {
        if let Some(catchup) = self.catchups.get_mut(&tt) {
            catchup.paused = true;
            self.history.finish_failure(tt);
            self.show_recovery_notice("Could not recover recent messages");
            self.refresh_chat();
            return;
        }
        // Do not touch cursors or budgets: the request may simply be retried.
        let requested_for = self
            .history
            .type_state(tt)
            .inflight_for
            .clone()
            .filter(|tid| self.threads.contains_key(tid))
            .or_else(|| {
                self.selected.clone().filter(|tid| {
                    self.threads
                        .get(tid)
                        .is_some_and(|thread| thread.thread_type == tt)
                })
            });
        self.history.finish_failure(tt);
        if let Some(tid) = requested_for {
            if let Some(t) = self.threads.get_mut(&tid) {
                t.history.finish_failure();
            }
        }
        self.refresh_chat();
    }

    /// Request the next global page for `tid`'s kind, if its per-conversation
    /// state and the global budget allow it. The answer arrives as
    /// [`UiEvent::History`]. `as_request`: scroll-up / continuation runs may
    /// page past the automatic-open page count while they are making progress.
    fn request_history(&mut self, tid: &str, as_request: bool, kind: ReqKind) {
        if self.client.is_none() || !self.connected {
            return;
        }
        let Some(t) = self.threads.get(tid) else {
            return;
        };
        let tt = t.thread_type;
        if self.catchups.contains_key(&tt) {
            self.request_catchup(tt);
            return;
        }
        if self.history.decide(tid, tt, &t.history) == crate::history::Decision::Wait {
            return;
        }
        if !as_request && t.history.pages >= AUTO_OPEN_PAGES && t.history.quiet_pages == 0 {
            return; // deeper history loads on scroll-up
        }
        self.history.begin(tt, tid, kind);
        let last_id = self.history_cursor.get(&tt).cloned();
        self.send_history(tt, last_id);
    }

    // ================= scroll-up =================

    /// Called on every vertical scroll change; starts an older-history page
    /// request when the user reaches the top of the message list.
    fn on_scroll_top(&mut self, adj: &Adjustment) {
        if adj.value() > SCROLL_TOP_PX {
            return;
        }
        if adj.upper() <= adj.page_size() {
            return; // nothing to scroll yet (or at all)
        }
        let Some(sel) = self.selected.clone() else {
            return;
        };
        if self.cache_loading.contains(&sel) || self.chat_search.is_some() {
            return;
        }
        self.older_messages();
    }

    // ================= local cache =================

    /// Cached conversations at startup: show them in the sidebar immediately.
    fn apply_cached_conversations(&mut self, convs: Vec<db::StoredConversation>) {
        for c in convs {
            let tt = db::thread_type_from_code(c.thread_type);
            let entry = self
                .threads
                .entry(c.thread_id.clone())
                .or_insert_with(|| Thread::new(tt));
            // A thread that already has live messages keeps them; only
            // remember the cached activity time / read cursor for ordering.
            let live_last = entry.messages.last().map(|m| m.ts).unwrap_or(0);
            if entry.last_read_ts < c.last_read_ts {
                entry.last_read_ts = c.last_read_ts;
            }
            self.cached_meta.insert(
                c.thread_id.clone(),
                (tt, c.last_ts.max(live_last), entry.last_read_ts),
            );
            self.conv_flags.insert(c.thread_id.clone(), c.flags());
            if c.last_ts >= entry.summary.as_ref().map(|s| s.ts).unwrap_or(0) {
                entry.unread_total = Some(c.unread);
                entry.summary = Some(crate::model::MessageSummary {
                    ts: c.last_ts,
                    name: String::new(),
                    preview: if c.is_self {
                        format!("You: {}", c.preview)
                    } else {
                        c.preview
                    },
                    is_self: c.is_self,
                });
            }
        }
        self.rebuild_sidebar();
        if let Some(login) = &self.login {
            login
                .offline
                .set_sensitive(self.db.is_some() && !self.threads.is_empty());
        }
        if let Some(sel) = self.selected.clone() {
            self.load_cached_thread(&sel);
        }
    }

    fn load_older_cache(&mut self, tid: &str) -> bool {
        if self.cache_loading.contains(tid) {
            return true;
        }
        if self.cache_exhausted.contains(tid) {
            return false;
        }
        let Some(db) = self.db.clone() else {
            return false;
        };
        let Some(before_id) = self
            .threads
            .get(tid)
            .and_then(|thread| thread.messages.first())
            .map(|message| message.msg_id.clone())
        else {
            return false;
        };
        self.cache_loading.insert(tid.to_string());
        let generation = self.cache_generation;
        let (tx, tid) = (self.tx.clone(), tid.to_string());
        self.rt.spawn(async move {
            match db
                .load_older_thread(&tid, &before_id, CACHE_RESTORE_LIMIT)
                .await
            {
                Ok(messages) => {
                    let _ = tx.unbounded_send(UiEvent::OlderCacheLoaded {
                        generation,
                        thread_id: tid,
                        messages,
                    });
                }
                Err(reason) => {
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheFailed {
                        generation,
                        thread_id: tid,
                        reason,
                    });
                }
            }
        });
        true
    }

    /// Restore one conversation's messages from disk (once).
    fn load_cached_thread(&mut self, tid: &str) {
        if self.db.is_none() {
            return;
        }
        {
            let Some(t) = self.threads.get(tid) else {
                return;
            };
            if t.cache_loaded || self.cache_loading.contains(tid) {
                return;
            }
        }
        let db = self.db.clone().expect("checked above");
        let tx = self.tx.clone();
        self.cache_loading.insert(tid.to_string());
        let generation = self.cache_generation;
        let tid_owned = tid.to_string();
        self.rt.spawn(async move {
            match db.load_thread(&tid_owned, CACHE_RESTORE_LIMIT).await {
                Ok(messages) => {
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheLoaded {
                        generation,
                        thread_id: tid_owned,
                        messages,
                    });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheFailed {
                        generation,
                        thread_id: tid_owned,
                        reason: e.to_string(),
                    });
                }
            }
        });
    }

    /// Cached messages for one conversation arrived; merge them through the
    /// same ingest path as everything else (duplicates against history pages
    /// or live messages are dropped there), then restore their decorations.
    fn apply_cached_messages(&mut self, tid: &str, rows: Vec<StoredMessage>) {
        self.cache_loading.remove(tid);
        let own_uid = self.own_uid.clone();
        for row in &rows {
            if let Some(m) = row.clone().into_message(&own_uid) {
                self.ingest_with_render(m, false, false);
            }
            let Some(t) = self.threads.get_mut(tid) else {
                continue;
            };
            t.mark_saved(&row.msg_id);
            // Receipts and reactions live parallel to the message list.
            if row.is_self {
                t.set_receipt(&row.msg_id, Receipt::from_code(row.receipt));
            }
            if let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&row.reactions) {
                for r in list {
                    let (Some(user), Some(icon)) = (
                        r.get("u").and_then(|v| v.as_str()),
                        r.get("i").and_then(|v| v.as_str()),
                    ) else {
                        continue;
                    };
                    t.apply_reaction(&row.msg_id, user, Some(icon));
                }
            }
        }
        if let Some(t) = self.threads.get_mut(tid) {
            t.cache_loaded = true;
        }
        self.prune_memory();
        if self.selected.as_deref() == Some(tid) {
            self.mark_read(tid);
            self.rebuild_sidebar();
            self.refresh_chat();
            if self.view_latest {
                self.request_history(tid, false, ReqKind::Initial);
            }
        }
    }

    fn apply_undo(&mut self, tid: &str, msg_id: Option<String>, cli_msg_id: Option<String>) {
        let recall = db::Recall {
            thread_id: tid.to_string(),
            msg_id: msg_id.unwrap_or_default(),
            cli_msg_id: cli_msg_id.unwrap_or_default(),
        };
        if recall.msg_id.is_empty() && recall.cli_msg_id.is_empty() {
            return;
        }
        if let Some(thread) = self.threads.get_mut(tid) {
            let ids: Vec<_> = thread
                .messages
                .iter()
                .filter(|message| {
                    (!recall.msg_id.is_empty() && message.msg_id == recall.msg_id)
                        || (!recall.cli_msg_id.is_empty()
                            && message.cli_msg_id == recall.cli_msg_id)
                })
                .map(|message| message.msg_id.clone())
                .collect();
            for id in ids {
                thread.remove(&id);
            }
        }
        self.recalls.push(recall.clone());
        if let Some(db) = self.db.clone() {
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                if let Err(error) = db.recall(recall).await {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Could not save recall: {error}"),
                    });
                }
            });
        }
        self.reload_metadata();
        self.rebuild_sidebar();
        if self.selected.as_deref() == Some(tid) {
            self.refresh_chat();
        }
    }

    // ================= sidebar =================

    fn name_of(&self, thread_id: &str, thread_type: ThreadType, fallback: &str) -> String {
        if !self.own_uid.is_empty() && thread_id == self.own_uid && thread_type == ThreadType::User
        {
            return "Cloud của tôi ☁️".to_string();
        }
        let map = match thread_type {
            ThreadType::Group => &self.groups,
            ThreadType::User => &self.friends,
        };
        map.get(thread_id).cloned().unwrap_or_else(|| {
            if fallback.is_empty() {
                format!("{thread_type:?} {thread_id}")
            } else {
                fallback.to_string()
            }
        })
    }

    fn rebuild_sidebar(&mut self) {
        let Some(main) = &self.main else { return };

        // Build the full sidebar model from pure state. The underlying contact
        // lists (`friends` / `groups`) and `threads` are never mutated here:
        // selection only updates `self.selected`, it never removes a contact.
        let mut convs: Vec<Conversation> = Sidebar::build(
            &self.friends,
            &self.groups,
            &self.threads,
            &self.cached_meta,
            &self.conv_flags,
            &self.search,
        );

        if !self.own_uid.is_empty() {
            if let Some(c) = convs.iter_mut().find(|c| c.thread_id == self.own_uid) {
                c.name = "Cloud của tôi ☁️".to_string();
            } else {
                convs.insert(
                    0,
                    Conversation {
                        thread_id: self.own_uid.clone(),
                        thread_type: ThreadType::User,
                        name: "Cloud của tôi ☁️".to_string(),
                        last_ts: 0,
                        preview: "Tin nhắn cá nhân & lưu trữ".to_string(),
                        is_self: false,
                        unread: 0,
                        muted: false,
                        pinned: true,
                    },
                );
            }
        }

        self.convs = convs;

        // Snapshot the data we need for GTK operations, then drop the borrow
        // before touching GTK to avoid RefCell reentrancy during signal emission.
        let selected = self.selected.clone();
        let list = main.conversations.clone();
        let suppress = self.suppress_selection.clone();
        let convs = self.convs.clone();

        // Now do GTK operations without holding a borrow on self
        suppress.store(true, Ordering::Relaxed);
        MainUi::clear_rows(&list);
        for conv in &convs {
            let row = conv_row(conv, &self.avatars);
            row.set_widget_name(&conv.thread_id);
            list.append(&row);
            if selected.as_deref() == Some(conv.thread_id.as_str()) {
                list.select_row(Some(&row));
            }
        }
        suppress.store(false, Ordering::Relaxed);
    }

    /// Single-click / activate on a sidebar row.
    pub fn select_thread(&mut self, tid: &str) {
        let recovery_paused = self.threads.get(tid).is_some_and(|thread| {
            self.catchups
                .get(&thread.thread_type)
                .is_some_and(|catchup| catchup.paused)
        });
        if self.selected.as_deref() == Some(tid)
            && self.chat_selected.as_deref() == Some(tid)
            && !recovery_paused
        {
            return; // already open
        }
        // Ensure the thread exists even if no message arrived for it yet. The
        // thread is a view-state entry only: it never removes the contact from
        // `friends`/`groups`, so the sidebar row always survives selection.
        if !self.threads.contains_key(tid) {
            let ttype = self
                .convs
                .iter()
                .find(|c| c.thread_id == tid)
                .map(|c| c.thread_type)
                .unwrap_or(ThreadType::User);
            self.threads.insert(tid.to_string(), Thread::new(ttype));
        }
        // The conversation is being looked at: quiet pages and past failures
        // may be retried.
        if let Some(t) = self.threads.get_mut(tid) {
            t.history.reset_retries();
            if let Some(catchup) = self.catchups.get_mut(&t.thread_type).filter(|c| c.paused) {
                catchup.paused = false;
                catchup.pages = 0;
            }
        }
        self.search_scope.cancel();
        self.search_request += 1;
        self.window_request += 1;
        self.window_loading = false;
        self.view_start = 0;
        self.view_latest = true;
        self.jump_anchor = None;
        // The in-conversation search applies to one conversation only.
        if self.chat_search.take().is_some() {
            if let Some(main) = &self.main {
                main.chat_search.set_text("");
                MainUi::clear_rows(&main.search_results);
                main.search_scroll.set_visible(false);
                main.search_status.set_text("");
            }
        }

        self.save_composer_draft();
        if self.selected.as_deref() != Some(tid) {
            self.image_scope.cancel();
            self.image_scope = crate::session_scope::Scope::new();
            self.image_generation += 1;
            self.image_requests.clear();
        }
        self.selected = Some(tid.to_string());
        self.prune_memory();
        self.composers.entry(tid.to_string()).or_default();
        self.restore_composer();
        self.chat_selected = None; // force a full render for the new conversation
        self.load_cached_thread(tid);
        if !self.cache_loading.contains(tid) {
            self.request_history(tid, false, ReqKind::Initial);
        }
        self.rebuild_sidebar(); // moves the selection styling
        self.refresh_chat();
        // In collapsed (narrow) mode the sidebar hides behind the content page:
        // selecting a conversation shows it again, and the composer gets focus.
        if let Some(main) = &self.main {
            if main.split.is_collapsed() {
                main.split.set_show_content(true);
            }
            let entry = main.entry.clone();
            glib::idle_add_local_once(move || {
                entry.grab_focus();
            });
        }
        self.mark_read(tid);
        self.update_conv_row(tid);
    }

    /// Retry synchronization for the currently selected conversation (used by
    /// the error state's Retry button). Does not mutate the sidebar.
    pub fn retry_history(&mut self) {
        self.resume_catchups();
        let Some(tid) = self.selected.clone() else {
            return;
        };
        if let Some(t) = self.threads.get_mut(&tid) {
            t.history.reset_retries();
        }
        self.load_cached_thread(&tid);
        self.request_history(&tid, true, ReqKind::Initial);
        self.refresh_chat();
    }

    /// Bring the chat view in line with the selected thread's messages,
    /// reusing already-rendered rows: everything outside a selection change is
    /// an append at the bottom (new messages) or a rebuild (older history /
    /// recalls) with the scroll position preserved.
    fn refresh_chat(&mut self) {
        // Snapshot the widgets so our &mut self is free while rendering.
        let (stack, message_stack, list, header_title, header_avatar, scroll) = {
            let m = match self.main.as_ref() {
                Some(m) => m,
                None => return,
            };
            (
                m.stack.clone(),
                m.message_stack.clone(),
                m.messages.clone(),
                m.header_title.clone(),
                m.header_avatar.clone(),
                m.message_scroll.clone(),
            )
        };
        // Get chat_status reference (doesn't implement Clone, so we borrow from main)
        let chat_status = self.main.as_ref().map(|m| &m.chat_status);
        // Page switch - spinner is now handled by ChatStatusWidget
        let show_page = |stack: &Stack, name: &str| {
            stack.set_visible_child_name(name);
        };

        let Some(selected) = self.selected.clone() else {
            self.chat_selected = None;
            self.chat_rendered.clear();
            self.chat_sig = 0;
            self.save_buttons.clear();
            show_page(&stack, "empty");
            return;
        };
        let Some(t) = self.threads.get(&selected) else {
            self.chat_selected = None;
            self.chat_rendered.clear();
            self.chat_sig = 0;
            self.save_buttons.clear();
            show_page(&stack, "empty");
            return;
        };
        let ttype = t.thread_type;
        let client = self.client.clone();
        let chat_name = self.name_of(&selected, ttype, "");
        let subtitle = match ttype {
            ThreadType::Group => "Group",
            ThreadType::User => "Direct message",
        };
        header_title.set_title(&chat_name);
        header_title.set_subtitle(subtitle);
        header_avatar.set_text(Some(&chat_name));
        avatars::AvatarStore::bind(&self.avatars, &header_avatar, &selected);

        // Always show the chat area when a conversation is selected
        show_page(&stack, "chat");

        if t.messages.is_empty() {
            // Only show a spinner for an actual cache read or API request.
            let type_state = self.history.type_state(ttype);
            self.chat_selected = None;
            self.chat_rendered.clear();
            self.chat_sig = 0;
            self.save_buttons.clear();

            // Determine the appropriate history status
            let status = if self.cache_loading.contains(&selected) {
                ChatStatus::LoadingCache
            } else if let Some(ref tid) = type_state.inflight_for {
                if tid == &selected || type_state.inflight_kind == Some(ReqKind::Catchup) {
                    match type_state.inflight_kind {
                        Some(ReqKind::Older) => ChatStatus::LoadingOlder,
                        _ => ChatStatus::LoadingHistory,
                    }
                } else {
                    ChatStatus::WaitingForRealtime
                }
            } else if t.history.failures > 0
                || self
                    .catchups
                    .get(&ttype)
                    .is_some_and(|catchup| catchup.paused)
            {
                ChatStatus::HistoryFailed {
                    is_initial: t.history.pages == 0,
                }
            } else {
                ChatStatus::NoMessages
            };

            if let Some(chat_status) = chat_status {
                chat_status.set_status(status);
            }
            show_page(&message_stack, "status");
            return;
        }
        show_page(&message_stack, "messages");

        let same_chat = self.chat_selected.as_deref() == Some(selected.as_str());

        let start = if self.view_latest {
            t.messages.len().saturating_sub(history_view::RENDER_LIMIT)
        } else {
            self.view_start
                .min(t.messages.len().saturating_sub(history_view::RENDER_LIMIT))
        };
        self.view_start = start;
        let visible: Vec<&ZaloMessage> = t
            .messages
            .iter()
            .skip(start)
            .take(history_view::RENDER_LIMIT)
            .collect();
        // Render items: the visible messages plus a date chip before the first
        // one and at every local-day boundary. Consecutive messages from the
        // same sender (same day, under five minutes apart) are grouped: their
        // rows skip the identity line and tuck in under the bubble above.
        let now = chrono::Local::now();
        let mut items: Vec<RenderItem> = Vec::new();
        for m in &visible {
            let (grouped, need_chip) = match items.last() {
                None => (false, true),
                Some(RenderItem::Chip { .. }) => (false, false),
                Some(RenderItem::Message { msg: p, .. }) => {
                    let grouped = groups_with(p, m);
                    (
                        grouped,
                        !grouped && local_day_key(p.ts) != local_day_key(m.ts),
                    )
                }
            };
            if need_chip {
                items.push(RenderItem::Chip {
                    key: format!("date:{}", local_day_key(m.ts)),
                    label: day_chip_label(m.ts, now),
                });
            }
            items.push(RenderItem::Message { msg: m, grouped });
        }
        let desired_ids: Vec<String> = items.iter().map(|item| item.key()).collect();
        let desired: HashSet<&str> = desired_ids.iter().map(String::as_str).collect();
        if let Some(main) = &self.main {
            main.history_label.set_text(
                if self.window_loading || self.cache_loading.contains(&selected) {
                    "Loading…"
                } else if self.view_latest {
                    ""
                } else {
                    "Browsing older messages"
                },
            );
            main.older_btn
                .set_sensitive(!self.window_loading && !self.cache_loading.contains(&selected));
            main.newer_btn
                .set_sensitive(!self.view_latest && !self.window_loading);
            main.latest_btn.set_visible(!self.view_latest);
            // The paging row only takes up space while it has something to
            // say: hidden when reading the newest messages, shown while
            // browsing history or loading.
            main.history_controls.set_visible(
                !self.view_latest
                    || self.window_loading
                    || self.cache_loading.contains(&selected),
            );
        }

        // Signature of the decorations (receipts + reactions) of the rendered
        // rows; a mismatch forces a re-render even when no message changed.
        let deco_sig = |t: &Thread, ids: &[String]| -> u64 {
            ids.iter()
                .map(|id| {
                    let mut acc = t.receipt_of(id).code() as u64;
                    for re in t.reactions_of(id) {
                        let icon = re.icon.bytes().fold(re.user_id.len() as u64, |h, b| {
                            h.wrapping_mul(31).wrapping_add(b as u64)
                        });
                        acc = acc.wrapping_mul(1_000_003).wrapping_add(icon);
                    }
                    acc
                })
                .fold(ids.len() as u64, |a, b| {
                    a.wrapping_mul(13_154_239).wrapping_add(b)
                })
        };

        let needs_full = !same_chat || deco_sig(t, &self.chat_rendered) != self.chat_sig;
        let retained_anchor = (same_chat && !self.view_latest)
            .then(|| {
                let value = scroll.vadjustment().value();
                (0..list.observe_children().n_items())
                    .filter_map(|index| list.row_at_index(index as i32))
                    .find(|row| {
                        desired.contains(row.widget_name().as_str())
                            && (row_y(row) as i32 + row.height()) as f64 > value
                    })
                    .map(|row| (row.clone(), row_y(&row) - value))
            })
            .flatten();

        // Only scroll down when the view already is at the bottom; a
        // freshly selected conversation always opens at the newest message.
        let vadj = scroll.vadjustment();
        let at_bottom = self.view_latest
            && (!same_chat
                || self.chat_rendered.is_empty()
                || vadj.value() + (vadj.page_size() * 0.5).max(200.0) >= vadj.upper());
        // Prepending older messages: remember where the viewport was so the
        // same messages stay in view after the list grows at the top.
        let scroll_restore =
            if same_chat && !self.chat_rendered.is_empty() && desired_ids != self.chat_rendered {
                Some((vadj.value(), vadj.upper()))
            } else {
                None
            };

        // The rows currently in the list, in order — the diff below uses this
        // to spot rows whose grouping context (their predecessor) changed.
        let old_keys: Vec<String> = (0..list.observe_children().n_items())
            .filter_map(|index| list.row_at_index(index as i32))
            .map(|row| row.widget_name().to_string())
            .collect();

        if needs_full {
            MainUi::clear_rows(&list);
            self.image_rows.clear();
            self.save_buttons.clear();
            self.chat_rendered.clear();
        } else {
            let obsolete: Vec<_> = (0..list.observe_children().n_items())
                .filter_map(|index| list.row_at_index(index as i32))
                .filter(|row| !desired.contains(row.widget_name().as_str()))
                .collect();
            for row in obsolete {
                list.remove(&row);
            }
            self.image_rows
                .retain(|id, _| desired.contains(id.as_str()));
            self.save_buttons
                .retain(|id, _| desired.contains(id.as_str()));
        }
        let mut existing: HashMap<_, _> = (0..list.observe_children().n_items())
            .filter_map(|index| list.row_at_index(index as i32))
            .map(|row| (row.widget_name().to_string(), row))
            .collect();

        // Grouping context depends on a row's predecessor, so whenever the
        // list changes shape mid-way — anything that is not a pure append at
        // the bottom — the row that follows the change must be rebuilt with
        // fresh context (drop it here; the render loop below recreates it).
        if !needs_full {
            let mut rebuild_followers: HashSet<String> = HashSet::new();
            let present: HashSet<&str> = old_keys.iter().map(String::as_str).collect();
            for (index, key) in old_keys.iter().enumerate() {
                if !desired.contains(key.as_str()) {
                    if let Some(next) = old_keys.get(index + 1) {
                        if desired.contains(next.as_str()) {
                            rebuild_followers.insert(next.clone());
                        }
                    }
                }
            }
            for (index, item) in items.iter().enumerate() {
                if !present.contains(item.key().as_str()) {
                    if let Some(next) = items.get(index + 1) {
                        let next_key = next.key();
                        if present.contains(next_key.as_str()) {
                            rebuild_followers.insert(next_key);
                        }
                    }
                }
            }
            for key in &rebuild_followers {
                if let Some(row) = existing.remove(key.as_str()) {
                    list.remove(&row);
                }
            }
        }

        let ctx = RowCtx {
            thread_id: &selected,
            thread_type: ttype,
            avatars: self.avatars.clone(),
            client: client.clone(),
            rt: self.rt.clone(),
            tx: self.tx.clone(),
        };
        let mut appended = false;
        let mut saves: Vec<SaveTarget> = Vec::new();
        for (row_index, item) in items.iter().enumerate() {
            let key = item.key();
            match item {
                RenderItem::Chip { label, .. } => {
                    if let Some(row) = existing.get(key.as_str()) {
                        if row.index() != row_index as i32 {
                            list.remove(row);
                            list.insert(row, row_index as i32);
                        }
                        continue;
                    }
                    let row = gtk4::ListBoxRow::builder()
                        .child(&message_rows::date_chip_row(label))
                        .selectable(false)
                        .activatable(false)
                        .build();
                    row.set_widget_name(&key);
                    list.insert(&row, row_index as i32);
                    appended = true;
                }
                RenderItem::Message { msg: m, grouped } => {
                    if let Some(row) = existing.get(key.as_str()) {
                        if row.index() != row_index as i32 {
                            list.remove(row);
                            list.insert(row, row_index as i32);
                        }
                        continue;
                    }
                    // A rebuilt row gets fresh image slots; drop the stale
                    // mapping so texture events only reach the new ones.
                    self.image_rows.remove(&m.msg_id);
                    let deco = RowDeco {
                        receipt: t.receipt_of(&m.msg_id),
                        reactions: t.reactions_of(&m.msg_id).to_vec(),
                    };
                    let (content, images, row_saves) = message_row(m, deco, &ctx, *grouped);
                    let row = gtk4::ListBoxRow::builder()
                        .child(&content)
                        .selectable(false)
                        .activatable(false)
                        .build();
                    row.set_widget_name(&m.msg_id);
                    list.insert(&row, row_index as i32);
                    for (slot, url) in images {
                        let key = format!("{}:{}", m.msg_id, url);
                        // Reuse a cached texture immediately; only fetch when
                        // neither cached nor already in flight.
                        if let Some(image) = self.image_cache.get(&key) {
                            slot.show(image);
                        } else if self.image_requests.insert(key) {
                            let tx = self.tx.clone();
                            self.rt.spawn_in(
                                self.image_scope.clone(),
                                tasks::fetch_image(url, m.msg_id.clone(), self.image_generation, tx),
                            );
                        }
                        self.image_rows
                            .entry(m.msg_id.clone())
                            .or_default()
                            .push(slot);
                    }
                    saves.extend(row_saves);
                    appended = true;
                }
            }
        }
        self.chat_selected = Some(selected.clone());
        self.chat_rendered = desired_ids;
        self.chat_sig = {
            let t = self
                .threads
                .get(&selected)
                .expect("thread kept alive across render");
            deco_sig(t, &self.chat_rendered)
        };

        // Wire the "Save" buttons of downloadable attachments up now that the
        // rows exist; the button feedback arrives via FileSaved events.
        for s in saves {
            self.save_buttons.insert(s.msg_id.clone(), s.button.clone());
            let tx = self.tx.clone();
            let rt = self.rt.clone();
            s.button.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                // Clones, not moves: the button may be clicked repeatedly
                // while a request slowly finishes (or after it failed).
                let tx = tx.clone();
                let url = s.url.clone();
                let msg_id = s.msg_id.clone();
                let filename = s.filename.clone();
                rt.spawn(tasks::save_attachment(url, msg_id, filename, tx));
            });
        }

        let jump_row = self.jump_anchor.as_ref().and_then(|id| {
            (0..list.observe_children().n_items())
                .filter_map(|index| list.row_at_index(index as i32))
                .find(|row| row.widget_name().as_str() == id)
        });
        if let Some(row) = jump_row {
            self.jump_anchor = None;
            row.add_css_class("search-match");
            let adj = vadj.clone();
            let weak_row = row.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(row) = weak_row.upgrade() {
                    adj.set_value(row_y(&row));
                }
            });
        } else if let Some((row, relative)) = retained_anchor {
            let adj = vadj.clone();
            glib::idle_add_local_once(move || {
                if row.parent().is_some() {
                    adj.set_value(row_y(&row) - relative);
                }
            });
        } else if let Some((old_value, old_upper)) = scroll_restore {
            // Keep the viewport on the messages the user was reading.
            let vadj_clone = vadj.clone();
            glib::idle_add_local_once(move || {
                let grew_by = vadj_clone.upper() - old_upper;
                vadj_clone.set_value(old_value + grew_by);
            });
        } else if appended && at_bottom {
            let vadj2 = vadj.clone();
            glib::idle_add_local_once(move || {
                vadj2.set_value(vadj2.upper());
            });
        }
    }

    /// Update one conversation row in place after a new / recalled message.
    /// Falls back to a full sidebar rebuild when the row is new or the order
    /// changed (moving it to the top).
    fn update_conv_row(&mut self, tid: &str) {
        let Some(main) = self.main.as_ref() else {
            return;
        };
        let Some(t) = self.threads.get(tid) else {
            return;
        };
        let Some(last) = &t.summary else {
            return;
        };
        let (name, last_ts, preview, is_self) = (
            self.name_of(tid, t.thread_type, &last.name),
            last.ts,
            last.preview.clone(),
            last.is_self,
        );

        let Some(pos) = self.convs.iter().position(|c| c.thread_id == tid) else {
            // Brand-new conversation: rebuild once.
            self.rebuild_sidebar();
            return;
        };

        self.convs[pos].name = name;
        self.convs[pos].last_ts = last_ts;
        self.convs[pos].preview = preview;
        self.convs[pos].is_self = is_self;
        self.convs[pos].unread = t.unread_count();

        // Sorted position after the update; rebuild when the row moved.
        let mut ordered: Vec<&Conversation> = self.convs.iter().collect();
        ordered.sort_by(|a, b| {
            b.last_ts
                .cmp(&a.last_ts)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        if ordered.iter().position(|c| c.thread_id == tid) != Some(pos) {
            self.rebuild_sidebar();
            return;
        }

        // Same place: swap the row's content widget, keep the row.
        let list = main.conversations.clone();
        for idx in 0.. {
            let Some(row) = list.row_at_index(idx) else {
                break;
            };
            if row.widget_name() == tid {
                if let Some(conv) = self.convs.iter().find(|c| c.thread_id == tid) {
                    let child = conv_row_content(conv, &self.avatars);
                    row.set_child(Some(&child));
                }
                break;
            }
        }
    }
}

fn restore_contact_snapshot(state: &mut AppState) {
    if let Some(snapshot) = state
        .cached_contacts
        .as_ref()
        .filter(|snapshot| snapshot.own_uid == state.own_uid)
    {
        state.friends.extend(snapshot.friends.clone());
        state.groups.extend(snapshot.groups.clone());
        avatars::AvatarStore::update(&state.avatars, snapshot.avatars.clone());
    }
}

fn set_online_controls(main: &MainUi, online: bool) {
    main.entry.set_sensitive(online);
    main.send.set_sensitive(online);
    main.attachment_btn.set_sensitive(online);
    main.sticker_btn.set_sensitive(online);
    main.new_chat_btn.set_sensitive(online);
    main.info_btn.set_sensitive(online);
}

/// Insert `text` into the composer at the cursor position (emoji picker).
fn insert_at_cursor(entry: &gtk4::Entry, text: &str) {
    let end = entry.text().chars().count() as i32;
    let mut pos = entry.position();
    if pos < 0 {
        pos = end;
    }
    entry.insert_text(text, &mut pos);
    entry.set_position(pos);
    entry.grab_focus();
}

fn open_forward_dialog(me: &Rc<RefCell<AppState>>, message: ZaloMessage) {
    let (window, targets, tx) = {
        let st = me.borrow();
        let Some(main) = &st.main else { return };
        if !matches!(&message.content, zca_rust::Content::Text(_)) {
            st.set_status("Only text messages can be forwarded");
            return;
        }
        let targets = st
            .convs
            .iter()
            .filter(|c| c.thread_id != message.thread_id)
            .map(|c| (c.thread_id.clone(), c.name.clone(), c.thread_type))
            .collect();
        (main.window.clone(), targets, st.tx.clone())
    };
    let tx_pick = tx;
    let message = std::rc::Rc::new(message);
    dialogs::show_forward_dialog(&window, targets, move |to_tid, to_ttype| {
        let _ = tx_pick.unbounded_send(UiEvent::ForwardTo {
            message: std::boxed::Box::new((*message).clone()),
            to_tid,
            to_ttype,
        });
    });
}

fn open_offline(me: &Rc<RefCell<AppState>>) {
    {
        let mut state = me.borrow_mut();
        if state.main.is_some() {
            return;
        }
        if state.db.is_none() || state.threads.is_empty() {
            if let Some(login) = &state.login {
                login.set_error("No saved conversations are available yet".into());
            }
            return;
        }
        state.own_uid = state
            .cached_contacts
            .as_ref()
            .map(|snapshot| snapshot.own_uid.clone())
            .unwrap_or_default();
        avatars::AvatarStore::set_online(&state.avatars, false);
        restore_contact_snapshot(&mut state);
        let app = state.app.clone();
        state.main = Some(MainUi::new(&app));
        if let Some(login) = state.login.take() {
            login.window.destroy();
        }
        set_online_controls(state.main.as_ref().unwrap(), false);
        state.set_status("Offline — browsing saved messages");
        state.rebuild_sidebar();
    }
    wire_main_actions(me);
}

fn on_ready(me: &Rc<RefCell<AppState>>, client: Client, uid: String) {
    let created_main;
    {
        let mut state = me.borrow_mut();
        state.reset_account(&uid);
        state.client = Some(client);
        avatars::AvatarStore::set_online(&state.avatars, true);
        state.own_uid = uid;
        restore_contact_snapshot(&mut state);
        created_main = state.main.is_none();
        if created_main {
            let app = state.app.clone();
            state.main = Some(MainUi::new(&app));
        }
        if let Some(login) = state.login.take() {
            login.window.destroy();
        }
        set_online_controls(state.main.as_ref().unwrap(), true);
        pending_ui::reload_previews(&state);
        state.rebuild_sidebar();
        state.refresh_chat();
    }
    if created_main {
        wire_main_actions(me);
    }
}

fn queue_view_changed(
    weak: std::rc::Weak<RefCell<AppState>>,
    window: glib::WeakRef<libadwaita::ApplicationWindow>,
) {
    glib::idle_add_local_once(move || {
        let (Some(me), Some(window)) = (weak.upgrade(), window.upgrade()) else {
            return;
        };
        let st = me.borrow();
        if st.main.as_ref().is_some_and(|main| main.window == window) {
            let _ = st.tx.unbounded_send(UiEvent::ViewChanged);
        }
    });
}

fn wire_main_actions(me: &Rc<RefCell<AppState>>) {
    {
        let st = me.borrow();
        let main = st.main.as_ref().expect("main window ready");
        let weak = Rc::downgrade(me);
        let window = main.window.downgrade();
        main.window
            .connect_is_active_notify(move |_| queue_view_changed(weak.clone(), window.clone()));
        let weak = Rc::downgrade(me);
        let window = main.window.downgrade();
        main.window
            .connect_visible_notify(move |_| queue_view_changed(weak.clone(), window.clone()));
        let weak = Rc::downgrade(me);
        let window = main.window.downgrade();
        main.split
            .connect_show_content_notify(move |_| queue_view_changed(weak.clone(), window.clone()));
    }
    let (
        conv_list,
        entry,
        send,
        message_scroll,
        search,
        attachment_btn,
        sticker_btn,
        sticker_search,
        reply_close,
        back_btn,
        info_btn,
        new_chat_btn,
        window,
        chat_search_btn,
        chat_search_revealer,
        chat_search,
        emoji_btn,
    ) = {
        let s = me.borrow();
        let m = s.main.as_ref().expect("main window ready");
        (
            m.conversations.clone(),
            m.entry.clone(),
            m.send.clone(),
            m.message_scroll.clone(),
            m.search.clone(),
            m.attachment_btn.clone(),
            m.sticker_btn.clone(),
            m.sticker_search.clone(),
            m.reply_close.clone(),
            m.back_btn.clone(),
            m.info_btn.clone(),
            m.new_chat_btn.clone(),
            m.window.clone(),
            m.chat_search_btn.clone(),
            m.chat_search_revealer.clone(),
            m.chat_search.clone(),
            m.emoji_btn.clone(),
        )
    };

    // Double click / Enter.
    let me_act = me.clone();
    conv_list.connect_row_activated(move |_, row| {
        let tid = row.widget_name().to_string();
        if !tid.is_empty() {
            me_act.borrow_mut().select_thread(&tid);
        }
    });

    let me_new_chat = me.clone();
    new_chat_btn.connect_clicked(move |_| {
        me_new_chat.borrow_mut().open_new_chat_dialog();
    });

    // Single click. Guarded: rebuilding the sidebar changes the selection
    // (and fires this signal) programmatically.
    let me_click = me.clone();
    let suppress = me_click.borrow().suppress_selection.clone();
    conv_list.connect_selected_rows_changed(move |list| {
        if suppress.load(Ordering::Relaxed) {
            return;
        }
        if let Some(row) = list.selected_row() {
            let me_click = me_click.clone();
            let row_clone = row.clone();
            // Defer to avoid RefCell reentrancy during rebuild_sidebar
            gtk4::glib::idle_add_local_once(move || {
                let tid = row_clone.widget_name().to_string();
                if !tid.is_empty() {
                    me_click.borrow_mut().select_thread(&tid);
                }
            });
        }
    });

    // Reaching the top of the message list loads older history.
    let me_scroll = me.clone();
    message_scroll
        .vadjustment()
        .connect_value_changed(move |adj| {
            let me_scroll = me_scroll.clone();
            let adj = adj.clone();
            glib::idle_add_local_once(move || {
                me_scroll.borrow_mut().on_scroll_top(&adj);
            });
        });

    let me_entry = me.clone();
    entry.connect_activate(move |_| composer::send_current(&me_entry));

    let me_draft = me.clone();
    let restoring = me.borrow().restoring_composer.clone();
    entry.connect_changed(move |entry| {
        if restoring.get() {
            return;
        }
        let mut st = me_draft.borrow_mut();
        if let Some(tid) = st.selected.clone() {
            st.composers
                .entry(tid)
                .or_default()
                .set_draft(entry.text().to_string());
        }
    });

    let me_send = me.clone();
    send.connect_clicked(move |_| composer::send_current(&me_send));

    // Attachment dialog: send image or file
    let me_attach = me.clone();
    let win_attach = window.clone();
    attachment_btn.connect_clicked(move |_| {
        let Some(tx) = me_attach.borrow().composer_sender() else {
            return;
        };
        let dialog = gtk4::FileDialog::builder()
            .title("Send File or Photo")
            .modal(true)
            .build();
        let win_clone = win_attach.clone();
        dialog.open(Some(&win_clone), gtk4::gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res {
                if let Some(path) = file.path() {
                    let _ = tx.unbounded_send(UiEvent::SendAttachment { path });
                }
            }
        });
    });

    // Cancel replying
    let me_reply_close = me.clone();
    reply_close.connect_clicked(move |_| {
        let mut s = me_reply_close.borrow_mut();
        if let Some(tid) = s.selected.clone() {
            s.composers.entry(tid).or_default().set_reply(None);
        }
        if let Some(main) = &s.main {
            main.reply_banner.set_visible(false);
        }
    });

    // The picker handles cancellation, recent stickers, errors and retries.
    let me_stk = me.clone();
    sticker_btn.connect_clicked(move |_| me_stk.borrow_mut().open_stickers());
    let me_stk_search = me.clone();
    sticker_search.connect_search_changed(move |entry| {
        let keyword = entry.text().to_string();
        let me = me_stk_search.clone();
        let generation = me.borrow().tx.generation;
        glib::idle_add_local_once(move || {
            let mut st = me.borrow_mut();
            if st.tx.generation == generation {
                st.search_stickers(&keyword);
            }
        });
    });
    let me_retry = me.clone();
    if let Some(main) = &me.borrow().main {
        main.sticker_retry.connect_clicked(move |_| {
            let mut st = me_retry.borrow_mut();
            let keyword = st.sticker_keyword.clone();
            st.search_stickers(&keyword);
        });
    }

    if let Some(main) = &me.borrow().main {
        let me_older = me.clone();
        main.older_btn
            .connect_clicked(move |_| me_older.borrow_mut().older_messages());
        let me_newer = me.clone();
        main.newer_btn
            .connect_clicked(move |_| me_newer.borrow_mut().newer_messages());
        let me_latest = me.clone();
        main.latest_btn
            .connect_clicked(move |_| me_latest.borrow_mut().latest_messages());
        let tx = me.borrow().tx.clone();
        let me_result = me.clone();
        main.search_results.connect_row_activated(move |_, row| {
            if let Some(thread_id) = me_result.borrow().selected.clone() {
                let _ = tx.unbounded_send(UiEvent::JumpToMessage {
                    thread_id,
                    msg_id: row.widget_name().to_string(),
                });
            }
        });
    }

    // Sidebar search filters the conversation list as you type.
    let me_search = me.clone();
    search.connect_search_changed(move |s| {
        // Set search string and trigger rebuild
        let me_search = me_search.clone();
        let search_text = s.text().to_lowercase();
        // Defer to avoid RefCell reentrancy during rebuild_sidebar
        gtk4::glib::idle_add_local_once(move || {
            let mut st = me_search.borrow_mut();
            st.search = search_text;
            st.rebuild_sidebar();
            // Being filtered away while looking at a conversation changes nothing
            // about it; the chat view is left as it is.
        });
    });

    // In-conversation search: the header button toggles the search bar; the
    // typed query filters the messages of the open conversation.
    {
        let revealer = chat_search_revealer.clone();
        let search_entry = chat_search.clone();
        chat_search_btn.connect_clicked(move |_| {
            let open = revealer.is_child_revealed();
            revealer.set_reveal_child(!open);
            if open {
                search_entry.set_text("");
            } else {
                search_entry.grab_focus();
            }
        });
    }
    {
        let me_chat_search = me.clone();
        let me_chat_search_stop = me.clone();
        let revealer_stop = chat_search_revealer.clone();
        chat_search.connect_search_changed(move |entry| {
            let query = entry.text().to_string();
            let me = me_chat_search.clone();
            let (thread, generation) = {
                let st = me.borrow();
                (st.selected.clone(), st.tx.generation)
            };
            glib::idle_add_local_once(move || {
                let mut st = me.borrow_mut();
                if st.selected == thread && st.tx.generation == generation {
                    st.search_saved(&query);
                }
            });
        });
        chat_search.connect_stop_search(move |_| {
            let revealer = revealer_stop.clone();
            let me_stop = me_chat_search_stop.clone();
            let mut st = me_stop.borrow_mut();
            st.search_saved("");
            let entry = st
                .main
                .as_ref()
                .map(|m| m.chat_search.clone())
                .expect("chat search present");
            entry.set_text("");
            revealer.set_reveal_child(false);
            st.refresh_chat();
        });
    }

    // Emoji picker: insert the chosen emoji into the composer at the cursor.
    {
        let pop = me.borrow().main.as_ref().map(|m| m.emoji_popover.clone());
        if let Some(pop) = pop {
            emoji_btn.connect_clicked(move |_| pop.popup());
        }
        if let Some(m) = &me.borrow().main {
            let grid = m.emoji_grid.clone();
            let pop_emoji = m.emoji_popover.clone();
            let mut child = grid.first_child();
            while let Some(fbox_child) = child {
                child = fbox_child.next_sibling();
                let inner = fbox_child
                    .downcast::<gtk4::FlowBoxChild>()
                    .ok()
                    .and_then(|c| c.child());
                let Some(inner) = inner else {
                    continue;
                };
                let Ok(btn) = inner.downcast::<Button>() else {
                    continue;
                };
                let emoji = btn.label().unwrap_or_default().to_string();
                let entry = entry.clone();
                let pop_emoji = pop_emoji.clone();
                btn.connect_clicked(move |_| {
                    insert_at_cursor(&entry, &emoji);
                    pop_emoji.popdown();
                });
            }
        }
    }

    // Right-click on a conversation row: pin / mute (local-only flags).
    {
        let me_ctx = me.clone();
        let list_ctx = conv_list.clone();
        let gesture = gtk4::GestureClick::new();
        gesture.set_button(3);
        gesture.connect_released(move |_, _, x, y| {
            let Some(row) = list_ctx.row_at_y(y as i32) else {
                return;
            };
            let tid = row.widget_name().to_string();
            if tid.is_empty() {
                return;
            }
            let (pinned, muted) = me_ctx
                .borrow()
                .conv_flags
                .get(&tid)
                .copied()
                .unwrap_or((false, false));
            let pop = gtk4::Popover::new();
            pop.set_autohide(true);
            pop.set_parent(&list_ctx);
            pop.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            let container = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            container.set_margin_top(6);
            container.set_margin_bottom(6);
            container.set_margin_start(6);
            container.set_margin_end(6);
            let pin = Button::with_label(if pinned { "Unpin" } else { "Pin" });
            pin.add_css_class("flat");
            pin.set_halign(gtk4::Align::Fill);
            let mute = Button::with_label(if muted { "Unmute" } else { "Mute" });
            mute.add_css_class("flat");
            mute.set_halign(gtk4::Align::Fill);
            let me_flag = me_ctx.clone();
            let tid_flag = tid.clone();
            let pop_pin = pop.clone();
            pin.connect_clicked(move |_| {
                me_flag
                    .borrow_mut()
                    .toggle_conv_flag(&tid_flag, crate::db::ConvFlag::Pinned);
                pop_pin.popdown();
            });
            let me_flag = me_ctx.clone();
            let tid_flag = tid.clone();
            let pop_mute = pop.clone();
            mute.connect_clicked(move |_| {
                me_flag
                    .borrow_mut()
                    .toggle_conv_flag(&tid_flag, crate::db::ConvFlag::Muted);
                pop_mute.popdown();
            });
            container.append(&pin);
            container.append(&mute);
            pop.set_child(Some(&container));
            pop.popup();
        });
        conv_list.add_controller(gesture);
    }

    // Closing the window keeps the app in the background: notifications keep
    // arriving and a click on one reopens the window. Quit (menu or Ctrl+Q)
    // exits completely.
    {
        let app = me.borrow().app.clone();
        let hold: std::cell::RefCell<Option<gtk4::gio::ApplicationHoldGuard>> =
            std::cell::RefCell::new(None);
        window.connect_close_request(move |w| {
            w.set_visible(false);
            if hold.borrow().is_none() {
                *hold.borrow_mut() = Some(app.hold());
            }
            glib::Propagation::Stop
        });
    }

    // Retry button of the chat status (error) page.
    {
        let me_retry = me.clone();
        if let Some(m) = &me.borrow().main {
            m.chat_status.connect_retry(move || {
                me_retry.borrow_mut().retry_history();
            });
        }
    }

    // Back button (visible when the split view is collapsed): show the sidebar.
    let me_back = me.clone();
    back_btn.connect_clicked(move |_| {
        if let Some(m) = &me_back.borrow().main {
            m.split.set_show_content(false);
        }
    });

    // Conversation info: group details for group threads.
    let me_info = me.clone();
    info_btn.connect_clicked(move |_| {
        let (selected, is_group, client, rt, tx, friends) = {
            let st = me_info.borrow();
            let is_group = st
                .selected
                .as_deref()
                .and_then(|tid| st.threads.get(tid))
                .map(|t| t.thread_type == ThreadType::Group)
                .unwrap_or(false);
            (
                st.selected.clone(),
                is_group,
                st.client.clone(),
                st.rt.clone(),
                st.tx.clone(),
                st.friends.clone(),
            )
        };
        let (Some(tid), Some(client)) = (selected, client) else {
            return;
        };
        if !is_group {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: "Group info is only available for group conversations".into(),
            });
            return;
        }
        rt.spawn(async move {
            match client.group_info(&tid).await {
                Ok(info) => {
                    let members = client
                        .group_members(&tid, &friends)
                        .await
                        .unwrap_or_default();
                    let _ = tx.unbounded_send(UiEvent::GroupInfoLoaded {
                        thread_id: tid,
                        info: std::boxed::Box::new(info),
                        members,
                    });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::GroupInfoFailed {
                        thread_id: tid,
                        reason: e.to_string(),
                    });
                }
            }
        });
    });

    // Window-level shortcuts: Ctrl+F focuses the conversation search,
    // Ctrl+W closes the window.
    let keys = gtk4::ShortcutController::new();
    keys.set_scope(gtk4::ShortcutScope::Global);
    {
        let search = search.clone();
        let action = gtk4::CallbackAction::new(move |_, _| {
            search.grab_focus();
            glib::Propagation::Stop
        });
        keys.add_shortcut(gtk4::Shortcut::new(
            Some(gtk4::KeyvalTrigger::new(
                gtk4::gdk::Key::f,
                gtk4::gdk::ModifierType::CONTROL_MASK,
            )),
            Some(action),
        ));
    }
    // Ctrl+Shift+F: in-conversation message search.
    {
        let revealer = chat_search_revealer.clone();
        let chat_entry = chat_search.clone();
        let action = gtk4::CallbackAction::new(move |_, _| {
            revealer.set_reveal_child(true);
            chat_entry.grab_focus();
            glib::Propagation::Stop
        });
        keys.add_shortcut(gtk4::Shortcut::new(
            Some(gtk4::KeyvalTrigger::new(
                gtk4::gdk::Key::f,
                gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::SHIFT_MASK,
            )),
            Some(action),
        ));
    }
    {
        let window = window.clone();
        let action = gtk4::CallbackAction::new(move |_, _| {
            window.close();
            glib::Propagation::Stop
        });
        keys.add_shortcut(gtk4::Shortcut::new(
            Some(gtk4::KeyvalTrigger::new(
                gtk4::gdk::Key::w,
                gtk4::gdk::ModifierType::CONTROL_MASK,
            )),
            Some(action),
        ));
    }
    window.add_controller(keys);

    // Ctrl+V in the composer: attach a clipboard image or copied files when
    // the clipboard has them; otherwise the event propagates and normal text
    // paste happens. The entry's own paste-clipboard signal (right-click menu
    // Paste) runs the same check.
    clipboard::install_paste_shortcut(me, window.upcast_ref::<Widget>(), &entry);
    clipboard::install_paste_signal(me, &entry);

    // Drag-and-drop: files or images dropped anywhere on the window are
    // queued as pending attachments through the same pipeline.
    let me_drop = me.clone();
    ingest::install_drop_target(window.upcast_ref::<Widget>(), move || {
        me_drop.borrow().composer_sender()
    });
}

/// Case-insensitive in-conversation search over what a message displays
/// (text, media labels, file names, quote previews).
fn row_y(row: &gtk4::ListBoxRow) -> f64 {
    row.parent()
        .and_then(|parent| row.compute_bounds(&parent))
        .map(|bounds| bounds.y() as f64)
        .unwrap_or(0.0)
}

#[cfg(test)]
fn message_matches(m: &ZaloMessage, query_lower: &str) -> bool {
    preview_text(&m.content, false)
        .to_lowercase()
        .contains(query_lower)
}

#[cfg(test)]
mod search_tests {
    use super::message_matches;
    use zca_rust::ZaloMessage;

    fn msg(text: &str) -> ZaloMessage {
        zca_rust::ZaloMessage::from_json(
            &serde_json::json!({
                "uidFrom": "42", "idTo": "me", "msgId": "m1", "cliMsgId": "c1",
                "ts": 100, "msgType": "webchat", "content": text,
            }),
            zca_rust::ThreadType::User,
            "me",
        )
        .unwrap()
    }

    #[test]
    fn conversation_search_matches_case_insensitively() {
        assert!(message_matches(&msg("Hello World"), "hello wor"));
        assert!(!message_matches(&msg("Hello"), "xyz"));
    }

    #[test]
    fn conversation_search_matches_media_labels() {
        // A photo message previews as "[Photo]"; files carry their name.
        let photo = zca_rust::ZaloMessage::from_json(
            &serde_json::json!({
                "uidFrom": "42", "idTo": "me", "msgId": "p1", "cliMsgId": "cp1",
                "ts": 100, "msgType": "chat.photo",
                "content": {"href": "https://example.com/i.jpg"},
            }),
            zca_rust::ThreadType::User,
            "me",
        )
        .unwrap();
        assert!(message_matches(&photo, "photo"));
    }
}

pub use crate::model::preview_text;

/// Context appended to send failures aimed at the self-chat: Zalo's web API
/// rejects messages addressed to the sender's own uid (error 114 on the DM
/// send endpoint), so notes to "Cloud của tôi" cannot go through unofficial
/// clients. The bare server code alone would read like a bug.
fn self_send_failure_hint(own_uid: &str, thread_id: &str) -> &'static str {
    if !own_uid.is_empty() && thread_id == own_uid {
        " (Zalo's web API refuses messages to the self-chat — Cloud của tôi — so notes to yourself cannot be sent yet)"
    } else {
        ""
    }
}

pub fn time_str(ts_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%H:%M").to_string(),
        None => String::new(),
    }
}

/// The local calendar day of a timestamp, as `YYYY-MM-DD` (date-chip keys).
pub(crate) fn local_day_key(ts_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

/// Human label for a date chip: Today / Yesterday / the weekday within the
/// last week / `28 Nov` (with the year when it differs from the current one).
pub(crate) fn day_chip_label(ts_ms: i64, now: chrono::DateTime<chrono::Local>) -> String {
    use chrono::{Datelike, Local, TimeZone};
    let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() else {
        return String::new();
    };
    match (now.date_naive() - dt.date_naive()).num_days() {
        0 => "Today".to_string(),
        1 => "Yesterday".to_string(),
        d if (1..7).contains(&d) => dt.format("%A").to_string(),
        _ if dt.year() == now.year() => dt.format("%d %b").to_string(),
        _ => dt.format("%d %b %Y").to_string(),
    }
}

/// Whether `m` continues a run from `prev` — same sender and direction, same
/// local day, under five minutes apart — so its row can skip the identity
/// line (avatar + sender + time) and tuck in under the bubble above.
pub(crate) fn groups_with(prev: &ZaloMessage, m: &ZaloMessage) -> bool {
    // Own messages all show as "You", whatever `uid_from` Zalo reported: the
    // own uid, or "0" when the field is missing. The self-chat ("Cloud của
    // tôi") mixes both, so compare ids only for other people's messages.
    let same_sender = m.is_self || prev.uid_from == m.uid_from;
    prev.is_self == m.is_self
        && same_sender
        && local_day_key(prev.ts) == local_day_key(m.ts)
        && m.ts >= prev.ts
        && m.ts - prev.ts < 5 * 60 * 1000
}

/// One row of the rendered chat: a message or a date-chip separator.
enum RenderItem<'a> {
    Chip { key: String, label: String },
    Message { msg: &'a ZaloMessage, grouped: bool },
}

impl RenderItem<'_> {
    /// The widget name that identifies this row in the ListBox.
    fn key(&self) -> String {
        match self {
            RenderItem::Chip { key, .. } => key.clone(),
            RenderItem::Message { msg, .. } => msg.msg_id.clone(),
        }
    }
}

/// Load application CSS from file or fallback to embedded styles.
/// Load the application stylesheet. The CSS is embedded at compile time so
/// the binary is self-contained; `data/ui.css` is the source of truth.
pub fn load_css() {
    let css = gtk4::CssProvider::new();
    css.load_from_string(include_str!("../../data/ui.css"));
    gtk4::style_context_add_provider_for_display(
        &gtk4::gdk::Display::default().expect("no default display (run in a desktop session)"),
        &css,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    fn test_message(id: &str, uid: &str, ts: i64) -> zca_rust::ZaloMessage {
        zca_rust::ZaloMessage::from_json(
            &serde_json::json!({
                "uidFrom": uid, "idTo": "me", "msgId": id, "cliMsgId": format!("cli-{id}"),
                "ts": ts, "msgType": "webchat", "content": format!("message {id}"),
            }),
            zca_rust::ThreadType::User,
            "me",
        )
        .unwrap()
    }

    #[test]
    fn self_send_failures_explain_the_cloud_limitation() {
        let hint = super::self_send_failure_hint("me", "me");
        assert!(hint.contains("Cloud của tôi"), "the self-chat gets the hint");
        assert_eq!(super::self_send_failure_hint("me", "friend"), "");
        assert_eq!(super::self_send_failure_hint("", "me"), "");
    }

    #[test]
    fn date_chips_label_days_without_needing_gtk() {
        use chrono::TimeZone;
        // 2026-11-28 is a Saturday; fix the clock so labels are exact.
        let now = chrono::Local
            .with_ymd_and_hms(2026, 11, 28, 15, 0, 0)
            .unwrap();
        let at = |y: i32, mo: u32, d: u32, h: u32| {
            chrono::Local
                .with_ymd_and_hms(y, mo, d, h, 0, 0)
                .unwrap()
                .timestamp_millis()
        };
        assert_eq!(super::day_chip_label(at(2026, 11, 28, 15), now), "Today");
        assert_eq!(super::day_chip_label(at(2026, 11, 28, 0), now), "Today");
        assert_eq!(super::day_chip_label(at(2026, 11, 27, 23), now), "Yesterday");
        assert_eq!(super::day_chip_label(at(2026, 11, 25, 9), now), "Wednesday");
        assert_eq!(super::day_chip_label(at(2026, 11, 19, 9), now), "19 Nov");
        assert_eq!(
            super::day_chip_label(at(2025, 11, 28, 9), now),
            "28 Nov 2025"
        );
    }

    #[test]
    fn grouping_breaks_on_sender_gap_day_and_order() {
        use chrono::TimeZone;
        let day = chrono::Local
            .with_ymd_and_hms(2026, 11, 28, 10, 0, 0)
            .unwrap()
            .timestamp_millis();
        let minute = 60 * 1000;
        let first = test_message("m1", "friend", day);
        let mut second = test_message("m2", "friend", day + minute);
        assert!(super::groups_with(&first, &second));
        // A run breaks when the gap exceeds five minutes.
        second.ts = day + 11 * minute;
        assert!(!super::groups_with(&first, &second));
        second.ts = day + minute;
        // ...when the sender changes...
        let other = test_message("m2", "other", day + minute);
        assert!(!super::groups_with(&first, &other));
        // ...when the direction changes...
        let mut own = test_message("m2", "me", day + minute);
        own.is_self = true;
        assert!(!super::groups_with(&first, &own));
        assert!(super::groups_with(&own, &own));
        // Own messages group whatever uid_from says ("me" or "0"): all of
        // them are "You", and the self-chat mixes both.
        let mut own_zero = test_message("m3", "0", day + 2 * minute);
        own_zero.is_self = true;
        assert!(super::groups_with(&own, &own_zero));
        // ...when the local day differs...
        let next_day = test_message("m2", "friend", day + 26 * 60 * minute);
        assert!(!super::groups_with(&first, &next_day));
        // ...and when the order is inverted (out-of-order history loads).
        let earlier = test_message("m0", "friend", day - minute);
        assert!(!super::groups_with(&second, &earlier));
        // The key is a pure function of the timestamp's local day.
        assert_eq!(
            super::local_day_key(day),
            chrono::Local
                .timestamp_millis_opt(day)
                .single()
                .unwrap()
                .format("%Y-%m-%d")
                .to_string()
        );
    }

    #[test]
    fn self_chat_renders_as_one_run_of_own_messages() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            use chrono::TimeZone;
            let noon = chrono::Local
                .with_ymd_and_hms(2026, 11, 28, 12, 0, 0)
                .unwrap()
                .timestamp_millis();
            let minute = 60 * 1000;
            {
                let mut st = state.borrow_mut();
                // "Cloud của tôi" is the own-uid thread: every message in it
                // is the account's own, with uid_from "me" or "0".
                for (id, uid, ts) in [
                    ("c1", "me", noon),
                    ("c2", "me", noon + minute),
                    ("c3", "0", noon + 2 * minute),
                ] {
                    let message = test_message(id, uid, ts);
                    assert_eq!(message.thread_id, st.own_uid);
                    assert!(message.is_self);
                    st.ingest_with_render(message, false, false);
                }
                st.select_thread("me");
                assert_eq!(
                    st.name_of("me", zca_rust::ThreadType::User, ""),
                    "Cloud của tôi ☁️"
                );
            }
            let list = state.borrow().main.as_ref().unwrap().messages.clone();
            let rows: Vec<gtk4::ListBoxRow> = (0..list.observe_children().n_items() as i32)
                .filter_map(|index| list.row_at_index(index))
                .collect();
            let names: Vec<String> = rows
                .iter()
                .map(|row| row.widget_name().to_string())
                .collect();
            assert_eq!(
                names,
                [
                    format!("date:{}", super::local_day_key(noon)),
                    "c1".to_string(),
                    "c2".to_string(),
                    "c3".to_string()
                ]
            );
            fn has_avatar(widget: &gtk4::Widget) -> bool {
                if widget.downcast_ref::<libadwaita::Avatar>().is_some() {
                    return true;
                }
                let mut child = widget.first_child();
                while let Some(current) = child {
                    if has_avatar(&current) {
                        return true;
                    }
                    child = current.next_sibling();
                }
                false
            }
            // Only the first message of the run carries the identity line.
            assert!(has_avatar(rows[1].child().as_ref().unwrap()));
            assert!(
                !has_avatar(rows[2].child().as_ref().unwrap()),
                "c2 is grouped under c1"
            );
            assert!(
                !has_avatar(rows[3].child().as_ref().unwrap()),
                "c3 groups although its uid_from is \"0\""
            );
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    fn test_state_events(
        rt: &tokio::runtime::Runtime,
    ) -> (
        Rc<std::cell::RefCell<super::AppState>>,
        futures_channel::mpsc::UnboundedReceiver<crate::event::UiEvent>,
    ) {
        use gtk4::prelude::*;
        static NEXT_APP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let app_id = format!(
            "io.github.zalogtk.tests.regression{}",
            NEXT_APP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let app = gtk4::Application::new(Some(&app_id), gtk4::gio::ApplicationFlags::NON_UNIQUE);
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let (tx, rx) = futures_channel::mpsc::unbounded();
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let mut st = super::AppState::new(app.clone(), tx, rt.handle().clone(), None, shutdown);
        st.reset_account("me");
        st.main = Some(super::MainUi::new(&app));
        (Rc::new(std::cell::RefCell::new(st)), rx)
    }

    fn test_state(rt: &tokio::runtime::Runtime) -> Rc<std::cell::RefCell<super::AppState>> {
        test_state_events(rt).0
    }

    #[test]
    fn history_read_cursor_row_reuse_and_visible_reactions_follow_events() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            {
                let mut st = state.borrow_mut();
                st.select_thread("42");
                st.history.begin(
                    zca_rust::ThreadType::User,
                    "42",
                    crate::history::ReqKind::Initial,
                );
                st.apply_history_page(
                    zca_rust::ThreadType::User,
                    vec![
                        test_message("1", "42", 100),
                        test_message("2", "42", 200),
                        test_message("other", "43", 150),
                    ],
                );
                assert_eq!(
                    st.threads["42"].last_read_ts,
                    if st.is_reading("42") { 200 } else { 0 }
                );
                assert_eq!(
                    st.threads["42"].unread_count(),
                    if st.is_reading("42") { 0 } else { 2 }
                );
                assert_eq!(st.threads["43"].unread_count(), 1);
            }
            let messages_list = state.borrow().main.as_ref().unwrap().messages.clone();
            // Rows are keyed by message id; the date chip in front of the
            // first message shifts plain index-0 lookups.
            let row_named = |id: &str| {
                (0..messages_list.observe_children().n_items() as i32)
                    .filter_map(|index| messages_list.row_at_index(index))
                    .find(|row| row.widget_name().as_str() == id)
            };
            let first = row_named("1").unwrap();
            super::AppState::handle(
                &state,
                crate::event::UiEvent::Message(Box::new(test_message("3", "42", 300))),
            );
            assert_eq!(
                row_named("1").as_ref(),
                Some(&first),
                "an appended message reuses the existing rows"
            );
            super::AppState::handle(
                &state,
                crate::event::UiEvent::Reaction {
                    thread_id: "42".into(),
                    msg_id: "1".into(),
                    user_id: "friend".into(),
                    icon_code: Some("/-heart".into()),
                },
            );
            let reacted = row_named("1").unwrap();
            assert_ne!(
                reacted, first,
                "reaction events refresh the decorated row immediately"
            );
            fn has_heart(widget: &gtk4::Widget) -> bool {
                if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
                    if label.text().contains("❤️") {
                        return true;
                    }
                }
                let mut child = widget.first_child();
                while let Some(current) = child {
                    if has_heart(&current) {
                        return true;
                    }
                    child = current.next_sibling();
                }
                false
            }
            assert!(has_heart(reacted.upcast_ref()));
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn account_switch_discards_old_state_and_late_cache_results() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            let old_generation;
            let old_request;
            {
                let mut st = state.borrow_mut();
                st.ingest(test_message("old", "42", 100), false);
                st.select_thread("42");
                st.friends.insert("42".into(), "Alice".into());
                st.composers
                    .entry("42".into())
                    .or_default()
                    .pending
                    .add("file".into(), "text/plain".into(), vec![1], 10)
                    .unwrap();
                st.main.as_ref().unwrap().entry.set_text("private draft");
                old_generation = st.cache_generation;
                old_request = st.history_requests[&zca_rust::ThreadType::User];
            }
            super::AppState::handle(
                &state,
                crate::event::UiEvent::CacheRestored(Box::new(
                    crate::account_cache::AccountCache::empty("another-account".into()),
                )),
            );
            super::AppState::handle(
                &state,
                crate::event::UiEvent::ThreadCacheLoaded {
                    generation: old_generation,
                    thread_id: "42".into(),
                    messages: vec![crate::db::StoredMessage::from_message(&test_message(
                        "old", "42", 100,
                    ))],
                },
            );
            super::AppState::handle(
                &state,
                crate::event::UiEvent::HistoryStored {
                    request_id: old_request,
                    thread_type: zca_rust::ThreadType::User,
                    messages: vec![test_message("late", "42", 200)],
                    checkpoint: None,
                    cache_error: None,
                },
            );
            let st = state.borrow();
            assert_eq!(st.own_uid, "another-account");
            assert!(st.threads.is_empty());
            assert!(st.friends.is_empty());
            assert!(st.selected.is_none());
            assert!(st.composers.is_empty());
            assert!(st.main.as_ref().unwrap().entry.text().is_empty());
            st.main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn switching_chats_preserves_composers_and_routes_delayed_send_and_paste_results() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            super::wire_main_actions(&state);
            state.borrow_mut().select_thread("a");
            let entry = state.borrow().main.as_ref().unwrap().entry.clone();
            entry.set_text("same draft");
            super::AppState::handle(
                &state,
                UiEvent::SetReplyingTo(Box::new(test_message("quote", "a", 1))),
            );
            super::AppState::handle(
                &state,
                UiEvent::ClipboardFile {
                    name: "a.txt".into(),
                    mime: "text/plain".into(),
                    bytes: vec![1],
                },
            );
            let send;
            let generation;
            {
                let mut st = state.borrow_mut();
                generation = st.tx.generation;
                let composer = st.composers.get_mut("a").unwrap();
                send = composer.begin_send("a").unwrap().unwrap();
                composer
                    .pending
                    .set_state(1, crate::pending::PendingState::Uploading);
                st.select_thread("b");
            }
            assert!(entry.text().is_empty());
            assert!(!state
                .borrow()
                .main
                .as_ref()
                .unwrap()
                .reply_banner
                .is_visible());
            entry.set_text("same draft");
            super::AppState::handle(
                &state,
                UiEvent::ClipboardFile {
                    name: "b.txt".into(),
                    mime: "text/plain".into(),
                    bytes: vec![2],
                },
            );
            super::AppState::handle(
                &state,
                UiEvent::Session {
                    generation,
                    event: Box::new(UiEvent::Conversation {
                        thread_id: "a".into(),
                        event: Box::new(UiEvent::ClipboardFile {
                            name: "late-a.txt".into(),
                            mime: "text/plain".into(),
                            bytes: vec![3],
                        }),
                    }),
                },
            );
            super::AppState::handle(
                &state,
                UiEvent::SendFailed {
                    thread_id: "a".into(),
                    send_id: send.id,
                    reason: "fixture failure".into(),
                },
            );
            assert_eq!(entry.text(), "same draft");
            {
                let st = state.borrow();
                assert_eq!(st.composers["a"].draft, "same draft");
                assert!(st.composers["a"].reply.is_some());
                assert_eq!(st.composers["a"].pending.items().len(), 2);
                assert_eq!(st.composers["b"].pending.items().len(), 1);
            }
            let retry = state
                .borrow_mut()
                .composers
                .get_mut("a")
                .unwrap()
                .begin_send("a")
                .unwrap()
                .unwrap();
            super::AppState::handle(
                &state,
                UiEvent::SendSucceeded {
                    thread_id: "a".into(),
                    send_id: retry.id,
                },
            );
            super::AppState::handle(
                &state,
                UiEvent::AttachmentSent {
                    thread_id: "a".into(),
                    id: 1,
                    file_name: "a.txt".into(),
                },
            );
            assert_eq!(
                entry.text(),
                "same draft",
                "A's completion must not clear B's identical draft"
            );
            assert_eq!(state.borrow().composers["b"].pending.items().len(), 1);
            state.borrow_mut().select_thread("a");
            assert!(entry.text().is_empty());
            assert!(!state
                .borrow()
                .main
                .as_ref()
                .unwrap()
                .reply_banner
                .is_visible());
            assert_eq!(
                state.borrow().composers["a"].pending.items()[0].name,
                "late-a.txt"
            );
            state.borrow_mut().select_thread("b");
            assert_eq!(entry.text(), "same draft");
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn obsolete_images_and_removed_previews_are_invalidated_and_eviction_releases_rows() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            state.borrow_mut().select_thread("a");
            let generation = state.borrow().image_generation;
            state.borrow_mut().image_requests.insert("image:url".into());
            state.borrow_mut().select_thread("b");
            let pixels = || crate::image_decode::Pixels {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            };
            super::AppState::handle(
                &state,
                UiEvent::ImageLoaded {
                    view_generation: generation,
                    msg_id: "image".into(),
                    url: "url".into(),
                    image: pixels().into(),
                },
            );
            assert!(!state.borrow().image_cache.contains_key("image:url"));
            super::AppState::handle(
                &state,
                UiEvent::ClipboardFile {
                    name: "file".into(),
                    mime: "text/plain".into(),
                    bytes: vec![1],
                },
            );
            super::AppState::handle(
                &state,
                UiEvent::RemovePending {
                    thread_id: "b".into(),
                    id: 1,
                },
            );
            super::AppState::handle(
                &state,
                UiEvent::PreviewLoaded {
                    thread_id: "b".into(),
                    id: 1,
                    pixels: pixels(),
                },
            );
            assert!(state.borrow().composers["b"].previews.is_empty());
            let pic = gtk4::Picture::new();
            {
                let mut st = state.borrow_mut();
                st.image_cache = crate::texture_cache::TextureCache::new(8, 1);
                st.image_rows.insert(
                    "one".into(),
                    vec![super::media::ImageSlot {
                        key: "one:url".into(),
                        pic: pic.clone(),
                        spinner: gtk4::Spinner::new(),
                        overlay: gtk4::Overlay::new(),
                        max_w: 10,
                        min_h: 1,
                        max_h: 10,
                        tick: Default::default(),
                    }],
                );
                st.image_requests.insert("one:url".into());
                st.image_requests.insert("two:url".into());
            }
            let generation = state.borrow().image_generation;
            super::AppState::handle(
                &state,
                UiEvent::ImageLoaded {
                    view_generation: generation,
                    msg_id: "one".into(),
                    url: "url".into(),
                    image: crate::image_decode::MessageImage::Animated(vec![
                        crate::image_decode::AnimationFrame {
                            pixels: pixels(),
                            delay: std::time::Duration::from_millis(40),
                        },
                        crate::image_decode::AnimationFrame {
                            pixels: pixels(),
                            delay: std::time::Duration::from_millis(80),
                        },
                    ]),
                },
            );
            assert!(pic.paintable().is_some());
            assert!(state.borrow().image_rows["one"][0].tick.borrow().is_some());
            super::AppState::handle(
                &state,
                UiEvent::ImageLoaded {
                    view_generation: generation,
                    msg_id: "two".into(),
                    url: "url".into(),
                    image: pixels().into(),
                },
            );
            assert!(
                pic.paintable().is_none(),
                "evicted textures must not remain held by widgets"
            );
            assert!(state.borrow().image_rows["one"][0].tick.borrow().is_none());
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn selected_hidden_conversation_keeps_unread_messages_and_saved_cursor() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            let path = std::env::temp_dir()
                .join(format!("zalogtk-unread-window-{}.db", std::process::id()));
            let db = crate::db::Db::open(&path).unwrap();
            {
                let mut st = state.borrow_mut();
                st.db = Some(std::sync::Arc::new(db.clone()));
                st.main.as_ref().unwrap().window.set_visible(false);
                st.select_thread("42");
            }
            super::AppState::handle(
                &state,
                UiEvent::Message(Box::new(test_message("hidden", "42", 100))),
            );
            super::AppState::handle(&state, UiEvent::ViewChanged);
            {
                let st = state.borrow();
                assert!(!st.is_reading("42"));
                assert_eq!(st.threads["42"].last_read_ts, 0);
                assert_eq!(st.threads["42"].unread_count(), 1);
            }
            super::test_support::pump_until(|| {
                rt.block_on(db.load_thread("42", 10)).unwrap().len() == 1
            });
            assert_eq!(
                rt.block_on(db.load_conversations()).unwrap()[0].last_read_ts,
                0
            );
            state.borrow().main.as_ref().unwrap().window.destroy();
            drop(state);
            drop(db);
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn stale_history_is_rejected_and_failed_cache_pages_stay_visible_without_checkpoint() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (state, mut rx) = test_state_events(&rt);
            let path = std::env::temp_dir()
                .join(format!("zalogtk-history-failure-{}.db", std::process::id()));
            let db = crate::db::Db::open(&path).unwrap();
            let tt = zca_rust::ThreadType::User;
            let saved = crate::db::HistoryState {
                thread_type: 0,
                older_cursor: Some("saved".into()),
                newest_ts: 100,
            };
            rt.block_on(db.put_history_checkpoint(vec![], 0, Some(saved.clone())))
                .unwrap();
            {
                let mut st = state.borrow_mut();
                st.db = Some(std::sync::Arc::new(db.clone()));
                st.select_thread("42");
                st.history_requests.insert(tt, 42);
                st.history.begin(tt, "42", crate::history::ReqKind::Initial);
                st.history_cursor.insert(tt, "saved".into());
                st.history_watermarks.insert(tt, 100);
                st.durable_history.insert(tt, saved.clone());
            }
            super::AppState::handle(
                &state,
                UiEvent::HistoryTimeout {
                    request_id: 42,
                    thread_type: tt,
                },
            );
            {
                let mut st = state.borrow_mut();
                st.history_requests.insert(tt, 99);
                st.history.begin(tt, "", crate::history::ReqKind::Catchup);
                st.catchups.insert(tt, crate::history::Catchup::new(100));
            }
            super::AppState::handle(
                &state,
                UiEvent::History {
                    request_id: 42,
                    thread_type: tt,
                    messages: vec![test_message("late", "42", 300)],
                },
            );
            assert!(!state.borrow().threads["42"].contains_msg("late"));
            assert!(rt.block_on(db.load_thread("42", 10)).unwrap().is_empty());
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection.execute_batch("CREATE TRIGGER fail_history BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'fixture cache failure'); END;").unwrap();
            let messages = vec![
                test_message("new", "42", 200),
                test_message("old", "42", 99),
            ];
            super::AppState::handle(
                &state,
                UiEvent::History {
                    request_id: 99,
                    thread_type: tt,
                    messages: messages.clone(),
                },
            );
            super::test_support::pump_until(|| {
                while let Ok(event) = rx.try_recv() {
                    super::AppState::handle(&state, event);
                }
                state.borrow().threads["42"].contains_msg("new")
            });
            assert!(state
                .borrow()
                .main
                .as_ref()
                .unwrap()
                .messages
                .row_at_index(0)
                .is_some());
            assert_eq!(state.borrow().history_watermarks[&tt], 100);
            assert_eq!(rt.block_on(db.load_history_state()).unwrap(), vec![saved]);
            assert!(rt.block_on(db.load_thread("42", 10)).unwrap().is_empty());
            connection
                .execute_batch("DROP TRIGGER fail_history;")
                .unwrap();
            {
                let mut st = state.borrow_mut();
                st.start_catchup();
                st.history_requests.insert(tt, 100);
                st.history.begin(tt, "", crate::history::ReqKind::Catchup);
            }
            super::AppState::handle(
                &state,
                UiEvent::History {
                    request_id: 100,
                    thread_type: tt,
                    messages,
                },
            );
            super::test_support::pump_until(|| {
                while let Ok(event) = rx.try_recv() {
                    super::AppState::handle(&state, event);
                }
                state.borrow().history_watermarks.get(&tt) == Some(&200)
            });
            assert_eq!(rt.block_on(db.load_thread("42", 10)).unwrap().len(), 2);
            assert_eq!(
                rt.block_on(db.load_history_state()).unwrap()[0].newest_ts,
                200
            );
            state.borrow().main.as_ref().unwrap().window.destroy();
            drop(connection);
            drop(state);
            drop(db);
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn expired_session_exposes_a_wired_qr_retry_button() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (state, mut rx) = test_state_events(&rt);
            {
                let mut st = state.borrow_mut();
                st.main.take().unwrap().window.destroy();
                st.open_login("fixture");
            }
            super::AppState::handle(&state, UiEvent::SessionExpired);
            let retry = state.borrow().login.as_ref().unwrap().retry.clone();
            assert!(retry.is_visible());
            retry.emit_clicked();
            assert!(matches!(rx.try_recv().unwrap(), UiEvent::RetryLogin));
            // Do not dispatch the retry in this fixture: real credentials stay untouched.
            state.borrow().login.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn authentication_rotates_offline_scope_closes_viewers_and_rejects_old_account_work() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            super::AppState::handle(
                &state,
                UiEvent::PhotoLoaded {
                    pixels: crate::image_decode::Pixels {
                        width: 1,
                        height: 1,
                        rgba: vec![0, 0, 0, 255],
                    },
                },
            );
            let viewer = state.borrow().auxiliary_windows[0].upgrade().unwrap();
            assert!(viewer.is_visible());
            let old = state.borrow().tx.clone();
            let next = old.next();
            let (shutdown, _) = tokio::sync::watch::channel(false);
            let (activated, activation) = tokio::sync::oneshot::channel();
            super::AppState::handle(
                &state,
                UiEvent::Session {
                    generation: old.generation,
                    event: Box::new(UiEvent::ActivateSession {
                        uid: "different-account".into(),
                        sender: next.clone(),
                        shutdown,
                        activated,
                    }),
                },
            );
            let retired = rt.block_on(activation).unwrap();
            assert!(retired.iter().all(|scope| scope.is_cancelled()));
            assert!(old.scope.is_cancelled());
            assert_eq!(state.borrow().tx.generation, old.generation + 1);
            assert_eq!(state.borrow().own_uid, "different-account");
            assert!(!viewer.is_visible());
            super::AppState::handle(
                &state,
                UiEvent::Session {
                    generation: old.generation,
                    event: Box::new(UiEvent::Conversation {
                        thread_id: "old-friend".into(),
                        event: Box::new(UiEvent::ClipboardFile {
                            name: "private-file".into(),
                            mime: "text/plain".into(),
                            bytes: vec![1],
                        }),
                    }),
                },
            );
            assert!(state.borrow().composers.is_empty());
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn failed_full_photo_opens_the_cached_thumbnail_preview() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            {
                let mut st = state.borrow_mut();
                let texture = crate::image_decode::texture(crate::image_decode::Pixels {
                    width: 2,
                    height: 1,
                    rgba: vec![255; 2 * 4],
                });
                st.image_cache.insert("photo:url".into(), texture.into(), 8);
            }
            let before = state.borrow().auxiliary_windows.len();
            super::AppState::handle(
                &state,
                UiEvent::PhotoFailed {
                    msg_id: "photo".into(),
                    url: "url".into(),
                    reason: "offline".into(),
                },
            );
            assert_eq!(
                state.borrow().auxiliary_windows.len(),
                before + 1,
                "a cached thumbnail still opens the viewer"
            );
            // Nothing cached: no viewer with an empty picture.
            super::AppState::handle(
                &state,
                UiEvent::PhotoFailed {
                    msg_id: "uncached".into(),
                    url: "url".into(),
                    reason: "offline".into(),
                },
            );
            assert_eq!(
                state.borrow().auxiliary_windows.len(),
                before + 1,
                "an uncached failure must not open an empty viewer"
            );
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn same_account_authentication_rearms_cancelled_loads_and_preserves_drafts() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            {
                let mut st = state.borrow_mut();
                st.select_thread("42");
                st.composers
                    .get_mut("42")
                    .unwrap()
                    .set_draft("saved offline draft".into());
                st.cache_loading.insert("42".into());
                st.image_requests.insert("old:image".into());
            }
            let old = state.borrow().tx.clone();
            let next = old.next();
            let (shutdown, _) = tokio::sync::watch::channel(false);
            let (activated, activation) = tokio::sync::oneshot::channel();
            super::AppState::handle(
                &state,
                UiEvent::Session {
                    generation: old.generation,
                    event: Box::new(UiEvent::ActivateSession {
                        uid: "me".into(),
                        sender: next,
                        shutdown,
                        activated,
                    }),
                },
            );
            rt.block_on(activation).unwrap();
            let st = state.borrow();
            assert!(old.scope.is_cancelled());
            assert!(st.cache_loading.is_empty());
            assert!(st.image_requests.is_empty());
            assert_eq!(st.composers["42"].draft, "saved offline draft");
            assert_eq!(
                st.main.as_ref().unwrap().entry.text(),
                "saved offline draft"
            );
            st.main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn delayed_session_events_cannot_modify_next_account_or_database() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            let generation;
            let path = std::env::temp_dir().join(format!(
                "zalogtk-session-isolation-{}.db",
                std::process::id()
            ));
            {
                let mut st = state.borrow_mut();
                generation = st.tx.generation;
                st.shutdown();
                st.tx = st.tx.next();
                st.rt = st.rt.with_scope(st.tx.scope.clone());
                st.reset_account("next-account");
                st.db = Some(std::sync::Arc::new(
                    crate::db::Db::open(&path)
                        .unwrap()
                        .with_scope(st.tx.scope.clone()),
                ));
            }
            let windows = state.borrow().app.windows().len();
            for event in [
                crate::event::UiEvent::Contacts {
                    friends: vec![("42".into(), "Old contact".into())],
                    groups: vec![],
                    avatars: vec![],
                },
                crate::event::UiEvent::Message(Box::new(test_message("old-send", "42", 100))),
                crate::event::UiEvent::CacheRestored(Box::new(
                    crate::account_cache::AccountCache::empty("old-account".into()),
                )),
                crate::event::UiEvent::MediaReady {
                    msg_id: "old-media".into(),
                    path: "/nonexistent".into(),
                    is_video: false,
                },
                crate::event::UiEvent::Connected,
            ] {
                super::AppState::handle(
                    &state,
                    crate::event::UiEvent::Session {
                        generation,
                        event: Box::new(event),
                    },
                );
            }
            let st = state.borrow();
            assert_eq!(st.own_uid, "next-account");
            assert!(st.friends.is_empty());
            assert!(st.threads.is_empty());
            assert!(!st.connected);
            assert_eq!(st.app.windows().len(), windows);
            assert!(rt
                .block_on(st.db.as_ref().unwrap().load_conversations())
                .unwrap()
                .is_empty());
            st.main.as_ref().unwrap().window.destroy();
            drop(st);
            drop(state);
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn reconnect_recovery_preserves_older_cursor_and_completed_boundary() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            let mut st = state.borrow_mut();
            st.select_thread("42");
            let tt = zca_rust::ThreadType::User;
            st.history_cursor.insert(tt, "older-scroll-position".into());
            st.history_watermarks.insert(tt, 100);
            st.catchups.insert(tt, crate::history::Catchup::new(100));
            st.history.begin(tt, "", crate::history::ReqKind::Catchup);
            st.apply_history_page(
                tt,
                vec![
                    test_message("new", "42", 300),
                    test_message("boundary", "42", 100),
                ],
            );
            assert_eq!(
                st.history_watermarks[&tt], 100,
                "partial recovery keeps its completed boundary"
            );
            assert_eq!(st.history_cursor[&tt], "older-scroll-position");
            st.apply_history_failed(tt);
            assert!(st.catchups[&tt].paused);
            // A later page closes the remaining gap.
            st.apply_history_page(tt, vec![test_message("older", "42", 99)]);
            assert!(!st.catchups.contains_key(&tt));
            assert_eq!(st.history_watermarks[&tt], 300);
            assert_eq!(st.history_cursor[&tt], "older-scroll-position");
            assert_eq!(
                st.history.type_state(tt).pages,
                0,
                "recovery has its own budget"
            );
            assert_eq!(
                st.threads["42"].unread_count(),
                if st.is_reading("42") { 0 } else { 3 }
            );
            st.main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn offline_restart_restores_messages_and_history_timeout_preserves_cache() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let path =
                std::env::temp_dir().join(format!("zalogtk-ui-offline-{}.db", std::process::id()));
            let db = crate::db::Db::open(&path).unwrap();
            let raw = serde_json::json!({"uidFrom": "42", "idTo": "me", "msgId": "offline-msg", "cliMsgId": "offline-cli", "ts": 123,
                "msgType": "webchat", "content": "saved while online"});
            let message =
                zca_rust::ZaloMessage::from_json(&raw, zca_rust::ThreadType::User, "me").unwrap();
            rt.block_on(db.put_history(vec![crate::db::StoredMessage::from_message(&message)], 0))
                .unwrap();
            let reopened = crate::db::Db::open(&path).unwrap();
            let convs = rt.block_on(reopened.load_conversations()).unwrap();
            let app = gtk4::Application::new(
                Some("io.github.zalogtk.tests.offline"),
                gtk4::gio::ApplicationFlags::NON_UNIQUE,
            );
            app.register(None::<&gtk4::gio::Cancellable>).unwrap();
            let (tx, mut rx) = futures_channel::mpsc::unbounded();
            let (shutdown, _) = tokio::sync::watch::channel(false);
            let state = Rc::new(std::cell::RefCell::new(super::AppState::new(
                app,
                tx,
                rt.handle().clone(),
                Some(reopened.clone()),
                shutdown,
            )));
            super::AppState::handle(
                &state,
                crate::event::UiEvent::CacheRestored(Box::new(
                    crate::account_cache::AccountCache {
                        uid: "me".into(),
                        db: Some(reopened.clone()),
                        contacts: crate::contacts::Snapshot {
                            own_uid: "me".into(),
                            friends: std::collections::HashMap::from([(
                                "42".into(),
                                "Alice".into(),
                            )]),
                            ..Default::default()
                        },
                        recalls: Vec::new(),
                        conversations: convs,
                        history: Vec::new(),
                    },
                )),
            );
            super::AppState::handle(&state, crate::event::UiEvent::OpenOffline);
            state.borrow_mut().select_thread("42");
            super::test_support::pump_until(|| {
                while let Ok(event) = rx.try_recv() {
                    super::AppState::handle(&state, event);
                }
                state.borrow().threads.get("42").unwrap().cache_loaded
            });
            {
                let st = state.borrow();
                assert!(st.client.is_none());
                assert!(!st.main.as_ref().unwrap().entry.is_sensitive());
                assert_eq!(st.friends.get("42").map(String::as_str), Some("Alice"));
                assert_eq!(
                    st.threads["42"].messages[0].text(),
                    Some("saved while online")
                );
            }
            {
                let mut st = state.borrow_mut();
                st.threads.get_mut("42").unwrap().messages.clear();
                st.threads.get_mut("42").unwrap().history.failures = 0;
                st.history.begin(
                    zca_rust::ThreadType::User,
                    "42",
                    crate::history::ReqKind::Initial,
                );
                st.history_requests.insert(zca_rust::ThreadType::User, 1);
            }
            super::AppState::handle(
                &state,
                crate::event::UiEvent::HistoryTimeout {
                    request_id: 0,
                    thread_type: zca_rust::ThreadType::User,
                },
            );
            assert!(
                state.borrow().history.user.inflight_for.is_some(),
                "stale timeout cannot cancel the current request"
            );
            super::AppState::handle(
                &state,
                crate::event::UiEvent::HistoryTimeout {
                    request_id: 1,
                    thread_type: zca_rust::ThreadType::User,
                },
            );
            assert!(state.borrow().history.user.inflight_for.is_none());
            assert_eq!(state.borrow().threads["42"].history.failures, 1);
            assert_eq!(
                rt.block_on(reopened.load_thread("42", 20)).unwrap().len(),
                1
            );
            assert_eq!(
                state
                    .borrow()
                    .main
                    .as_ref()
                    .unwrap()
                    .chat_status
                    .stack
                    .visible_child_name()
                    .as_deref(),
                Some("page")
            );
            state.borrow().main.as_ref().unwrap().window.destroy();
            let _ = std::fs::remove_file(path);
        });
    }

    #[test]
    fn contacts_event_populates_sidebar_search_and_survives_failed_refresh() {
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (tx, _rx) = futures_channel::mpsc::unbounded();
            let (shutdown, _) = tokio::sync::watch::channel(false);
            let state = Rc::new(std::cell::RefCell::new(super::AppState::new(
                gtk4::Application::new(None::<&str>, gtk4::gio::ApplicationFlags::NON_UNIQUE),
                tx,
                rt.handle().clone(),
                None,
                shutdown,
            )));
            super::AppState::handle(
                &state,
                crate::event::UiEvent::Contacts {
                    friends: vec![("42".into(), "Alice".into()), ("43".into(), "43".into())],
                    groups: Vec::new(),
                    avatars: Vec::new(),
                },
            );
            super::AppState::handle(
                &state,
                crate::event::UiEvent::Notice {
                    text: "Could not load friends: test failure".into(),
                },
            );
            let st = state.borrow();
            assert_eq!(st.friends.len(), 2);
            let results = super::Sidebar::build(
                &st.friends,
                &st.groups,
                &st.threads,
                &st.cached_meta,
                &st.conv_flags,
                "alice",
            );
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].thread_id, "42");
        });
    }

    #[test]
    fn long_conversations_keep_bounded_rows_and_reuse_overlapping_windows() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            let mut st = state.borrow_mut();
            st.selected = Some("42".into());
            for i in 0..2000 {
                let id = format!("bounded-{i}");
                st.ingest_with_render(test_message(&id, "42", i + 1), false, false);
                st.threads.get_mut("42").unwrap().mark_saved(&id);
            }
            st.prune_memory();
            st.refresh_chat();
            assert_eq!(st.threads["42"].messages.len(), 600);
            let list = st.main.as_ref().unwrap().messages.clone();
            // 200 messages plus the date chip in front of them (the test
            // messages share one day, so exactly one chip).
            assert_eq!(list.observe_children().n_items(), 201);
            let overlap_index = (0..list.observe_children().n_items() as i32)
                .filter_map(|index| list.row_at_index(index))
                .position(|row| row.widget_name().as_str().starts_with("bounded-"))
                .unwrap();
            let overlap = list.row_at_index(overlap_index as i32).unwrap();
            st.older_messages();
            assert_eq!(list.observe_children().n_items(), 201);
            let reused_index = (0..list.observe_children().n_items() as i32)
                .filter_map(|index| list.row_at_index(index))
                .position(|row| row.widget_name() == overlap.widget_name())
                .unwrap();
            assert_eq!(
                reused_index,
                overlap_index + super::history_view::RENDER_LIMIT / 2,
                "overlapping rows are reused when paging"
            );
            assert!(!st.view_latest);
            st.select_thread("43");
            assert_eq!(st.threads["42"].messages.len(), 20);
            assert_eq!(st.threads["42"].summary.as_ref().unwrap().ts, 2000);
            st.shutdown();
        });
    }

    #[test]
    fn saved_search_finds_unloaded_history_and_jumps_to_its_context() {
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let (state, mut rx) = test_state_events(&rt);
            let path =
                std::env::temp_dir().join(format!("zalogtk-ui-fts-{}.db", std::process::id()));
            let db = crate::db::Db::open(&path).unwrap();
            let rows: Vec<_> = (0..1000)
                .map(|i| {
                    let mut message = test_message(&format!("search-{i}"), "42", i + 1);
                    if i == 10 {
                        message.content = zca_rust::Content::Text("a unique buried needle".into());
                    }
                    crate::db::StoredMessage::from_message(&message)
                })
                .collect();
            rt.block_on(db.put_messages(rows, 0)).unwrap();
            {
                let mut st = state.borrow_mut();
                st.db = Some(std::sync::Arc::new(db.clone()));
                st.selected = Some("42".into());
                st.apply_cached_messages("42", rt.block_on(db.load_thread("42", 200)).unwrap());
                assert!(!st.threads["42"].contains_msg("search-10"));
            }
            super::wire_main_actions(&state);
            state.borrow_mut().search_saved("buried needle");
            super::test_support::pump_until(|| {
                while let Ok(event) = rx.try_recv() {
                    super::AppState::handle(&state, event);
                }
                state
                    .borrow()
                    .main
                    .as_ref()
                    .unwrap()
                    .search_results
                    .observe_children()
                    .n_items()
                    == 1
            });
            let row = state
                .borrow()
                .main
                .as_ref()
                .unwrap()
                .search_results
                .row_at_index(0)
                .unwrap();
            assert_eq!(row.widget_name().as_str(), "search-10");
            row.emit_by_name::<()>("activate", &[]);
            super::test_support::pump_until(|| {
                while let Ok(event) = rx.try_recv() {
                    super::AppState::handle(&state, event);
                }
                let st = state.borrow();
                st.threads["42"].contains_msg("search-10") && !st.window_loading
            });
            let st = state.borrow();
            assert!(!st.view_latest);
            assert!(st.chat_rendered.iter().any(|id| id == "search-10"));
            // Render items: up to RENDER_LIMIT messages plus a few date chips.
            assert!(st.chat_rendered.len() <= super::history_view::RENDER_LIMIT + 8);
            assert!(st.threads["42"].messages.len() <= 600);
            st.shutdown();
        });
    }

    #[test]
    fn sticker_picker_reports_errors_rejects_stale_results_and_handles_blank_search() {
        use crate::event::UiEvent;
        use gtk4::prelude::*;
        super::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let state = test_state(&rt);
            {
                let mut st = state.borrow_mut();
                st.sticker_request = 42;
                st.sticker_keyword = "haha".into();
            }
            super::AppState::handle(
                &state,
                UiEvent::StickerSearchResults {
                    request_id: 41,
                    result: Err("stale error".into()),
                },
            );
            assert!(!state
                .borrow()
                .main
                .as_ref()
                .unwrap()
                .sticker_retry
                .get_visible());
            super::AppState::handle(
                &state,
                UiEvent::StickerSearchResults {
                    request_id: 42,
                    result: Err("detail denied".into()),
                },
            );
            {
                let st = state.borrow();
                assert!(st
                    .main
                    .as_ref()
                    .unwrap()
                    .sticker_status
                    .text()
                    .contains("detail denied"));
                assert!(st.main.as_ref().unwrap().sticker_retry.get_visible());
            }
            state.borrow_mut().search_stickers("");
            let st = state.borrow();
            assert!(!st.main.as_ref().unwrap().sticker_retry.get_visible());
            assert!(!st.main.as_ref().unwrap().sticker_status.text().is_empty());
            assert_eq!(
                st.main
                    .as_ref()
                    .unwrap()
                    .sticker_grid
                    .observe_children()
                    .n_items(),
                0
            );
            st.shutdown();
        });
    }

    /// The application stylesheet must parse without a single GTK CSS parser
    /// warning. Skipped when no display is available (CI without X/Wayland).
    #[test]
    fn stylesheet_parses_without_errors() {
        super::test_support::run_gtk_test(|| {
            let _ = libadwaita::init();
            let provider = gtk4::CssProvider::new();
            let count = Rc::new(Cell::new(0u32));
            let count_cb = count.clone();
            provider.connect_parsing_error(move |_, _, _| {
                count_cb.set(count_cb.get() + 1);
            });
            provider.load_from_string(include_str!("../../data/ui.css"));
            assert_eq!(count.get(), 0, "ui.css produced GTK CSS parser warnings");
        });
    }
}
