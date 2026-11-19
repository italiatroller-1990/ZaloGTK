//! The GTK side: the application state, event handling and message rendering.

pub mod chat_status;
pub mod clipboard;
pub mod dialogs;
pub mod login;
pub mod mainwin;
pub mod sidebar;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{
    glib, Adjustment, Align, Box, Button, Label, Orientation, Overflow, Picture, ScrolledWindow,
    Spinner, Stack, Widget,
};
use libadwaita as adw;
use zca_rust::{Client, ReactionIcon, ThreadType, ZaloMessage};

use crate::db::{self, Db, StoredMessage};
use crate::event::UiEvent;
use crate::history::{HistoryStore, ReqKind};
use crate::model::{ReactionEntry, Receipt, Thread};
use crate::pending::{PendingAttachment, PendingList, PendingState};
use crate::tasks;
use chat_status::ChatStatus;
use login::LoginUi;
use mainwin::{DisplayNames, MainUi};
use sidebar::{conv_row, conv_row_content, Conversation, Sidebar};

/// A scroll position this close to the top of the message list counts as
/// "the user wants older messages".
const SCROLL_TOP_PX: f64 = 30.0;
/// Pages fetched automatically when a conversation is opened; deeper history
/// loads on scroll-up (bounded by the global type budget).
const AUTO_OPEN_PAGES: u32 = 3;
/// How many cached messages a conversation restores from disk.
const CACHE_RESTORE_LIMIT: u32 = 200;
/// The reaction panel, as shown in the picker: (zca-rs `rIcon` code, emoji).
const REACTION_PANEL: [(&str, &str); 6] = [
    ("/-heart", "❤️"),
    ("/-strong", "👍"),
    (":>", "😆"),
    (":o", "😮"),
    (":-((", "😭"),
    (":-h", "😡"),
];
/// How many clipboard images may wait in the composer at once.
const MAX_PENDING_ATTACHMENTS: usize = 10;
/// Max width/height of an image shown in a message bubble, in px.
/// Photo messages render at most 280px wide; the height is proportional to
/// the texture's aspect ratio, clamped to [120, 360] so GTK allocates the
/// exact vertical space and rows never overlap or clip.
const MAX_IMAGE_W: i32 = 280;
const MIN_IMAGE_H: i32 = 120;
const MAX_IMAGE_H: i32 = 360;

