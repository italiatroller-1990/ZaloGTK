//! Bounded message windows and asynchronous search of the account's saved history.
use gtk4::{prelude::*, Label, ListBoxRow};

use super::{AppState, MainUi};
use crate::{
    db::{StoredConversation, StoredMessage, WindowRequest},
    event::UiEvent,
    model::MessageSummary,
};

pub(super) const RENDER_LIMIT: usize = 200;
const ACTIVE_LIMIT: usize = 600;
const INACTIVE_LIMIT: usize = 20;
const TOTAL_LIMIT: usize = 2000;

impl AppState {
    pub(super) fn prune_memory(&mut self) {
        let selected = self.selected.as_deref();
        for (tid, thread) in &mut self.threads {
            if thread.trim_saved(
                if selected == Some(tid) {
                    ACTIVE_LIMIT
                } else {
                    INACTIVE_LIMIT
                },
                selected == Some(tid) && !self.view_latest,
            ) {
                self.cache_exhausted.remove(tid);
            }
        }
        let mut total: usize = self.threads.values().map(|t| t.messages.len()).sum();
        if total > TOTAL_LIMIT {
            let mut inactive: Vec<_> = self
                .threads
                .iter()
                .filter(|(tid, _)| Some(tid.as_str()) != selected)
                .map(|(tid, t)| (tid.clone(), t.summary.as_ref().map(|s| s.ts).unwrap_or(0)))
                .collect();
            inactive.sort_by_key(|(_, ts)| *ts);
            for (tid, _) in inactive {
                if total <= TOTAL_LIMIT {
                    break;
                }
                let thread = self.threads.get_mut(&tid).unwrap();
                let before = thread.messages.len();
                thread.trim_saved(0, false);
                total -= before - thread.messages.len();
                self.cache_exhausted.remove(&tid);
            }
        }
    }

    pub(super) fn apply_metadata(&mut self, metadata: Vec<StoredConversation>) {
        for c in metadata {
            let Some(thread) = self.threads.get_mut(&c.thread_id) else {
                continue;
            };
            // A delayed disk snapshot must not overwrite a newer live preview or read cursor.
            if c.last_ts >= thread.summary.as_ref().map(|s| s.ts).unwrap_or(0)
                && c.last_read_ts >= thread.last_read_ts
            {
                thread.unread_total = Some(c.unread);
                let name = thread
                    .summary
                    .as_ref()
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                thread.summary = Some(MessageSummary {
                    ts: c.last_ts,
                    name,
                    preview: if c.is_self {
                        format!("You: {}", c.preview)
                    } else {
                        c.preview
                    },
                    is_self: c.is_self,
                });
            }
            self.cached_meta.insert(
                c.thread_id,
                (thread.thread_type, c.last_ts, thread.last_read_ts),
            );
        }
        self.rebuild_sidebar();
    }

