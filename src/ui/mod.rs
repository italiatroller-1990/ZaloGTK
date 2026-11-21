//! The GTK side: the application state, event handling and message rendering.

pub mod avatars;
pub mod chat_status;
pub mod clipboard;
pub mod composer;
pub mod dialogs;
pub mod ingest;
pub mod login;
pub mod mainwin;
pub mod media;
pub mod message_rows;
pub mod new_chat;
pub mod pending_ui;
pub mod sidebar;
mod synchronization;
#[cfg(test)]
pub(crate) mod test_support;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{glib, Adjustment, Button, Picture, Stack, Widget};
use zca_rust::{Client, ThreadType, ZaloMessage};

use crate::db::{self, Db, StoredMessage};
use crate::event::UiEvent;
use crate::history::{HistoryStore, ReqKind};
use crate::model::{Receipt, Thread};
use crate::pending::{self, PendingList, PendingState};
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
/// How many clipboard images may wait in the composer at once.
const MAX_PENDING_ATTACHMENTS: usize = 10;

pub struct AppState {
    app: gtk4::Application,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
    rt: tokio::runtime::Handle,
    login: Option<LoginUi>,
    main: Option<MainUi>,
    new_chat: Option<NewChatDialog>,
    client: Option<Client>,
    own_uid: String,
    friends: DisplayNames,
    avatars: Rc<RefCell<avatars::AvatarStore>>,
    groups: DisplayNames,
    cached_contacts: Option<crate::contacts::Snapshot>,
    recalls: Vec<db::Recall>,
    sync_watermarks: HashMap<ThreadType, i64>,
    catchups: HashMap<ThreadType, crate::sync::CatchUp>,
    sync_generation: u64,
    history_requests: HashMap<ThreadType, u64>,
    sync_connected: bool,
    sync_action: Option<gtk4::gio::SimpleAction>,
    manual_sync: Option<synchronization::ManualSync>,
    cache_exhausted: HashSet<String>,
    convs: Vec<Conversation>,
    threads: HashMap<String, Thread>,
    /// Cached conversation metadata (last activity, read cursor) for threads
    /// whose messages are still on disk only.
    cached_meta: HashMap<String, (ThreadType, i64, i64)>,
    /// Threads whose disk restore is running.
    cache_loading: HashSet<String>,
    selected: Option<String>,
    /// Sidebar filter text (lowercased, empty = everything).
    search: String,
    image_client: reqwest::Client,
    image_requests: HashSet<String>,
    /// Downloaded image textures, keyed by "msg_id:url". Survives chat
    /// rebuilds so returning to a conversation shows images instantly.
    image_cache: HashMap<String, gtk4::gdk::Texture>,
    /// Image slots of the currently displayed chat, by msg id.
    image_rows: HashMap<String, Vec<ImageSlot>>,
    /// "Save" buttons of the currently displayed chat, by msg id.
    save_buttons: HashMap<String, Button>,
    /// Images pasted from the clipboard, waiting to be sent with the next
    /// message. Kept in memory (no temporary files) until sent or removed.
    pending: PendingList,
    /// Preview textures of the pending attachments, by pending id.
    pending_textures: HashMap<u64, gtk4::gdk::Texture>,

    // ---- history paging (zca-rs history() is global per thread type) ----
    /// One global page request per thread type at a time, per-conversation
    /// budgets and page cursors; the pure logic lives in `history`.
    history: HistoryStore,
    /// Oldest message id of the last fetched page, per thread type.
    history_cursor: HashMap<ThreadType, String>,

    // ---- local SQLite cache ----
    db: Option<Arc<Db>>,

    // ---- background task control ----
    /// Set on application shutdown; listener and its reconnect loop watch it.
    shutdown_tx: tokio::sync::watch::Sender<bool>,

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
    /// Message currently being replied to, if any.
    pub replying_to: Option<ZaloMessage>,
}