pub struct AppState {
    app: gtk4::Application,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
    rt: tokio::runtime::Handle,
    login: Option<LoginUi>,
    main: Option<MainUi>,
    client: Option<Client>,
    own_uid: String,
    friends: DisplayNames,
    groups: DisplayNames,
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
            rt,
            login: None,
            main: None,
            client: None,
            own_uid: String::new(),
            friends: HashMap::new(),
            groups: HashMap::new(),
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
                UiEvent::Ready { .. } => unreachable!(),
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
                UiEvent::Contacts { friends, groups } => {
                    st.friends.extend(friends);
                    st.groups.extend(groups);
                    st.rebuild_sidebar();
                }
                UiEvent::CacheConversations { convs } => st.apply_cached_conversations(convs),
                UiEvent::ThreadCacheLoaded {
                    thread_id,
                    messages,
                } => st.apply_cached_messages(&thread_id, messages),
                UiEvent::History {
                    thread_type,
                    messages,
                } => st.apply_history(thread_type, messages),
                UiEvent::HistoryFailed { thread_type } => st.apply_history_failed(thread_type),
                UiEvent::Message(m) => st.ingest(*m, true),
                UiEvent::Undo { thread_id, msg_id } => st.apply_undo(&thread_id, msg_id),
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
                UiEvent::Connected => st.set_status("Connected"),
                UiEvent::Reconnecting { attempt } => {
                    st.set_status(&format!("Reconnecting… (attempt {attempt})"))
                }
                UiEvent::ListenerStopped { reason } => {
                    // Nothing more will arrive until the supervisor retries.
                    st.history.reset_inflight();
                    st.set_status(&format!("Connection closed: {reason} — retrying soon"));
                    st.refresh_chat();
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
                UiEvent::ClearReplyingTo => {
                    st.replying_to = None;
                    if let Some(main) = &st.main {
                        main.reply_banner.set_visible(false);
                    }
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
                                fit_image_size(
                                    &slot.pic,
                                    texture.width(),
                                    texture.height(),
                                    slot.max_w,
                                    slot.min_h,
                                    slot.max_h,
                                );
                            }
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
                UiEvent::UploadStarted { path, label } => {
                    st.set_status(&format!("Uploading {label}: {}", path.display()));
                }
                UiEvent::UploadDone { path, result } => match result {
                    Ok(_) => st.set_status(&format!("Uploaded {}", path.display())),
                    Err(e) => st.set_status(&format!("Upload failed for {}: {e}", path.display())),
                },
                UiEvent::StickerSearchFailed { keyword, reason } => {
                    st.set_status(&format!("Sticker search for '{keyword}' failed: {reason}"));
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
                        }
                    }
                }
                UiEvent::ClipboardImage { name, mime, bytes } => {
                    // Refuse early when Zalo's share limits would reject the size.
                    if let Some(client) = &st.client {
                        if let Ok(limits) = client.share_limits() {
                            if bytes.len() as u64 > limits.max_bytes() {
                                st.set_status(&format!(
                                    "The clipboard image is {:.1} MB, over the {} MB limit",
                                    bytes.len() as f64 / (1024.0 * 1024.0),
                                    limits.max_size_mb
                                ));
                                return;
                            }
                        }
                    }
                    match st.pending.add(name, mime, bytes) {
                        Ok(id) => {
                            // Decode the preview texture once, keep it with the item.
                            if let Ok(tex) =
                                gtk4::gdk::Texture::from_bytes(&glib::Bytes::from_owned(
                                    st.pending
                                        .get(id)
                                        .map(|a| a.bytes.clone())
                                        .unwrap_or_default(),
                                ))
                            {
                                st.pending_textures.insert(id, tex);
                            }
                            pending_dirty = true;
                        }
                        Err(e) => st.set_status(&e),
                    }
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
            Self::render_pending(me);
        }
    }

    /// Show the login window, with an initial status text.
    pub fn open_login(&mut self, status: &str) {
        let ui = LoginUi::new(&self.app);
        ui.set_status(status);
        self.login = Some(ui);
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
        if let Some(row) = for_db {
            if let Some(db) = self.db.clone() {
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    // Write failures degrade to "cache off"; the app keeps
                    // working from memory, so only tell the user once.
                    if let Err(e) = db.put_message(&row).await {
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
    fn apply_history(&mut self, tt: ThreadType, messages: Vec<ZaloMessage>) {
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
        let mut page_by_thread: HashMap<String, Vec<StoredMessage>> = HashMap::new();
        for m in messages {
            touched.insert(m.thread_id.clone());
            if self.db.is_some() {
                page_by_thread
                    .entry(m.thread_id.clone())
                    .or_default()
                    .push(StoredMessage::from_message(&m));
            }
            self.ingest(m, false);
        }

        // Persist the page per conversation; idempotent transaction inserts.
        for (_tid, rows) in page_by_thread {
            if let Some(db) = &self.db {
                let db = db.clone();
                let tx = self.tx.clone();
                let tt_code = db::thread_type_code(tt);
                self.rt.spawn(async move {
                    if let Err(e) = db.put_messages(rows, tt_code).await {
                        let _ = tx.unbounded_send(UiEvent::Notice {
                            text: format!("Cache write failed: {e}"),
                        });
                    }
                });
            }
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
        // Do not touch cursors or budgets: the request may simply be retried.
        let requested_for = self.history.type_state(tt).inflight_for.clone();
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
        if self.client.is_none() {
            return;
        }
        let Some(t) = self.threads.get(tid) else {
            return;
        };
        let tt = t.thread_type;
        if self.history.decide(tid, tt, &t.history) == crate::history::Decision::Wait {
            return;
        }
        if !as_request && t.history.pages >= AUTO_OPEN_PAGES && t.history.quiet_pages == 0 {
            return; // deeper history loads on scroll-up
        }
        self.history.begin(tt, tid, kind);
        let last_id = self.history_cursor.get(&tt).cloned();
        let client = self.client.clone().expect("checked above");
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match client.history(tt, last_id.as_deref()).await {
                Ok(()) => {}
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Could not load history: {e}"),
                    });
                    let _ = tx.unbounded_send(UiEvent::HistoryFailed { thread_type: tt });
                }
            }
        });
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
            if c.last_ts <= 0 {
                continue;
            }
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
        if let Some(sel) = self.selected.clone() {
            self.load_cached_thread(&sel);
        }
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
            if t.cache_loaded || !t.messages.is_empty() || self.cache_loading.contains(tid) {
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
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Cache read failed: {e}"),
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
        }
    }

    fn apply_undo(&mut self, tid: &str, msg_id: Option<String>) {
        if let Some(msg_id) = msg_id {
            let removed = self
                .threads
                .get_mut(tid)
                .map(|t| t.remove(&msg_id))
                .unwrap_or(false);
            if removed {
                if let Some(db) = self.db.clone() {
                    let tx = self.tx.clone();
                    let msg_id = msg_id.clone();
                    self.rt.spawn(async move {
                        if let Err(e) = db.delete_message(&msg_id).await {
                            let _ = tx.unbounded_send(UiEvent::Notice {
                                text: format!("Cache delete failed: {e}"),
                            });
                        }
                    });
                }
            }
        }
        self.update_conv_row(tid);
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
            let row = conv_row(conv);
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
        self.request_history(tid, false, ReqKind::Initial);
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

        // Always show the chat area when a conversation is selected
        show_page(&stack, "chat");

        if t.messages.is_empty() {
            // A spinner is only honest while something may still arrive: a
            // disk restore running, a page in flight, or an initial page that
            // has not been fetched yet. Once paging is done (exhausted, out
            // of budget or stopped after failures) the thread really is empty.
            let type_state = self.history.type_state(ttype);
            let initial_page_pending = self.history.decide(&selected, ttype, &t.history)
                == crate::history::Decision::Request
                && t.history.pages == 0;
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
            } else if initial_page_pending {
                ChatStatus::SyncingInitial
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
            client: client.clone(),
            image_client: self.image_client.clone(),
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
                    fit_image_size(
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
        ordered.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then(a.name.cmp(&b.name)));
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
                    let child = conv_row_content(conv);
                    row.set_child(Some(&child));
                }
                break;
            }
        }
    }

    // ================= composer =================

    /// Send the text in the composer and any pending (clipboard) attachments
    /// to the selected conversation.
    pub fn send_current(me: &Rc<RefCell<Self>>) {
        let payload = {
            let mut s = me.borrow_mut();
            let Some(main) = &s.main else { return };
            let Some(selected) = s.selected.clone() else {
                return;
            };
            let Some(t) = s.threads.get(&selected) else {
                return;
            };
            let text = main.entry.text().to_string();
            let entry = main.entry.clone();
            let reply_banner = main.reply_banner.clone();
            let client = s.client.clone();
            let own_uid = s.own_uid.clone();
            let tx = s.tx.clone();
            let rt = s.rt.clone();
            let ttype = t.thread_type;
            let reply_to = s.replying_to.take();
            if reply_to.is_some() {
                reply_banner.set_visible(false);
            }
            // Snapshot the pending attachments and mark them uploading, so a
            // double Enter cannot start the same upload twice.
            let pending: Vec<(u64, String, Vec<u8>)> = s
                .pending
                .unsent_ids()
                .into_iter()
                .filter_map(|id| {
                    let (name, bytes) = {
                        let att = s.pending.get(id)?;
                        (att.name.clone(), att.bytes.clone())
                    };
                    s.pending.set_state(id, PendingState::Uploading);
                    Some((id, name, bytes))
                })
                .collect();
            (
                entry, selected, ttype, text, tx, rt, client, own_uid, reply_to, pending,
            )
        };
        let (_entry, tid, ttype, text, tx, rt, client, own_uid, reply_to, pending) = payload;
        let has_text = !text.trim().is_empty();
        if !has_text && pending.is_empty() {
            return;
        }
        // Don't clear the entry yet: only clear after a successful send so a
        // failure doesn't destroy the draft.
        let Some(client) = client else { return };
        if !pending.is_empty() {
            Self::render_pending(me);
        }
        // Pending clipboard images go through the same upload pipeline as
        // picked files, straight from memory (no temporary files).
        for (id, name, bytes) in pending {
            let client = client.clone();
            let tx = tx.clone();
            let tid = tid.clone();
            rt.spawn(async move {
                let upload = zca_rust::Upload::bytes(name, bytes);
                match client.send_attachment(&tid, ttype, upload, "").await {
                    Ok(sent) => {
                        let _ = tx.unbounded_send(UiEvent::AttachmentSent {
                            id,
                            file_name: sent.file_name,
                        });
                    }
                    Err(e) => {
                        let _ = tx.unbounded_send(UiEvent::AttachmentSendFailed {
                            id,
                            reason: e.to_string(),
                        });
                    }
                }
            });
        }
        if !has_text {
            return;
        }
        rt.spawn(async move {
            let send_result = match reply_to.as_ref() {
                Some(target) => {
                    client
                        .send_quote(&tid, ttype, &text, &target.reference())
                        .await
                }
                None => client.send_text(&tid, ttype, &text).await,
            };
            match send_result {
                Ok(sent) => {
                    // Clear the composer only now that the send succeeded.
                    let _ = tx.unbounded_send(UiEvent::SendSucceeded { text: text.clone() });
                    // Show our own message right away; the server echo dedupes
                    // against it in the ingest path (same msg id). Without an
                    // id we wait for the echo.
                    if let Some(msg_id) = sent.msg_id.filter(|id| !id.is_empty()) {
                        let quote = reply_to.as_ref().map(|q| zca_rust::Quote {
                            owner_id: Some(q.uid_from.clone()),
                            from_name: Some(q.d_name.clone()),
                            text: match &q.content {
                                zca_rust::Content::Text(t) => Some(t.clone()),
                                _ => None,
                            },
                            msg_id: Some(q.msg_id.clone()),
                            cli_msg_id: Some(q.cli_msg_id.clone()),
                        });
                        let msg = ZaloMessage {
                            msg_id,
                            cli_msg_id: sent.client_id.to_string(),
                            uid_from: own_uid,
                            id_to: tid.clone(),
                            d_name: String::new(),
                            ts: chrono::Utc::now().timestamp_millis(),
                            msg_type: "webchat".into(),
                            thread_id: tid.clone(),
                            thread_type: ttype,
                            is_self: true,
                            content: zca_rust::Content::Text(text),
                            quote,
                            mentions: Vec::new(),
                            mentions_me: false,
                            ttl: 0,
                            property_ext: serde_json::Value::Null,
                            raw: sent.raw,
                        };
                        let _ = tx.unbounded_send(UiEvent::Message(std::boxed::Box::new(msg)));
                    }
                }
                Err(e) => {
                    // Restore the draft if the user hasn't typed anything newer.
                    let _ = tx.unbounded_send(UiEvent::SendFailed {
                        draft: text,
                        reason: e.to_string(),
                    });
                }
            }
        });
    }

    /// Rebuild the pending-attachment strip above the composer from state.
    pub fn render_pending(me: &Rc<RefCell<Self>>) {
        let s = me.borrow();
        let Some(main) = &s.main else { return };
        let container = main.pending_box.clone();
        let scroll = main.pending_scroll.clone();
        while let Some(child) = container.first_child() {
            container.remove(&child);
        }
        for att in s.pending.items() {
            let texture = s.pending_textures.get(&att.id);
            container.append(&pending_item_widget(att, texture, &s.tx));
        }
        scroll.set_visible(!s.pending.is_empty());
    }
}

