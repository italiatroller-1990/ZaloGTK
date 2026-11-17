//! The GTK side: the application state, event handling and message rendering.

pub mod login;
pub mod mainwin;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{glib, Align, Adjustment, Label, ListBoxRow, Orientation, Picture, Stack, Widget};
use zca_rust::{Client, ThreadType, ZaloMessage};

use crate::db::{self, Db, StoredMessage};
use crate::event::UiEvent;
use crate::history::HistoryStore;
use crate::model::Thread;
use crate::tasks;
use login::LoginUi;
use mainwin::{Conversation, DisplayNames, MainUi};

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
    /// Cached conversation metadata (last activity) for threads whose messages
    /// are still on disk only.
    cached_meta: HashMap<String, (ThreadType, i64)>,
    /// Threads whose disk restore is running.
    cache_loading: HashSet<String>,
    selected: Option<String>,
    image_client: reqwest::Client,
    image_requests: HashSet<String>,
    /// Picture widgets of the currently displayed chat, by msg id.
    image_rows: HashMap<String, Vec<Picture>>,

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
    /// True while the sidebar is being rebuilt (programmatic selection changes).
    suppress_selection: bool,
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
            image_client: reqwest::Client::new(),
            image_requests: HashSet::new(),
            image_rows: HashMap::new(),
            history: HistoryStore::default(),
            history_cursor: HashMap::new(),
            db: db.map(Arc::new),
            shutdown_tx: shutdown,
            chat_selected: None,
            chat_rendered: Vec::new(),
            suppress_selection: false,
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
            | UiEvent::SessionFailed { .. } => {
                let needs_login = me.borrow().login.is_none();
                if needs_login {
                    let app = me.borrow().app.clone();
                    me.borrow_mut().login = Some(LoginUi::new(&app));
                }
            }
            _ => {}
        }

        let mut st = me.borrow_mut();
        match ev {
            UiEvent::Ready { .. } => unreachable!(),
            UiEvent::QrGenerated { png, .. } => {
                let l = st.login.as_ref().unwrap();
                l.set_qr_png(&png);
                l.set_status("Scan with the Zalo app on your phone");
            }
            UiEvent::QrExpired => {
                st.login.as_ref().unwrap().set_status("Code expired, generating a new one…");
            }
            UiEvent::QrScanned { display_name } => {
                st.login
                    .as_ref()
                    .unwrap()
                    .set_status(&format!("{display_name} scanned the code — confirm on your phone"));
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
                st.login.as_ref().unwrap().set_error(format!("Login failed: {reason}"));
            }
            UiEvent::Contacts { friends, groups } => {
                st.friends.extend(friends);
                st.groups.extend(groups);
                st.rebuild_sidebar();
            }
            UiEvent::CacheConversations { convs } => st.apply_cached_conversations(convs),
            UiEvent::ThreadCacheLoaded { thread_id, messages } => st.apply_cached_messages(&thread_id, messages),
            UiEvent::History { thread_type, messages } => st.apply_history(thread_type, messages),
            UiEvent::HistoryFailed { thread_type } => st.apply_history_failed(thread_type),
            UiEvent::Message(m) => st.ingest(*m, true),
            UiEvent::Undo { thread_id, msg_id } => st.apply_undo(&thread_id, msg_id),
            UiEvent::Connected => st.set_status("Connected"),
            UiEvent::Reconnecting { attempt } => st.set_status(&format!("Reconnecting… (attempt {attempt})")),
            UiEvent::ListenerStopped { reason } => {
                // Nothing more will arrive until the supervisor retries.
                st.history.reset_inflight();
                st.set_status(&format!("Connection closed: {reason} — retrying soon"));
                st.refresh_chat();
            }
            UiEvent::Notice { text } => st.set_status(&text),
            UiEvent::ImageLoaded { msg_id, bytes } => {
                if let Ok(texture) = gtk4::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)) {
                    if let Some(rows) = st.image_rows.get(&msg_id) {
                        for pic in rows {
                            pic.set_paintable(Some(&texture));
                        }
                    }
                }
            }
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
        let for_db = if persist { Some(StoredMessage::from_message(&m)) } else { None };

        let is_new = {
            let t = self.threads.entry(tid.clone()).or_insert_with(|| Thread::new(m.thread_type));
            t.insert(m)
        };
        if !is_new {
            return;
        }
        if let Some(row) = for_db {
            if let Some(db) = self.db.clone() {
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    // Write failures degrade to "cache off"; the app keeps
                    // working from memory, so only tell the user once.
                    if let Err(e) = db.put_message(&row).await {
                        let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Cache write failed: {e}") });
                    }
                });
            }
        }
        self.update_conv_row(&tid);
        if self.selected.as_deref() == Some(tid.as_str()) {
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
        if let Some(oldest) = messages.iter().min_by_key(|m| m.ts).filter(|m| !m.msg_id.is_empty()) {
            self.history_cursor.insert(tt, oldest.msg_id.clone());
        }

        // Ingest every message (dedup happens per thread); track which
        // conversations received something.
        let mut touched: HashSet<String> = HashSet::new();
        let mut page_by_thread: HashMap<String, Vec<StoredMessage>> = HashMap::new();
        for m in messages {
            touched.insert(m.thread_id.clone());
            if self.db.is_some() {
                page_by_thread.entry(m.thread_id.clone()).or_default().push(StoredMessage::from_message(&m));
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
                        let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Cache write failed: {e}") });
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
                self.request_history(&sel, true);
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
    fn request_history(&mut self, tid: &str, as_request: bool) {
        if self.client.is_none() {
            return;
        }
        let Some(t) = self.threads.get(tid) else { return };
        let tt = t.thread_type;
        if self.history.decide(tid, tt, &t.history) == crate::history::Decision::Wait {
            return;
        }
        if !as_request && t.history.pages >= AUTO_OPEN_PAGES && t.history.quiet_pages == 0 {
            return; // deeper history loads on scroll-up
        }
        self.history.begin(tt, tid);
        let last_id = self.history_cursor.get(&tt).cloned();
        let client = self.client.clone().expect("checked above");
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match client.history(tt, last_id.as_deref()).await {
                Ok(()) => {}
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Could not load history: {e}") });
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
        let Some(sel) = self.selected.clone() else { return };
        // Not while the disk restore for this thread is still running.
        if self.cache_loading.contains(&sel) {
            return;
        }
        self.request_history(&sel, true);
    }

    // ================= local cache =================

    /// Cached conversations at startup: show them in the sidebar immediately.
    fn apply_cached_conversations(&mut self, convs: Vec<(String, u8, i64)>) {
        for (tid, code, last_ts) in convs {
            if last_ts <= 0 {
                continue;
            }
            let tt = db::thread_type_from_code(code);
            let entry = self.threads.entry(tid.clone()).or_insert_with(|| Thread::new(tt));
            // A thread that already has live messages keeps them; only
            // remember the cached activity time for ordering.
            self.cached_meta.insert(tid, (tt, last_ts.max(entry.messages.last().map(|m| m.ts).unwrap_or(0))));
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
            let Some(t) = self.threads.get(tid) else { return };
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
                    let _ = tx.unbounded_send(UiEvent::ThreadCacheLoaded { thread_id: tid_owned, messages });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Cache read failed: {e}") });
                }
            }
        });
    }

    /// Cached messages for one conversation arrived; merge them through the
    /// same ingest path as everything else (duplicates against history pages
    /// or live messages are dropped there).
    fn apply_cached_messages(&mut self, tid: &str, rows: Vec<StoredMessage>) {
        self.cache_loading.remove(tid);
        let own_uid = self.own_uid.clone();
        for row in rows {
            if let Some(m) = row.into_message(&own_uid) {
                self.ingest(m, false);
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
                            let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Cache delete failed: {e}") });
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

        // Conversations from threads with messages, newest first.
        let mut convs: Vec<Conversation> = self
            .threads
            .iter()
            .filter_map(|(tid, t)| {
                if let Some(last) = t.messages.last() {
                    return Some(Conversation {
                        thread_id: tid.clone(),
                        thread_type: t.thread_type,
                        name: self.name_of(tid, t.thread_type, &last.d_name),
                        last_ts: last.ts,
                        preview: preview_text(&last.content, last.is_self),
                        is_self: last.is_self,
                    });
                }
                // Cached but not yet restored conversation.
                if let Some((tt, last_ts)) = self.cached_meta.get(tid) {
                    return Some(Conversation {
                        thread_id: tid.clone(),
                        thread_type: *tt,
                        name: self.name_of(tid, *tt, ""),
                        last_ts: *last_ts,
                        preview: String::new(),
                        is_self: false,
                    });
                }
                None
            })
            .collect();
        convs.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then(a.name.cmp(&b.name)));

        // Contacts without messages follow, so new chats can be started.
        for (uid, name) in &self.friends {
            if !self.threads.contains_key(uid) && !self.cached_meta.contains_key(uid) {
                convs.push(Conversation {
                    thread_id: uid.clone(),
                    thread_type: ThreadType::User,
                    name: name.clone(),
                    last_ts: 0,
                    preview: String::new(),
                    is_self: false,
                });
            }
        }
        for (gid, name) in &self.groups {
            if !self.threads.contains_key(gid) && !self.cached_meta.contains_key(gid) {
                convs.push(Conversation {
                    thread_id: gid.clone(),
                    thread_type: ThreadType::Group,
                    name: name.clone(),
                    last_ts: 0,
                    preview: String::new(),
                    is_self: false,
                });
            }
        }

        self.convs = convs;

        self.suppress_selection = true;
        MainUi::clear_rows(&main.conversations);
        let selected = self.selected.clone();
        let list = main.conversations.clone();
        for conv in &self.convs {
            let row = conv_row(conv);
            row.set_widget_name(&conv.thread_id);
            list.append(&row);
            if selected.as_deref() == Some(conv.thread_id.as_str()) {
                list.select_row(Some(&row));
            }
        }
        self.suppress_selection = false;
    }

    /// Single-click / activate on a sidebar row.
    pub fn select_thread(&mut self, tid: &str) {
        if self.selected.as_deref() == Some(tid) && self.chat_selected.as_deref() == Some(tid) {
            return; // already open
        }
        // Ensure the thread exists even if no message arrived for it yet.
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

        self.selected = Some(tid.to_string());
        self.chat_selected = None; // force a full render for the new conversation
        self.load_cached_thread(tid);
        self.request_history(tid, false);
        self.rebuild_sidebar(); // moves the selection styling
        self.refresh_chat();
    }

    /// Bring the chat view in line with the selected thread's messages,
    /// reusing already-rendered rows: everything outside a selection change is
    /// an append at the bottom (new messages) or a rebuild (older history /
    /// recalls) with the scroll position preserved.
    fn refresh_chat(&mut self) {
        // Snapshot the widgets so our &mut self is free while rendering.
        let (stack, spinner, list, title, scroll) = {
            let m = match self.main.as_ref() {
                Some(m) => m,
                None => return,
            };
            (m.stack.clone(), m.spinner.clone(), m.messages.clone(), m.chat_title.clone(), m.message_scroll.clone())
        };
        // Page switch with spinner handling (same as MainUi::show_page).
        let show_page = |stack: &Stack, name: &str| {
            if name == "loading" {
                spinner.start();
            } else {
                spinner.stop();
            }
            stack.set_visible_child_name(name);
        };

        let Some(selected) = self.selected.clone() else {
            self.chat_selected = None;
            self.chat_rendered.clear();
            show_page(&stack, "empty");
            return;
        };
        let Some(t) = self.threads.get(&selected) else {
            self.chat_selected = None;
            self.chat_rendered.clear();
            show_page(&stack, "empty");
            return;
        };
        let ttype = t.thread_type;
        let own_uid = self.own_uid.clone();
        title.set_text(&self.name_of(&selected, ttype, ""));

        if t.messages.is_empty() {
            // A spinner is only honest while something may still arrive: a
            // disk restore running, a page in flight, or an initial page that
            // has not been fetched yet. Once paging is done (exhausted, out
            // of budget or stopped after failures) the thread really is empty.
            let type_state = self.history.type_state(ttype);
            let initial_page_pending =
                self.history.decide(&selected, ttype, &t.history) == crate::history::Decision::Request
                    && t.history.pages == 0;
            self.chat_selected = None;
            self.chat_rendered.clear();
            if self.cache_loading.contains(&selected) || type_state.inflight_for.is_some() || initial_page_pending {
                show_page(&stack, "loading");
            } else {
                show_page(&stack, "no_messages");
            }
            return;
        }
        show_page(&stack, "chat");

        let rendered: HashSet<&str> = self.chat_rendered.iter().map(String::as_str).collect();
        let same_chat = self.chat_selected.as_deref() == Some(selected.as_str());

        // Only scroll down when the view already is at the bottom; a
        // freshly selected conversation always opens at the newest message.
        let vadj = scroll.vadjustment();
        let at_bottom = !same_chat
            || self.chat_rendered.is_empty()
            || vadj.value() + (vadj.page_size() * 0.5).max(200.0) >= vadj.upper();

        // Unrendered messages must be a suffix for a pure append; otherwise
        // (history filled older messages, or Undo removed one) re-render.
        let current_ids: HashSet<&str> = t.messages.iter().map(|m| m.msg_id.as_str()).collect();
        let needs_full = !same_chat
            || self.chat_rendered.iter().any(|id| !current_ids.contains(id.as_str()))
            || match t.messages.iter().position(|msg| !rendered.contains(msg.msg_id.as_str())) {
                Some(idx) => self.chat_rendered.len() != t.messages.len() - idx,
                None => false,
            };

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
            self.chat_rendered.clear();
        }

        let mut appended = false;
        let rendered_now: HashSet<String> = self.chat_rendered.iter().cloned().collect();
        for m in t.messages.iter().filter(|m| !rendered_now.contains(m.msg_id.as_str())) {
            let (row, images) = message_row(m, &own_uid);
            list.append(&row);
            self.chat_rendered.push(m.msg_id.clone());
            for (pic, url) in images {
                if self.image_requests.insert(format!("{}:{}", m.msg_id, url)) {
                    let client = self.image_client.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(tasks::fetch_image(client, url, m.msg_id.clone(), tx));
                }
                self.image_rows.entry(m.msg_id.clone()).or_default().push(pic);
            }
            appended = true;
        }
        self.chat_selected = Some(selected);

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
        let Some(main) = self.main.as_ref() else { return };
        let Some(t) = self.threads.get(tid) else { return };
        let Some(last) = t.messages.last() else { return };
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
            let Some(row) = list.row_at_index(idx) else { break };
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

    /// Send the text in the composer to the selected conversation.
    pub fn send_current(me: &Rc<RefCell<Self>>) {
        let payload = {
            let s = me.borrow();
            let Some(main) = &s.main else { return };
            let Some(selected) = s.selected.clone() else { return };
            let Some(t) = s.threads.get(&selected) else { return };
            let text = main.entry.text().to_string();
            let client = s.client.clone();
            let own_uid = s.own_uid.clone();
            (main.entry.clone(), selected, t.thread_type, text, s.tx.clone(), s.rt.clone(), client, own_uid)
        };
        let (entry, tid, ttype, text, tx, rt, client, own_uid) = payload;
        if text.trim().is_empty() {
            return;
        }
        entry.set_text("");
        let Some(client) = client else { return };
        rt.spawn(async move {
            match client.send_text(&tid, ttype, &text).await {
                Ok(sent) => {
                    // Show our own message right away; the server echo dedupes
                    // against it in the ingest path (same msg id). Without an
                    // id we wait for the echo.
                    if let Some(msg_id) = sent.msg_id.filter(|id| !id.is_empty()) {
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
                            quote: None,
                            mentions: Vec::new(),
                            mentions_me: false,
                            ttl: 0,
                            property_ext: serde_json::Value::Null,
                            raw: sent.raw,
                        };
                        let _ = tx.unbounded_send(UiEvent::Message(Box::new(msg)));
                    }
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Send failed: {e}") });
                }
            }
        });
    }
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
                    let _ = tx.unbounded_send(UiEvent::CacheConversations {
                        convs: convs.into_iter().map(|c| (c.thread_id, c.thread_type, c.last_ts)).collect(),
                    });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Cache read failed: {e}") });
                }
            }
        });
    }
}