    pub(super) fn reload_metadata(&self) {
        let Some(db) = self.db.clone() else { return };
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Ok(metadata) = db.load_conversations().await {
                let _ = tx.unbounded_send(UiEvent::CacheMetadata(metadata));
            }
        });
    }

    pub(super) fn search_saved(&mut self, input: &str) {
        self.search_request += 1;
        self.search_scope.cancel();
        self.search_scope = crate::session_scope::Scope::new();
        let query = input.trim().to_string();
        self.chat_search = (!query.is_empty()).then_some(query.clone());
        let Some(main) = &self.main else { return };
        MainUi::clear_rows(&main.search_results);
        main.search_scroll.set_visible(false);
        if query.is_empty() {
            main.search_status.set_text("");
            return;
        }
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let Some(db) = self.db.clone() else {
            main.search_status.set_text("Saved history is unavailable");
            return;
        };
        main.search_status.set_text("Searching saved messages…");
        let request_id = self.search_request;
        let tx = self.tx.clone();
        self.rt.spawn_in(self.search_scope.clone(), async move {
            let result = db.search_thread(&thread_id, &query, 100).await;
            let _ = tx.unbounded_send(UiEvent::SearchResults {
                request_id,
                thread_id,
                result,
            });
        });
    }

    pub(super) fn search_results(
        &mut self,
        request_id: u64,
        thread_id: &str,
        result: Result<Vec<StoredMessage>, String>,
    ) {
        if request_id != self.search_request || self.selected.as_deref() != Some(thread_id) {
            return;
        }
        let Some(main) = &self.main else { return };
        MainUi::clear_rows(&main.search_results);
        match result {
            Err(reason) => main
                .search_status
                .set_text(&format!("Search failed: {reason}")),
            Ok(rows) => {
                main.search_status.set_text(&match rows.len() {
                    0 => "No saved messages found".into(),
                    100 => "Showing the newest 100 matches — refine your search".into(),
                    count => format!("{count} saved messages found"),
                });
                main.search_scroll.set_visible(!rows.is_empty());
                for row in rows {
                    let Some(message) = row.into_message(&self.own_uid) else {
                        continue;
                    };
                    let sender = if message.is_self {
                        "You".into()
                    } else {
                        self.name_of(
                            &message.uid_from,
                            zca_rust::ThreadType::User,
                            &message.d_name,
                        )
                    };
                    let preview: String = super::preview_text(&message.content, false)
                        .chars()
                        .take(160)
                        .collect();
                    // Two fixed-height lines (who/when + preview) so result
                    // rows stay uniform instead of wrapping raggedly.
                    let meta = Label::new(Some(&format!(
                        "{sender} · {}",
                        super::time_str(message.ts)
                    )));
                    meta.set_xalign(0.0);
                    meta.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                    meta.add_css_class("caption");
                    meta.add_css_class("dim-label");
                    let preview_label = Label::new(Some(&preview));
                    preview_label.set_xalign(0.0);
                    preview_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
                    content.set_margin_top(6);
                    content.set_margin_bottom(6);
                    content.append(&meta);
                    content.append(&preview_label);
                    let row = ListBoxRow::builder()
                        .child(&content)
                        .activatable(true)
                        .build();
                    row.set_widget_name(&message.msg_id);
                    main.search_results.append(&row);
                }
            }
        }
    }

    pub(super) fn jump_to_message(&mut self, thread_id: &str, msg_id: &str) {
        if self.selected.as_deref() != Some(thread_id) {
            self.select_thread(thread_id);
        }
        self.search_saved("");
        if let Some(main) = &self.main {
            main.chat_search.set_text("");
            main.chat_search_revealer.set_reveal_child(false);
        }
        self.load_message_window(WindowRequest::Around(msg_id.to_string()));
    }

    pub(super) fn older_messages(&mut self) {
        if self.window_loading {
            return;
        }
        self.view_latest = false;
        if self.view_start > 0 {
            self.view_start = self.view_start.saturating_sub(RENDER_LIMIT / 2);
            self.refresh_chat();
            return;
        }
        let Some(tid) = self.selected.clone() else {
            return;
        };
        if !self.load_older_cache(&tid) {
            self.request_history(&tid, true, crate::history::ReqKind::Older);
        }
        self.refresh_chat();
    }

    pub(super) fn newer_messages(&mut self) {
        if self.window_loading {
            return;
        }
        let Some(tid) = self.selected.clone() else {
            return;
        };
        let Some(thread) = self.threads.get(&tid) else {
            return;
        };
        if self.view_start + RENDER_LIMIT < thread.messages.len() {
            self.view_start = (self.view_start + RENDER_LIMIT / 2)
                .min(thread.messages.len().saturating_sub(RENDER_LIMIT));
            self.refresh_chat();
        } else if let Some(last) = thread.messages.last() {
            self.load_message_window(WindowRequest::Newer(last.msg_id.clone()));
        }
    }

    pub(super) fn latest_messages(&mut self) {
        if self.db.is_none() {
            self.view_latest = true;
        }
        self.jump_anchor = None;
        self.load_message_window(WindowRequest::Latest);
    }

    fn load_message_window(&mut self, request: WindowRequest) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let Some(db) = self.db.clone() else {
            self.refresh_chat();
            return;
        };
        self.window_request += 1;
        self.window_loading = true;
        let request_id = self.window_request;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let result = db
                .load_window(&thread_id, request.clone(), ACTIVE_LIMIT as u32)
                .await;
            let _ = tx.unbounded_send(UiEvent::WindowLoaded {
                request_id,
                thread_id,
                request,
                result,
            });
        });
        self.refresh_chat();
    }

    pub(super) fn window_loaded(
        &mut self,
        request_id: u64,
        thread_id: &str,
        request: WindowRequest,
        result: Result<Vec<StoredMessage>, String>,
    ) {
        if request_id != self.window_request || self.selected.as_deref() != Some(thread_id) {
            return;
        }
        self.window_loading = false;
        let rows = match result {
            Ok(rows) => rows,
            Err(reason) => {
                self.set_status(&format!("Could not load saved messages: {reason}"));
                self.refresh_chat();
                return;
            }
        };
        if rows.is_empty() {
            if matches!(request, WindowRequest::Around(_)) {
                self.set_status("This message is no longer in saved history");
            }
            if matches!(request, WindowRequest::Newer(_)) {
                self.view_latest = true;
            }
            self.refresh_chat();
            return;
        }
        // Retain pending writes, but replace the saved part with a bounded window.
        if let Some(thread) = self.threads.get_mut(thread_id) {
            thread.trim_saved(0, false);
        }
        self.view_latest = matches!(request, WindowRequest::Latest);
        self.view_start = 0;
        self.chat_selected = None;
        if let Some(main) = &self.main {
            main.message_scroll.vadjustment().set_value(0.0);
        }
        self.jump_anchor = match request {
            WindowRequest::Around(id) => Some(id),
            _ => None,
        };
        if let Some(anchor) = &self.jump_anchor {
            self.view_start = rows
                .iter()
                .position(|r| &r.msg_id == anchor)
                .unwrap_or(0)
                .saturating_sub(RENDER_LIMIT / 2);
        }
        self.apply_cached_messages(thread_id, rows);
        if let Some(anchor) = &self.jump_anchor {
            if let Some(thread) = self.threads.get(thread_id) {
                if let Some(index) = thread.messages.iter().position(|m| &m.msg_id == anchor) {
                    self.view_start = index.saturating_sub(RENDER_LIMIT / 2);
                }
            }
        }
        self.refresh_chat();
    }

    pub(super) fn saved_messages(&mut self, messages: &[(String, String)]) {
        for (tid, id) in messages {
            if let Some(thread) = self.threads.get_mut(tid) {
                thread.mark_saved(id);
            }
        }
        self.prune_memory();
    }
}