/// One pending attachment in the composer strip: a 72×72 thumbnail with a
/// remove button, a spinner while uploading, and an error frame on failure.
fn pending_item_widget(
    att: &PendingAttachment,
    texture: Option<&gtk4::gdk::Texture>,
    tx: &futures_channel::mpsc::UnboundedSender<UiEvent>,
) -> Box {
    let pic = match texture {
        Some(t) => Picture::for_paintable(t),
        None => Picture::new(),
    };
    pic.set_content_fit(gtk4::ContentFit::Cover);
    pic.set_size_request(72, 72);
    pic.add_css_class("pending-thumb");
    pic.set_overflow(Overflow::Hidden);

    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&pic));

    if matches!(att.state, PendingState::Uploading) {
        let spinner = Spinner::new();
        spinner.set_halign(Align::Center);
        spinner.set_valign(Align::Center);
        spinner.start();
        overlay.add_overlay(&spinner);
    }

    let remove = Button::from_icon_name("window-close-symbolic");
    remove.add_css_class("flat");
    remove.add_css_class("circular");
    remove.add_css_class("pending-remove");
    remove.set_halign(Align::End);
    remove.set_valign(Align::Start);
    remove.set_tooltip_text(Some("Remove"));
    let id = att.id;
    let tx = tx.clone();
    remove.connect_clicked(move |_| {
        let _ = tx.unbounded_send(UiEvent::RemovePending { id });
    });
    overlay.add_overlay(&remove);

    let frame = Box::new(Orientation::Vertical, 0);
    if matches!(att.state, PendingState::Failed(_)) {
        frame.add_css_class("pending-failed");
        if let PendingState::Failed(reason) = &att.state {
            frame.set_tooltip_text(Some(&format!(
                "Upload failed: {reason} — press Send to retry, or remove"
            )));
        }
    } else {
        frame.set_tooltip_text(Some(&att.name));
    }
    frame.append(&overlay);
    frame
}