fn wire_main_actions(me: &Rc<RefCell<AppState>>) {
    let (conv_list, entry, send, message_scroll) = {
        let s = me.borrow();
        let m = s.main.as_ref().expect("main window ready");
        (m.conversations.clone(), m.entry.clone(), m.send.clone(), m.message_scroll.clone())
    };

    let handle_row = |me: &Rc<RefCell<AppState>>, row: &ListBoxRow| {
        let tid = row.widget_name().to_string();
        if tid.is_empty() {
            return;
        }
        me.borrow_mut().select_thread(&tid);
    };

    // Double click / Enter.
    let me_act = me.clone();
    conv_list.connect_row_activated(move |_, row| handle_row(&me_act, row));

    // Single click. Guarded: rebuilding the sidebar changes the selection
    // (and fires this signal) programmatically.
    let me_click = me.clone();
    conv_list.connect_selected_rows_changed(move |list| {
        if me_click.borrow().suppress_selection {
            return;
        }
        if let Some(row) = list.selected_row() {
            handle_row(&me_click, &row);
        }
    });

    // Reaching the top of the message list loads older history.
    let me_scroll = me.clone();
    message_scroll.vadjustment().connect_value_changed(move |adj| {
        let mut st = me_scroll.borrow_mut();
        st.on_scroll_top(adj);
    });

    let me_entry = me.clone();
    entry.connect_activate(move |_| AppState::send_current(&me_entry));

    let me_send = me.clone();
    send.connect_clicked(move |_| AppState::send_current(&me_send));
}