impl AppState {
    pub fn new(
        app: gtk4::Application,
        tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
        rt: tokio::runtime::Handle,
        db: Option<Db>,
        shutdown: tokio::sync::watch::Sender<bool>,
    ) -> Self {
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
            friends: HashMap::new(),
            groups: HashMap::new(),
            cached_contacts: None,
            recalls: Vec::new(),
            sync_watermarks: HashMap::new(),
            catchups: HashMap::new(),
            sync_generation: 0,
            history_requests: HashMap::new(),
            sync_connected: false,
            sync_action: None,
            manual_sync: None,
            cache_exhausted: HashSet::new(),
            convs: Vec::new(),
            threads: HashMap::new(),
            cached_meta: HashMap::new(),
            cache_loading: HashSet::new(),
            selected: None,
            search: String::new(),
            image_client: reqwest::Client::new(),
            image_requests: HashSet::new(),
            image_cache: HashMap::new(),
            image_rows: HashMap::new(),
            save_buttons: HashMap::new(),
            pending: PendingList::new(MAX_PENDING_ATTACHMENTS),
            pending_textures: HashMap::new(),
            history: HistoryStore::default(),
            history_cursor: HashMap::new(),
            db: db.map(Arc::new),
            shutdown_tx: shutdown,
            chat_selected: None,
            chat_rendered: Vec::new(),
            chat_sig: 0,
            suppress_selection: Arc::new(AtomicBool::new(false)),
            replying_to: None,
        }
    }

    pub fn handle(me: &Rc<RefCell<AppState>>, ev: UiEvent) {
        if let UiEvent::Ready { client, uid } = ev {
            on_ready(me, client, uid);
            return;
        }

        if matches!(ev, UiEvent::OpenOffline) {
            open_offline(me);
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
                    let app = me.borrow().app.clone();
                    me.borrow_mut().login = Some(LoginUi::new(&app));
                }
            }
            _ => {}
        }

        let mut pending_dirty = false;
        {
            let mut st = me.borrow_mut();
            match ev {
                UiEvent::Ready { .. } | UiEvent::OpenOffline => unreachable!(),
                UiEvent::CacheOpened(db) => st.db = Some(Arc::new(db)),
                UiEvent::CachedContacts(snapshot) => {
                    if !st.own_uid.is_empty() && st.own_uid == snapshot.own_uid {
                        st.friends.extend(snapshot.friends.clone());
                        st.groups.extend(snapshot.groups.clone());
                        avatars::AvatarStore::update(&st.avatars, snapshot.avatars.clone());
                        st.rebuild_sidebar();
                    }
                    st.cached_contacts = Some(snapshot);
                }
                UiEvent::CacheSyncState { states, recalls } => {
                    st.recalls.extend(recalls);
                    for state in states {
                        let tt = db::thread_type_from_code(state.thread_type);
                        st.sync_watermarks.insert(tt, state.newest_ts);
                        if let Some(cursor) = state.older_cursor {
                            st.history_cursor.insert(tt, cursor);
                        }
                    }
                }
                UiEvent::HistoryTimeout {
                    generation,
                    request_id,
                    thread_type,
                } => {
                    if generation == st.sync_generation
                        && st.history_requests.get(&thread_type) == Some(&request_id)
                        && st.history.type_state(thread_type).inflight_for.is_some()
                    {
                        st.apply_history_failed(thread_type);
                        st.set_status("Message synchronization timed out — select the chat or use Retry to try again");
                    }
                }
                UiEvent::HistoryStored {
                    generation,
                    thread_type,
                    messages,
                } => {
                    if generation == st.sync_generation {
                        st.apply_history_page(thread_type, messages);
                    }
                }
                UiEvent::OlderCacheLoaded {
                    thread_id,
                    messages,
                } => {
                    if messages.len() < CACHE_RESTORE_LIMIT as usize {
                        st.cache_exhausted.insert(thread_id.clone());
                    }
                    st.apply_cached_messages(&thread_id, messages);
                }
                UiEvent::ThreadCacheFailed { thread_id, reason } => {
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
                    st.login
                        .as_ref()
                        .unwrap()
                        .set_status("The saved session expired. Log in again by QR.");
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
                UiEvent::CacheConversations { convs } => st.apply_cached_conversations(convs),
                UiEvent::ThreadCacheLoaded {
                    thread_id,
                    messages,
                } => {
                    if messages.len() < CACHE_RESTORE_LIMIT as usize {
                        st.cache_exhausted.insert(thread_id.clone());
                    }
                    st.apply_cached_messages(&thread_id, messages);
                }
                UiEvent::History {
                    thread_type,
                    messages,
                } => st.apply_history(thread_type, messages),
                UiEvent::HistoryFailed { thread_type } => st.apply_history_failed(thread_type),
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
                UiEvent::SyncMessages => st.sync_messages(),
                UiEvent::Connected => {
                    st.sync_connected = true;
                    st.set_status("Connected");
                    st.start_catchup();
                }
                UiEvent::Disconnected { reason } => {
                    st.sync_connected = false;
                    st.interrupt_manual_sync();
                    st.set_status(&format!("Disconnected: {reason}"));
                    st.update_sync_action();
                }
                UiEvent::Reconnecting { attempt } => {
                    st.sync_connected = false;
                    st.interrupt_manual_sync();
                    st.set_status(&format!("Reconnecting… (attempt {attempt})"));
                    st.update_sync_action();
                }
                UiEvent::ListenerStopped { reason } => {
                    st.sync_connected = false;
                    st.interrupt_manual_sync();
                    // Nothing more will arrive until the supervisor retries.
                    st.history.reset_inflight();
                    st.set_status(&format!("Connection closed: {reason} — retrying soon"));
                    st.refresh_chat();
                    st.update_sync_action();
                }
                UiEvent::Notice { text } => st.set_status(&text),
                UiEvent::SetReplyingTo(m) => {
                    let sender = if m.is_self { "You" } else { &m.d_name };
                    let preview = preview_text(&m.content, m.is_self);
                    if let Some(main) = &st.main {
                        main.reply_label
                            .set_text(&format!("Replying to {sender}: {preview}"));
                        main.reply_banner.set_visible(true);
                    }
                    st.replying_to = Some(*m);
                }
                UiEvent::SendSucceeded { text } => {
                    if let Some(main) = &st.main {
                        // Only clear if the composer still holds the sent text;
                        // the user may have typed something new while sending.
                        if main.entry.text() == text {
                            main.entry.set_text("");
                        }
                    }
                }
                UiEvent::SendFailed { draft, reason } => {
                    if let Some(main) = &st.main {
                        // Restore the draft only if the composer is empty (user
                        // hasn't typed anything newer).
                        if main.entry.text().is_empty() {
                            main.entry.set_text(&draft);
                        }
                    }
                    st.set_status(&format!("Send failed: {reason}"));
                }
                UiEvent::SendAttachment { path } => {
                    if let (Some(selected), Some(client)) = (st.selected.clone(), st.client.clone())
                    {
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
                    if let (Some(selected), Some(client)) = (st.selected.clone(), st.client.clone())
                    {
                        if let Some(t) = st.threads.get(&selected) {
                            let ttype = t.thread_type;
                            let rt = st.rt.clone();
                            let tx = st.tx.clone();
                            let tid = selected.clone();
                            let own_uid = st.own_uid.clone();
                            rt.spawn(async move {
                                match client.send_sticker(&tid, ttype, &sticker).await {
                                    Ok(sent) => {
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
                                            text: format!("Sticker send failed: {e}"),
                                        });
                                    }
                                }
                            });
                        }
                    }
                }
                UiEvent::StickerSearchResults(stickers) => {
                    if let Some(main) = &st.main {
                        while let Some(child) = main.sticker_grid.first_child() {
                            main.sticker_grid.remove(&child);
                        }
                        for sticker in stickers {
                            let btn = Button::new();
                            btn.add_css_class("flat");
                            if !sticker.url.is_empty() {
                                let url = sticker.url.clone();
                                let pic = Picture::new();
                                pic.set_size_request(56, 56);
                                btn.set_child(Some(&pic));
                                let client = st.image_client.clone();
                                let url_clone = url.clone();
                                glib::MainContext::default().spawn_local(async move {
                                    if let Ok(resp) = client.get(&url_clone).send().await {
                                        if let Ok(bytes) = resp.bytes().await {
                                            let b = glib::Bytes::from_owned(bytes.to_vec());
                                            if let Ok(tex) = gtk4::gdk::Texture::from_bytes(&b) {
                                                pic.set_paintable(Some(&tex));
                                            }
                                        }
                                    }
                                });
                            } else {
                                btn.set_label("🏷️");
                            }
                            let tx = st.tx.clone();
                            let pop = main.sticker_popover.clone();
                            let stk = sticker.clone();
                            btn.connect_clicked(move |_| {
                                let _ = tx.unbounded_send(UiEvent::SendSticker(
                                    std::boxed::Box::new(stk.clone()),
                                ));
                                pop.popdown();
                            });
                            main.sticker_grid.append(&btn);
                        }
                    }
                }
                UiEvent::ImageLoaded { msg_id, url, bytes } => {
                    if let Ok(texture) =
                        gtk4::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes))
                    {
                        // Cache the texture so chat rebuilds can reuse it even
                        // after the original Picture widgets are gone.
                        let key = format!("{msg_id}:{url}");
                        st.image_cache.insert(key, texture.clone());
                        if let Some(slots) = st.image_rows.get(&msg_id) {
                            for slot in slots {
                                slot.spinner.stop();
                                slot.spinner.set_visible(false);
                                slot.pic.set_paintable(Some(&texture));
                                slot.pic.set_tooltip_text(Some("Open photo"));
                                media::fit_image_size(
                                    &slot.pic,
                                    texture.width(),
                                    texture.height(),
                                    slot.max_w,
                                    slot.min_h,
                                    slot.max_h,
                                );
                            }
                        }
                        // The row heights changed once the texture arrived:
                        // make the whole list re-measure and re-allocate rows.
                        if let Some(main) = st.main.as_ref() {
                            main.messages.queue_resize();
                        }
                    }
                }
                UiEvent::ImageFailed {
                    msg_id,
                    url,
                    reason,
                } => {
                    // Untrack the failed request so a rebuild (or a click on the
                    // placeholder) can retry it.
                    st.image_requests.remove(&format!("{msg_id}:{url}"));
                    if let Some(slots) = st.image_rows.get(&msg_id) {
                        for slot in slots {
                            slot.spinner.stop();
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
                    st.set_status(&format!(
                        "Group info loaded for {thread_id}: {} members",
                        members.len()
                    ));
                    let _ = (info, members);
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
                        let client = st.image_client.clone();
                        let tx = st.tx.clone();
                        st.rt
                            .spawn(tasks::fetch_image(client, url, msg_id.clone(), tx));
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
                        name,
                        mime,
                        bytes,
                        pending::MAX_CLIPBOARD_IMAGE_BYTES,
                    );
                }
                UiEvent::ClipboardFile { name, mime, bytes } => {
                    pending_dirty = pending_ui::add_pending_attachment(
                        &mut st,
                        name,
                        mime,
                        bytes,
                        pending::MAX_PENDING_FILE_BYTES,
                    );
                }
                UiEvent::RemovePending { id } => {
                    st.pending.remove(id);
                    st.pending_textures.remove(&id);
                    pending_dirty = true;
                }
                UiEvent::AttachmentSent { id, file_name } => {
                    st.pending.remove(id);
                    st.pending_textures.remove(&id);
                    pending_dirty = true;
                    st.set_status(&format!("Sent {file_name}"));
                }
                UiEvent::AttachmentSendFailed { id, reason } => {
                    st.pending
                        .set_state(id, PendingState::Failed(reason.clone()));
                    pending_dirty = true;
                    st.set_status(&format!("Upload failed: {reason}"));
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
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    fn set_status(&self, text: &str) {
        if let Some(m) = &self.main {
            m.set_status(Some(text.to_string()));
        }
    }

    // ================= unified message path =================

    /// The single ingest path for every message: history pages, listener
    /// events, locally sent echoes and the disk cache all go through here.
    /// Deduplicates, keeps the thread sorted, persists to the cache and
    /// updates exactly the UI pieces that changed.
    fn ingest(&mut self, m: ZaloMessage, persist: bool) {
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

        let is_new = {
            let t = self
                .threads
                .entry(tid.clone())
                .or_insert_with(|| Thread::new(m.thread_type));
            t.insert(m)
        };
        if !is_new {
            return;
        }
        if selected {
            // The open conversation is being read; the unread cursor follows.
            self.mark_read(&tid);
        }
        let read_up_to = selected
            .then(|| self.threads.get(&tid).map(|thread| thread.last_read_ts))
            .flatten();
        if let Some(row) = for_db {
            if let Some(db) = self.db.clone() {
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    // Write failures degrade to "cache off"; the app keeps
                    // working from memory, so only tell the user once.
                    if let Err(e) = db.put_message_with_read(&row, read_up_to).await {
                        let _ = tx.unbounded_send(UiEvent::Notice {
                            text: format!("Cache write failed: {e}"),
                        });
                    }
                });
            }
        }
        self.update_conv_row(&tid);
        if selected {
            self.refresh_chat();
        }
    }

    /// Mark the conversation as read up to its newest message (and persist
    /// the cursor).
    fn mark_read(&mut self, tid: &str) {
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

    fn apply_receipt(&mut self, tid: &str, msg_ids: &[String], receipt: Receipt) {
        let changed: Vec<String> = {
            let Some(t) = self.threads.get_mut(tid) else {
                return;
            };
            msg_ids
                .iter()
                .filter(|id| t.is_own(id) && t.set_receipt(id, receipt))
                .cloned()
                .collect()
        };
        if changed.is_empty() {
            return;
        }
        if let Some(db) = self.db.clone() {
            for msg_id in &changed {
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
        if self.selected.as_deref() == Some(tid) {
            self.refresh_chat(); // deco signature changed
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
            .map(|t| t.apply_reaction(msg_id, user_id, icon_code.as_deref()))
            .unwrap_or(false);
        if !changed {
            return;
        }
        if self.db.is_some() {
            if let Some(t) = self.threads.get(tid) {
                if !t.contains_msg(msg_id) {
                    return; // unknown message: nothing cached to update
                }
                if let Some(db) = self.db.clone() {
                    let db = db.clone();
                    let tx = self.tx.clone();
                    let msg_id = msg_id.to_string();
                    let json = serde_json::to_string(&t.reactions_json(&msg_id))
                        .unwrap_or_else(|_| "[]".into());
                    self.rt.spawn(async move {
                        if let Err(e) = db.set_reactions(&msg_id, json).await {
                            let _ = tx.unbounded_send(UiEvent::Notice {
                                text: format!("Cache write failed: {e}"),
                            });
                        }
                    });
                }
            }
        }
        if self.selected.as_deref() == Some(tid) {
            self.refresh_chat();
        }
    }

    // ================= history paging =================

    /// A global history page arrived (or the request failed / returned empty).
    fn apply_history_page(&mut self, tt: ThreadType, messages: Vec<ZaloMessage>) {
        let page_is_empty = messages.is_empty();
        let requested_for = self.history.type_state(tt).inflight_for.clone();
        let catchup_progress = self.catchups.get_mut(&tt).map(|catchup| {
            catchup.observe(
                messages
                    .iter()
                    .map(|message| (message.msg_id.clone(), message.ts)),
            )
        });
        if catchup_progress.is_some() {
            self.history.finish_failure(tt);
        } else {
            self.history.finish_page(tt, page_is_empty);
        }

        if page_is_empty {
            // No older messages of this kind exist on the server. This is the
            // only situation that may mark conversations as done paging.
            if let Some(catchup) = self.catchups.remove(&tt) {
                self.sync_watermarks.insert(tt, catchup.newest_ts);
                self.history.finish_page(tt, true);
            }
            self.refresh_chat();
            self.finish_manual_sync_type(tt, true);
            self.update_sync_action();
            return;
        }

        // The next page continues from the oldest message of this one.
        if let Some(oldest) = messages
            .iter()
            .min_by_key(|m| m.ts)
            .filter(|m| !m.msg_id.is_empty())
        {
            if catchup_progress.is_none() || !self.history_cursor.contains_key(&tt) {
                self.history_cursor.insert(tt, oldest.msg_id.clone());
            }
        }

        // Ingest every message (dedup happens per thread); track which
        // conversations received something.
        let mut touched: HashSet<String> = HashSet::new();
        for m in messages {
            touched.insert(m.thread_id.clone());
            self.ingest(m, false);
        }

        // Per-conversation progress for the conversation we paged for.
        if let Some(req_tid) = requested_for {
            if let Some(t) = self.threads.get_mut(&req_tid) {
                let oldest = t.messages.first().map(|m| m.msg_id.clone());
                let had = touched.contains(&req_tid);
                t.history.finish_page(had, oldest);
            }
        }

        self.rebuild_sidebar();
        self.refresh_chat();

        if let Some(progress) = catchup_progress {
            match progress {
                crate::sync::Progress::Continue => self.request_catchup(tt),
                crate::sync::Progress::Complete => {
                    if let Some(catchup) = self.catchups.remove(&tt) {
                        self.sync_watermarks.insert(tt, catchup.newest_ts);
                    }
                    if let Some(selected) = self
                        .selected
                        .clone()
                        .filter(|selected| !self.cache_loading.contains(selected))
                    {
                        self.request_history(&selected, false, ReqKind::Initial);
                    }
                    self.refresh_chat();
                    self.finish_manual_sync_type(tt, true);
                }
                crate::sync::Progress::Paused => {
                    self.apply_history_failed(tt);
                    self.set_status(
                        "Message catch-up paused at its page limit; use Retry to continue",
                    );
                }
            }
            self.update_sync_action();
            return;
        }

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
        self.update_sync_action();
    }

    fn apply_history_failed(&mut self, tt: ThreadType) {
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
        self.finish_manual_sync_type(tt, false);
        self.update_sync_action();
    }

    /// Request the next global page for `tid`'s kind, if its per-conversation
    /// state and the global budget allow it. The answer arrives as
    /// [`UiEvent::History`]. `as_request`: scroll-up / continuation runs may
    /// page past the automatic-open page count while they are making progress.
    fn request_history(&mut self, tid: &str, as_request: bool, kind: ReqKind) {
        if self.client.is_none() {
            return;
        }
        let Some(t) = self.threads.get(tid) else {
            return;
        };
        let tt = t.thread_type;
        if self.catchups.contains_key(&tt) {
            if self.history.type_state(tt).inflight_for.is_none() {
                if let Some(catchup) = self.catchups.get_mut(&tt) {
                    catchup.pages = 0;
                }
                self.request_catchup(tt);
            }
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
        if self.load_older_cache(&sel) {
            return;
        }
        // Not while the disk restore for this thread is still running.
        if self.cache_loading.contains(&sel) {
            return;
        }
        self.request_history(&sel, true, ReqKind::Older);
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
                c.thread_id,
                (tt, c.last_ts.max(live_last), entry.last_read_ts),
            );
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
        let (tx, tid) = (self.tx.clone(), tid.to_string());
        self.rt.spawn(async move {
            match db
                .load_older_thread(&tid, &before_id, CACHE_RESTORE_LIMIT)
                .await
            {
                Ok(messages) => {
                    let _ = tx.unbounded_send(UiEvent::OlderCacheLoaded {
                        thread_id: tid,
                        messages,
                    });
                }
                Err(reason) => {
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheFailed {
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
        let tid_owned = tid.to_string();
        self.rt.spawn(async move {
            match db.load_thread(&tid_owned, CACHE_RESTORE_LIMIT).await {
                Ok(messages) => {
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheLoaded {
                        thread_id: tid_owned,
                        messages,
                    });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheFailed {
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
                self.ingest(m, false);
            }
            let Some(t) = self.threads.get_mut(tid) else {
                continue;
            };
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
        if self.selected.as_deref() == Some(tid) {
            self.refresh_chat();
            self.request_history(tid, false, ReqKind::Initial);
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
        if self.selected.as_deref() == Some(tid) && self.chat_selected.as_deref() == Some(tid) {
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
        }
        self.mark_read(tid);

        self.selected = Some(tid.to_string());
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
    }

    /// Retry synchronization for the currently selected conversation (used by
    /// the error state's Retry button). Does not mutate the sidebar.
    pub fn retry_sync(&mut self) {
        let Some(tid) = self.selected.clone() else {
            return;
        };
        if let Some(t) = self.threads.get_mut(&tid) {
            t.history.reset_retries();
        }
        self.load_cached_thread(&tid);
        if let Some(tt) = self
            .threads
            .get(&tid)
            .map(|thread| thread.thread_type)
            .filter(|tt| self.catchups.contains_key(tt))
        {
            if let Some(catchup) = self.catchups.get_mut(&tt) {
                catchup.pages = 0;
            }
            self.request_catchup(tt);
        } else {
            self.request_history(&tid, true, ReqKind::Initial);
        }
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
            // Failed or paused synchronization needs a visible Retry state.
            let type_state = self.history.type_state(ttype);
            self.chat_selected = None;
            self.chat_rendered.clear();
            self.chat_sig = 0;
            self.save_buttons.clear();

            // Determine the appropriate sync status
            let status = if self.cache_loading.contains(&selected) {
                ChatStatus::LoadingCache
            } else if let Some(ref tid) = type_state.inflight_for {
                if tid == &selected {
                    match type_state.inflight_kind {
                        Some(ReqKind::Older) => ChatStatus::SyncingOlder,
                        _ => ChatStatus::SyncingInitial,
                    }
                } else {
                    ChatStatus::WaitingForRealtime
                }
            } else if t.history.failures > 0 {
                ChatStatus::HistoryFailed {
                    is_initial: t.history.pages == 0,
                }
            } else {
                ChatStatus::NoMessages
            };

            if let Some(chat_status) = chat_status {
                chat_status.set_status(status);
            }
            show_page(&message_stack, "sync");
            return;
        }
        show_page(&message_stack, "messages");

        let rendered: HashSet<&str> = self.chat_rendered.iter().map(String::as_str).collect();
        let same_chat = self.chat_selected.as_deref() == Some(selected.as_str());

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

        // Unrendered messages must be a suffix for a pure append; otherwise
        // (history filled older messages, or Undo removed one) re-render.
        let current_ids: HashSet<&str> = t.messages.iter().map(|m| m.msg_id.as_str()).collect();
        let needs_full = !same_chat
            || self
                .chat_rendered
                .iter()
                .any(|id| !current_ids.contains(id.as_str()))
            || deco_sig(t, &self.chat_rendered) != self.chat_sig
            || match t
                .messages
                .iter()
                .position(|msg| !rendered.contains(msg.msg_id.as_str()))
            {
                Some(idx) => self.chat_rendered.len() != t.messages.len() - idx,
                None => false,
            };

        // Only scroll down when the view already is at the bottom; a
        // freshly selected conversation always opens at the newest message.
        let vadj = scroll.vadjustment();
        let at_bottom = !same_chat
            || self.chat_rendered.is_empty()
            || vadj.value() + (vadj.page_size() * 0.5).max(200.0) >= vadj.upper();
        // Prepending older messages: remember where the viewport was so the
        // same messages stay in view after the list grows at the top.
        let scroll_restore = if needs_full && same_chat && !self.chat_rendered.is_empty() {
            Some((vadj.value(), vadj.upper()))
        } else {
            None
        };

        if needs_full {
            MainUi::clear_rows(&list);
            self.image_rows.clear();
            self.save_buttons.clear();
            self.chat_rendered.clear();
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
        let rendered_now: HashSet<String> = self.chat_rendered.iter().cloned().collect();
        for m in t
            .messages
            .iter()
            .filter(|m| !rendered_now.contains(m.msg_id.as_str()))
        {
            let deco = RowDeco {
                receipt: t.receipt_of(&m.msg_id),
                reactions: t.reactions_of(&m.msg_id).to_vec(),
            };
            let (row, images, row_saves) = message_row(m, deco, &ctx);
            list.append(&row);
            self.chat_rendered.push(m.msg_id.clone());
            for (slot, url) in images {
                let key = format!("{}:{}", m.msg_id, url);
                // Reuse a cached texture immediately; only fetch when neither
                // cached nor already in flight.
                if let Some(texture) = self.image_cache.get(&key) {
                    slot.spinner.stop();
                    slot.spinner.set_visible(false);
                    slot.pic.set_paintable(Some(texture));
                    slot.pic.set_tooltip_text(Some("Open photo"));
                    media::fit_image_size(
                        &slot.pic,
                        texture.width(),
                        texture.height(),
                        slot.max_w,
                        slot.min_h,
                        slot.max_h,
                    );
                } else if self.image_requests.insert(key) {
                    let client = self.image_client.clone();
                    let tx = self.tx.clone();
                    self.rt
                        .spawn(tasks::fetch_image(client, url, m.msg_id.clone(), tx));
                }
                self.image_rows
                    .entry(m.msg_id.clone())
                    .or_default()
                    .push(slot);
            }
            saves.extend(row_saves);
            appended = true;
        }
        self.chat_selected = Some(selected.clone());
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
            let image_client = self.image_client.clone();
            let tx = self.tx.clone();
            let rt = self.rt.clone();
            s.button.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                // Clones, not moves: the button may be clicked repeatedly
                // while a request slowly finishes (or after it failed).
                let image_client = image_client.clone();
                let tx = tx.clone();
                let url = s.url.clone();
                let msg_id = s.msg_id.clone();
                let filename = s.filename.clone();
                rt.spawn(tasks::save_attachment(
                    image_client,
                    url,
                    msg_id,
                    filename,
                    tx,
                ));
            });
        }

        if let Some((old_value, old_upper)) = scroll_restore {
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
        let Some(last) = t.messages.last() else {
            return;
        };
        let (name, last_ts, preview, is_self) = (
            self.name_of(tid, t.thread_type, &last.d_name),
            last.ts,
            preview_text(&last.content, last.is_self),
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
        state.rebuild_sidebar();
        state.refresh_chat();
    }
    if created_main {
        wire_main_actions(me);
    }
}

fn wire_main_actions(me: &Rc<RefCell<AppState>>) {
    let (
        conv_list,
        entry,
        send,
        message_scroll,
        search,
        attachment_btn,
        sticker_btn,
        sticker_popover,
        sticker_search,
        reply_close,
        back_btn,
        info_btn,
        new_chat_btn,
        window,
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
            m.sticker_popover.clone(),
            m.sticker_search.clone(),
            m.reply_close.clone(),
            m.back_btn.clone(),
            m.info_btn.clone(),
            m.new_chat_btn.clone(),
            m.window.clone(),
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
            let mut st = me_scroll.borrow_mut();
            st.on_scroll_top(adj);
        });

    let me_entry = me.clone();
    entry.connect_activate(move |_| composer::send_current(&me_entry));

    let me_send = me.clone();
    send.connect_clicked(move |_| composer::send_current(&me_send));

    // Attachment dialog: send image or file
    let me_attach = me.clone();
    let win_attach = window.clone();
    attachment_btn.connect_clicked(move |_| {
        let me_attach = me_attach.clone();
        let dialog = gtk4::FileDialog::builder()
            .title("Send File or Photo")
            .modal(true)
            .build();
        let win_clone = win_attach.clone();
        dialog.open(Some(&win_clone), gtk4::gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res {
                if let Some(path) = file.path() {
                    let tx = me_attach.borrow().tx.clone();
                    let _ = tx.unbounded_send(UiEvent::SendAttachment { path });
                }
            }
        });
    });

    // Cancel replying
    let me_reply_close = me.clone();
    reply_close.connect_clicked(move |_| {
        let mut s = me_reply_close.borrow_mut();
        s.replying_to = None;
        if let Some(main) = &s.main {
            main.reply_banner.set_visible(false);
        }
    });

    // Sticker popover & search
    let pop = sticker_popover.clone();
    let me_stk = me.clone();
    sticker_btn.connect_clicked(move |_| {
        pop.popup();
        let (client, rt, tx) = {
            let st = me_stk.borrow();
            (st.client.clone(), st.rt.clone(), st.tx.clone())
        };
        if let Some(client) = client {
            rt.spawn(async move {
                if let Ok(stickers) = client.search_stickers("").await {
                    let _ = tx.unbounded_send(UiEvent::StickerSearchResults(stickers));
                }
            });
        }
    });

    let me_stk_search = me.clone();
    sticker_search.connect_search_changed(move |s| {
        let kw = s.text().to_string();
        let me_search = me_stk_search.clone();
        gtk4::glib::idle_add_local_once(move || {
            let (client, rt, tx) = {
                let st = me_search.borrow();
                (st.client.clone(), st.rt.clone(), st.tx.clone())
            };
            if let Some(client) = client {
                rt.spawn(async move {
                    if let Ok(stickers) = client.search_stickers(&kw).await {
                        let _ = tx.unbounded_send(UiEvent::StickerSearchResults(stickers));
                    }
                });
            }
        });
    });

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

    // Retry button of the chat status (error) page.
    {
        let me_retry = me.clone();
        if let Some(m) = &me.borrow().main {
            m.chat_status.connect_retry(move || {
                me_retry.borrow_mut().retry_sync();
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
    let tx = me.borrow().tx.clone();
    ingest::install_drop_target(window.upcast_ref::<Widget>(), tx);
}

pub fn preview_text(content: &zca_rust::Content, is_self: bool) -> String {
    let body = match content {
        zca_rust::Content::Text(t) => t.clone(),
        zca_rust::Content::Sticker(_) => "[Sticker]".into(),
        zca_rust::Content::Gif(_) => "[GIF]".into(),
        zca_rust::Content::Attachment(a) => match a.kind {
            zca_rust::AttachmentKind::Image => "[Photo]".into(),
            zca_rust::AttachmentKind::Video => "[Video]".into(),
            zca_rust::AttachmentKind::Audio => "[Voice message]".into(),
            zca_rust::AttachmentKind::File => a
                .card
                .title
                .as_deref()
                .map(|t| format!("[File] {t}"))
                .unwrap_or_else(|| "[File]".into()),
            _ => "[Attachment]".into(),
        },
        zca_rust::Content::Link(c) => c.title.as_deref().unwrap_or("[Link]").to_string(),
        zca_rust::Content::Call {
            duration_secs: Some(s),
        } => format!("[Call] {}:{:02}", s / 60, s % 60),
        zca_rust::Content::Call { .. } => "[Call]".into(),
        zca_rust::Content::Notice { title } => format!("[{title}]"),
        // `Content` is non-exhaustive upstream.
        _ => "[Unsupported message]".into(),
    };
    if is_self {
        format!("You: {body}")
    } else {
        body
    }
}

pub fn time_str(ts_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%H:%M").to_string(),
        None => String::new(),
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

    #[test]
    fn offline_restart_restores_messages_and_failed_sync_preserves_history() {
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
            rt.block_on(db.put_history(
                vec![crate::db::StoredMessage::from_message(&message)],
                0,
                Some("offline-msg".into()),
                true,
                Some(123),
            ))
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
                crate::event::UiEvent::CachedContacts(crate::contacts::Snapshot {
                    own_uid: "me".into(),
                    friends: std::collections::HashMap::from([("42".into(), "Alice".into())]),
                    ..Default::default()
                }),
            );
            super::AppState::handle(&state, crate::event::UiEvent::CacheConversations { convs });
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
            super::AppState::handle(
                &state,
                crate::event::UiEvent::HistoryFailed {
                    thread_type: zca_rust::ThreadType::User,
                },
            );
            assert_eq!(
                rt.block_on(reopened.load_thread("42", 20)).unwrap().len(),
                1
            );
            {
                let mut st = state.borrow_mut();
                st.threads.get_mut("42").unwrap().messages.clear();
                st.threads.get_mut("42").unwrap().history.failures = 0;
                st.history.begin(
                    zca_rust::ThreadType::User,
                    "__sync__",
                    crate::history::ReqKind::Initial,
                );
                st.history_requests.insert(zca_rust::ThreadType::User, 1);
            }
            super::AppState::handle(
                &state,
                crate::event::UiEvent::HistoryTimeout {
                    generation: 0,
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
                    generation: 0,
                    request_id: 1,
                    thread_type: zca_rust::ThreadType::User,
                },
            );
            assert!(state.borrow().history.user.inflight_for.is_none());
            assert_eq!(state.borrow().threads["42"].history.failures, 1);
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
                "alice",
            );
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].thread_id, "42");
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