/// Set the picture's explicit size request from the texture's aspect ratio:
/// width capped at `max_w` (never upscaled), height proportional and clamped
/// to [min_h, max_h]. With `content-fit: contain` the paintable letterboxes
/// inside this box, so the image is never sliced. `queue_resize` makes the
/// list recalculate the row height once the async texture arrives.
fn fit_image_size(pic: &Picture, w: i32, h: i32, max_w: i32, min_h: i32, max_h: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let scale = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    let nw = ((w as f64) * scale).round().max(1.0) as i32;
    let nh = (((h as f64) * scale).round() as i32).clamp(min_h.max(1), max_h);
    pic.set_size_request(nw, nh);
    pic.queue_resize();
}

/// One image in a message row: the picture plus the spinner shown while the
/// download runs, and the bounds used to size the picture once loaded.
struct ImageSlot {
    pic: Picture,
    spinner: Spinner,
    max_w: i32,
    min_h: i32,
    max_h: i32,
}

fn on_ready(me: &Rc<RefCell<AppState>>, client: Client, uid: String) {
    {
        let mut s = me.borrow_mut();
        if let Some(l) = s.login.take() {
            l.window.destroy();
        }
        s.client = Some(client);
        s.own_uid = uid;
        let app = s.app.clone();
        s.main = Some(MainUi::new(&app));
    }
    wire_main_actions(me);

    // Cached conversations show up without waiting for the network.
    if let Some(db) = me.borrow().db.clone() {
        let tx = me.borrow().tx.clone();
        me.borrow().rt.spawn(async move {
            match db.load_conversations().await {
                Ok(convs) => {
                    let _ = tx.unbounded_send(UiEvent::CacheConversations { convs });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Cache read failed: {e}"),
                    });
                }
            }
        });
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
    entry.connect_activate(move |_| AppState::send_current(&me_entry));

    let me_send = me.clone();
    send.connect_clicked(move |_| AppState::send_current(&me_send));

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

    // Ctrl+V in the composer: attach a clipboard image when the clipboard has
    // one; otherwise the event propagates and normal text paste happens.
    clipboard::install_paste_shortcut(&me, window.upcast_ref::<Widget>(), &entry);
}