fn conv_row(conv: &Conversation) -> ListBoxRow {
    let root = conv_row_content(conv);
    ListBoxRow::builder().child(&root).activatable(true).build()
}

/// The content widget of a conversation row (also swapped into an existing
/// row when only the preview changes).
fn conv_row_content(conv: &Conversation) -> gtk4::Box {
    let name = Label::new(Some(&conv.name));
    name.set_halign(Align::Start);
    name.set_hexpand(true);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    name.add_css_class("heading");

    let time_text = if conv.last_ts > 0 { time_str(conv.last_ts) } else { String::new() };
    let time = Label::new(Some(&time_text));
    time.set_halign(Align::End);
    time.add_css_class("dim-label");

    let head = gtk4::Box::new(Orientation::Horizontal, 6);
    head.append(&name);
    head.append(&time);

    let root = gtk4::Box::new(Orientation::Vertical, 2);
    root.set_margin_top(6);
    root.set_margin_bottom(6);
    root.set_margin_start(8);
    root.set_margin_end(8);
    root.append(&head);
    if !conv.preview.is_empty() {
        let preview = Label::new(Some(&conv.preview));
        preview.set_halign(Align::Start);
        preview.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        preview.add_css_class("dim-label");
        root.append(&preview);
    }
    root
}

/// Build one message row; returns image targets to download: (picture, url).
fn message_row(m: &ZaloMessage, _own_uid: &str) -> (Widget, Vec<(Picture, String)>) {
    let mut images: Vec<(Picture, String)> = Vec::new();

    let content = gtk4::Box::new(Orientation::Vertical, 4);
    match &m.content {
        zca_rust::Content::Text(text) => content.append(&message_label(text)),
        zca_rust::Content::Sticker(s) => {
            if let Some(url) = s.url.clone() {
                let pic = add_picture(&content, 128);
                images.push((pic, url));
            } else {
                content.append(&message_label("[Sticker]"));
            }
        }
        zca_rust::Content::Gif(g) => {
            if let Some(url) = g.thumb.clone().or(g.url.clone()) {
                let pic = add_picture(&content, 240);
                images.push((pic, url));
            } else {
                content.append(&message_label("[GIF]"));
            }
        }
        zca_rust::Content::Attachment(a) => match a.kind {
            zca_rust::AttachmentKind::Image => {
                let url = a.card.url().map(String::from);
                if let Some(url) = url {
                    let pic = add_picture(&content, 320);
                    images.push((pic, url));
                } else {
                    content.append(&message_label("[Photo]"));
                }
            }
            zca_rust::AttachmentKind::Video => content.append(&message_label("[Video]")),
            zca_rust::AttachmentKind::Audio => content.append(&message_label("[Voice message]")),
            zca_rust::AttachmentKind::File => {
                let name = a.card.title.as_deref().unwrap_or("File");
                content.append(&message_label(&format!("[File] {name}")));
            }
            _ => content.append(&message_label("[Attachment]")),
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
        zca_rust::Content::Notice { title } => content.append(&message_label(&format!("[{title}]"))),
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
    let meta = Label::new(Some(&format!("{sender} · {}", time_str(m.ts))));
    meta.set_halign(if m.is_self { Align::End } else { Align::Start });
    meta.add_css_class("caption");

    let root = gtk4::Box::new(Orientation::Vertical, 0);
    root.set_halign(if m.is_self { Align::End } else { Align::Start });
    root.set_margin_top(3);
    root.set_margin_bottom(3);
    root.set_margin_start(10);
    root.set_margin_end(10);
    root.append(&meta);
    root.append(&bubble);

    (root.upcast(), images)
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

fn add_picture(container: &gtk4::Box, size: i32) -> Picture {
    let pic = Picture::new();
    pic.set_size_request(size, size);
    container.append(&pic);
    pic
}

fn preview_text(content: &zca_rust::Content, is_self: bool) -> String {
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
        zca_rust::Content::Call { duration_secs: Some(s) } => format!("[Call] {}:{:02}", s / 60, s % 60),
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

fn time_str(ts_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%H:%M").to_string(),
        None => String::new(),
    }
}

/// Bubble styling for chat rows.
pub fn load_css() {
    let css = gtk4::CssProvider::new();
    css.load_from_string(
        "
        .bubble {
            padding: 6px 10px;
            border-radius: 12px;
            background-color: mix(@window_bg_color, @theme_fg_color, 0.09);
        }
        .bubble.own {
            background-color: mix(@accent_bg_color, @window_bg_color, 0.55);
        }
        .caption {
            font-size: smaller;
        }
        ",
    );
    gtk4::style_context_add_provider_for_display(
        &gtk4::gdk::Display::default().expect("no default display (run in a desktop session)"),
        &css,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}