/// Decoration for one row: delivery receipt and reactions.
struct RowDeco {
    receipt: Receipt,
    reactions: Vec<ReactionEntry>,
}

/// What a row needs to build its action popovers (right-click reactions).
struct RowCtx<'a> {
    thread_id: &'a str,
    thread_type: ThreadType,
    client: Option<Client>,
    image_client: reqwest::Client,
    rt: tokio::runtime::Handle,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
}

/// A downloadable attachment button waiting to be wired to the save task.
struct SaveTarget {
    msg_id: String,
    url: String,
    filename: String,
    button: Button,
}

/// Build one message row; returns image targets to download: (slot, url),
/// and attachment cards to wire: (msg id, url, filename, button).
fn message_row(
    m: &ZaloMessage,
    deco: RowDeco,
    ctx: &RowCtx,
) -> (Widget, Vec<(ImageSlot, String)>, Vec<SaveTarget>) {
    let mut images: Vec<(ImageSlot, String)> = Vec::new();
    let mut saves: Vec<SaveTarget> = Vec::new();

    let content = gtk4::Box::new(Orientation::Vertical, 4);
    match &m.content {
        zca_rust::Content::Text(text) => content.append(&message_label(text)),
        zca_rust::Content::Sticker(s) => {
            if let Some(url) = s.url.clone() {
                let slot = add_image_slot(&content, &m.msg_id, &url, ctx, 128, 0, 128);
                images.push((slot, url));
            } else {
                content.append(&message_label("[Sticker]"));
            }
        }
        zca_rust::Content::Gif(g) => {
            if let Some(url) = g.thumb.clone().or(g.url.clone()) {
                let slot = add_image_slot(&content, &m.msg_id, &url, ctx, 240, 0, 240);
                images.push((slot, url));
            } else {
                content.append(&message_label("[GIF]"));
            }
        }
        zca_rust::Content::Attachment(a) => match a.kind {
            zca_rust::AttachmentKind::Image => {
                let url = a.card.url().map(String::from);
                if let Some(url) = url {
                    let slot = add_image_slot(
                        &content,
                        &m.msg_id,
                        &url,
                        ctx,
                        MAX_IMAGE_W,
                        MIN_IMAGE_H,
                        MAX_IMAGE_H,
                    );
                    images.push((slot, url));
                } else {
                    content.append(&message_label("[Photo]"));
                }
            }
            zca_rust::AttachmentKind::Video => {
                let name = a.card.title.clone().unwrap_or_else(|| "video".into());
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "video-x-generic-symbolic",
                    "Video",
                    &name,
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label("[Video]"));
                }
            }
            zca_rust::AttachmentKind::Audio => {
                let name = a.card.title.clone().unwrap_or_else(|| "voice".into());
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "audio-x-generic-symbolic",
                    "Voice message",
                    &name,
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label("[Voice message]"));
                }
            }
            zca_rust::AttachmentKind::File => {
                let name = a.card.title.clone().unwrap_or_else(|| "file".into());
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "text-x-generic-symbolic",
                    "File",
                    &name,
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label(&format!("[File] {name}")));
                }
            }
            _ => {
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "text-x-generic-symbolic",
                    "Attachment",
                    "attachment",
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label("[Attachment]"));
                }
            }
        },
        zca_rust::Content::Link(card) => {
            let title = card.title.as_deref().unwrap_or("Link");
            content.append(&message_label(&format!("[Link] {title}")));
            if let Some(desc) = card.description.as_deref().filter(|d| !d.is_empty()) {
                content.append(&message_label(desc));
            }
        }
        zca_rust::Content::Call { duration_secs } => {
            let text = match duration_secs {
                Some(s) => format!("[Call] {}:{:02}", s / 60, s % 60),
                None => "[Call]".to_string(),
            };
            content.append(&message_label(&text));
        }
        zca_rust::Content::Notice { title } => {
            content.append(&message_label(&format!("[{title}]")))
        }
        // `Content` is non-exhaustive upstream.
        _ => content.append(&message_label("[Unsupported message]")),
    }

    let bubble = gtk4::Box::new(Orientation::Vertical, 4);
    bubble.add_css_class("bubble");
    if m.is_self {
        bubble.add_css_class("own");
    }
    bubble.append(&content);

    let sender = if m.is_self {
        "You".to_string()
    } else {
        m.d_name.clone()
    };
    // Receipt ticks go on own messages: "You · 12:30 ✓✓".
    let meta_text = if m.is_self {
        format!("{sender} · {} {}", time_str(m.ts), deco.receipt.marks())
    } else {
        format!("{sender} · {}", time_str(m.ts))
    };
    let meta = Label::new(Some(&meta_text));
    meta.set_halign(if m.is_self { Align::End } else { Align::Start });
    meta.add_css_class("caption");

    // The row is a vertical box: the sender/timestamp header is always the
    // first child, so it sits above the bubble/photo and can never overlap
    // them. halign END for own messages, START for incoming.
    let root = gtk4::Box::new(Orientation::Vertical, 4);
    root.set_halign(if m.is_self { Align::End } else { Align::Start });
    root.set_margin_top(6);
    root.set_margin_bottom(6);
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.append(&meta);
    root.append(&bubble);

    // Reaction summary: one pill per icon with the number of people.
    if !deco.reactions.is_empty() {
        let mut icons: Vec<(String, String, usize)> = Vec::new(); // (icon code, emoji, count)
        let emoji = |code: &str| {
            REACTION_PANEL
                .iter()
                .find(|(c, _)| *c == code)
                .map(|(_, e)| e.to_string())
                .unwrap_or_else(|| code.to_string())
        };
        for re in &deco.reactions {
            match icons.iter_mut().find(|(c, _, _)| *c == re.icon) {
                Some((_, _, n)) => *n += 1,
                None => icons.push((re.icon.clone(), emoji(&re.icon), 1)),
            }
        }
        let pills = gtk4::Box::new(Orientation::Horizontal, 4);
        pills.set_halign(if m.is_self { Align::End } else { Align::Start });
        pills.set_margin_start(10);
        pills.set_margin_end(10);
        for (_, emoji, count) in icons {
            let text = if count > 1 {
                format!("{emoji} {count}")
            } else {
                emoji
            };
            let pill = Label::new(Some(&text));
            pill.add_css_class("reaction-pill");
            pills.append(&pill);
        }
        root.append(&pills);
    }

    // Right-click opens the message menu (reactions, reply, recall).
    if let Some(client) = ctx.client.clone() {
        let picker = reaction_picker(ctx, m, client);
        picker.set_parent(&root);
        let gesture = gtk4::GestureClick::new();
        gesture.set_button(3);
        let p = picker.clone();
        gesture.connect_released(move |_, _, _, _| {
            p.popup();
        });
        root.add_controller(gesture);
    }

    (root.upcast(), images, saves)
}

/// The right-click reaction and action picker (reactions, reply, copy, recall).
fn reaction_picker(ctx: &RowCtx, m: &ZaloMessage, client: Client) -> gtk4::Popover {
    let pop = gtk4::Popover::new();
    pop.set_autohide(true);

    let container = gtk4::Box::new(Orientation::Vertical, 6);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    container.set_margin_start(6);
    container.set_margin_end(6);

    let reaction_row = gtk4::Box::new(Orientation::Horizontal, 2);
    let client_panel = client.clone();
    let msg_id = &m.msg_id;
    let cli_msg_id = &m.cli_msg_id;
    for (code, emoji) in REACTION_PANEL {
        let label = Button::new();
        label.set_label(emoji);
        label.add_css_class("flat");
        label.add_css_class("reaction-btn");
        let tid = ctx.thread_id.to_string();
        let ttype = ctx.thread_type;
        let msg = msg_id.to_string();
        let cli = cli_msg_id.to_string();
        let tx = ctx.tx.clone();
        let rt = ctx.rt.clone();
        let client = client_panel.clone();
        let pop_close = pop.clone();
        label.connect_clicked(move |_| {
            let (client, tid, msg, cli, tx) = (
                client.clone(),
                tid.clone(),
                msg.clone(),
                cli.clone(),
                tx.clone(),
            );
            let icon = ReactionIcon::from_code(code);
            rt.spawn(async move {
                send_reaction(&client, &tid, ttype, &msg, &cli, &icon, tx).await;
            });
            pop_close.popdown();
        });
        reaction_row.append(&label);
    }
    let remove = Button::new();
    remove.set_label("✕");
    remove.add_css_class("flat");
    remove.set_tooltip_text(Some("Remove reaction"));
    let tid = ctx.thread_id.to_string();
    let ttype = ctx.thread_type;
    let msg = msg_id.to_string();
    let cli = cli_msg_id.to_string();
    let tx = ctx.tx.clone();
    let rt = ctx.rt.clone();
    let pop_close = pop.clone();
    let client_remove = client.clone();
    remove.connect_clicked(move |_| {
        let (client, tid, msg, cli, tx) = (
            client_remove.clone(),
            tid.clone(),
            msg.clone(),
            cli.clone(),
            tx.clone(),
        );
        rt.spawn(async move {
            send_reaction(&client, &tid, ttype, &msg, &cli, &ReactionIcon::None, tx).await;
        });
        pop_close.popdown();
    });
    reaction_row.append(&remove);
    container.append(&reaction_row);

    // Separator
    let sep = gtk4::Separator::new(Orientation::Horizontal);
    container.append(&sep);

    // Action buttons list
    let actions = gtk4::Box::new(Orientation::Vertical, 2);

    // Reply action
    let reply_btn = Button::with_label("Reply (Trả lời)");
    reply_btn.add_css_class("flat");
    reply_btn.set_halign(Align::Fill);
    let tx_reply = ctx.tx.clone();
    let m_reply = m.clone();
    let pop_reply = pop.clone();
    reply_btn.connect_clicked(move |_| {
        let _ = tx_reply.unbounded_send(UiEvent::SetReplyingTo(std::boxed::Box::new(
            m_reply.clone(),
        )));
        pop_reply.popdown();
    });
    actions.append(&reply_btn);

    // Copy text action
    if let zca_rust::Content::Text(text) = &m.content {
        let copy_btn = Button::with_label("Copy text");
        copy_btn.add_css_class("flat");
        copy_btn.set_halign(Align::Fill);
        let t = text.clone();
        let pop_copy = pop.clone();
        copy_btn.connect_clicked(move |_| {
            if let Some(display) = gtk4::gdk::Display::default() {
                display.clipboard().set_text(&t);
            }
            pop_copy.popdown();
        });
        actions.append(&copy_btn);
    }

    // Recall action (only for our own messages)
    if m.is_self {
        let recall_btn = Button::with_label("Recall (Thu hồi)");
        recall_btn.add_css_class("flat");
        recall_btn.add_css_class("destructive-action");
        recall_btn.set_halign(Align::Fill);
        let client_undo = client.clone();
        let tid_undo = ctx.thread_id.to_string();
        let ttype_undo = ctx.thread_type;
        let msg_undo = msg_id.to_string();
        let cli_undo = cli_msg_id.to_string();
        let tx_undo = ctx.tx.clone();
        let rt_undo = ctx.rt.clone();
        let pop_undo = pop.clone();
        recall_btn.connect_clicked(move |_| {
            let (client, tid, msg, cli, tx) = (
                client_undo.clone(),
                tid_undo.clone(),
                msg_undo.clone(),
                cli_undo.clone(),
                tx_undo.clone(),
            );
            rt_undo.spawn(async move {
                match client.undo(&tid, ttype_undo, &msg, &cli).await {
                    Ok(()) => {
                        let _ = tx.unbounded_send(UiEvent::Undo {
                            thread_id: tid,
                            msg_id: Some(msg),
                        });
                    }
                    Err(e) => {
                        let _ = tx.unbounded_send(UiEvent::Notice {
                            text: format!("Recall failed: {e}"),
                        });
                    }
                }
            });
            pop_undo.popdown();
        });
        actions.append(&recall_btn);
    }

    container.append(&actions);
    pop.set_child(Some(&container));
    pop
}

/// Send one reaction over zca-rs and report failures back to the UI. The
/// server confirmation arrives as an event and applies the change locally.
async fn send_reaction(
    client: &Client,
    tid: &str,
    ttype: ThreadType,
    msg_id: &str,
    cli_msg_id: &str,
    icon: &ReactionIcon,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
    if let Err(e) = client
        .add_reaction(tid, ttype, msg_id, cli_msg_id, icon)
        .await
    {
        let _ = tx.unbounded_send(UiEvent::Notice {
            text: format!("Reaction failed: {e}"),
        });
    }
}

/// An attachment card for a non-image attachment with a download URL:
/// kind icon, title and filename, plus a save button. Returns the card and
/// the save target to wire, or None when there is no download URL.
fn attachment_card(
    msg_id: String,
    icon_name: &str,
    kind_label: &str,
    filename: &str,
    href: Option<String>,
) -> Option<(gtk4::Box, SaveTarget)> {
    let url = href?;
    let card = gtk4::Box::new(Orientation::Horizontal, 10);
    card.add_css_class("attachment-card");

    let icon = gtk4::Image::from_icon_name(icon_name);
    icon.set_pixel_size(24);
    icon.set_valign(Align::Center);
    card.append(&icon);

    let texts = gtk4::Box::new(Orientation::Vertical, 2);
    texts.set_hexpand(true);
    texts.set_valign(Align::Center);
    let title = Label::new(Some(&format!("{kind_label}: {filename}")));
    title.set_halign(Align::Start);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.add_css_class("heading");
    texts.append(&title);
    let sub = Label::new(Some("Tap save to download"));
    sub.set_halign(Align::Start);
    sub.add_css_class("dim-label");
    sub.add_css_class("caption");
    texts.append(&sub);
    card.append(&texts);

    let button = Button::from_icon_name("document-save-symbolic");
    button.add_css_class("flat");
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some("Save"));
    card.append(&button);

    Some((
        card,
        SaveTarget {
            msg_id,
            url,
            filename: filename.to_string(),
            button,
        },
    ))
}

fn message_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_wrap(true);
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    label.set_xalign(0.0);
    label.set_selectable(true);
    label.set_max_width_chars(60);
    label
}

fn open_lightbox(texture: &gtk4::gdk::Texture) {
    let win = gtk4::Window::builder()
        .title("Photo")
        .default_width(700)
        .default_height(500)
        .build();
    let pic = Picture::for_paintable(texture);
    pic.set_can_shrink(true);
    let scroll = ScrolledWindow::builder().child(&pic).build();
    win.set_child(Some(&scroll));
    win.present();
}

/// Add an image slot to a message row: a rounded picture with a spinner
/// overlay while the download runs. Clicking a loaded image opens the
/// lightbox; clicking a failed one retries the download.
fn add_image_slot(
    container: &gtk4::Box,
    msg_id: &str,
    url: &str,
    ctx: &RowCtx,
    max_w: i32,
    min_h: i32,
    max_h: i32,
) -> ImageSlot {
    let pic = Picture::new();
    pic.set_content_fit(gtk4::ContentFit::Contain);
    pic.set_can_shrink(true);
    // Placeholder box while the download runs: full max width, minimum
    // height, so the row has a stable height before the texture arrives.
    pic.set_size_request(max_w, min_h.max(96));
    pic.add_css_class("image-frame");
    pic.set_overflow(Overflow::Hidden);

    let spinner = Spinner::new();
    spinner.set_halign(Align::Center);
    spinner.set_valign(Align::Center);
    spinner.start();

    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&spinner));
    overlay.add_overlay(&pic);

    // Clamp the photo container to the max width; the row's own halign
    // (END for own, START for incoming) positions the whole bubble.
    let clamp = adw::Clamp::builder()
        .maximum_size(max_w)
        .tightening_threshold(max_w)
        .child(&overlay)
        .build();
    clamp.set_halign(Align::Start);
    container.append(&clamp);

    let click = gtk4::GestureClick::new();
    let pic_click = pic.clone();
    let msg_id = msg_id.to_string();
    let url = url.to_string();
    let tx = ctx.tx.clone();
    click.connect_released(move |_, _, _, _| {
        if let Some(paintable) = pic_click.paintable() {
            if let Some(texture) = paintable.downcast_ref::<gtk4::gdk::Texture>() {
                open_lightbox(texture);
                return;
            }
        }
        // No image yet (still loading or failed): retry the download.
        let _ = tx.unbounded_send(UiEvent::RetryImage {
            msg_id: msg_id.clone(),
            url: url.clone(),
        });
    });
    pic.add_controller(click);

    ImageSlot {
        pic,
        spinner,
        max_w,
        min_h,
        max_h,
    }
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

    /// The application stylesheet must parse without a single GTK CSS parser
    /// warning. Skipped when no display is available (CI without X/Wayland).
    #[test]
    fn stylesheet_parses_without_errors() {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            eprintln!("skipping CSS parse test: no display");
            return;
        }
        let errors = gtk4::test_synced(|| {
            let _ = libadwaita::init();
            let provider = gtk4::CssProvider::new();
            let count = Rc::new(Cell::new(0u32));
            let count_cb = count.clone();
            provider.connect_parsing_error(move |_, _, _| {
                count_cb.set(count_cb.get() + 1);
            });
            provider.load_from_string(include_str!("../../data/ui.css"));
            count.get()
        });
        assert_eq!(errors, 0, "ui.css produced GTK CSS parser warnings");
    }
}
