//! Persist history pages and send global history requests.

use zca_rust::{ThreadType, ZaloMessage};

use super::AppState;
use crate::{
    db,
    db::{HistoryState, StoredMessage},
    event::UiEvent,
    history::{Catchup, CatchupProgress, ReqKind},
};

impl AppState {
    pub(super) fn apply_history(&mut self, tt: ThreadType, messages: Vec<ZaloMessage>) {
        let Some(request_id) = self.history_requests.get(&tt).copied() else {
            return;
        };
        if self.history.type_state(tt).inflight_for.is_none() {
            return;
        }
        let Some(db) = self.db.clone() else {
            self.apply_history_page(tt, messages);
            return;
        };
        let rows = messages.iter().map(StoredMessage::from_message).collect();
        let checkpoint = self.history_checkpoint(tt, &messages);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match db
                .put_history_checkpoint(rows, db::thread_type_code(tt), checkpoint.clone())
                .await
            {
                Ok(()) => {
                    let _ = tx.unbounded_send(UiEvent::HistoryStored {
                        request_id,
                        thread_type: tt,
                        messages,
                        checkpoint,
                        cache_error: None,
                    });
                }
                Err(error) => {
                    let _ = tx.unbounded_send(UiEvent::HistoryStored {
                        request_id,
                        thread_type: tt,
                        messages,
                        checkpoint: None,
                        cache_error: Some(error),
                    });
                }
            }
        });
    }

    fn history_checkpoint(&self, tt: ThreadType, messages: &[ZaloMessage]) -> Option<HistoryState> {
        if self.history_cache_failed.contains(&tt) {
            return None;
        }
        let mut older_cursor = self.history_cursor.get(&tt).cloned();
        let mut newest_ts = self.history_watermarks.get(&tt).copied().unwrap_or(0);
        if let Some(catchup) = self.catchups.get(&tt) {
            let mut preview = catchup.clone();
            if preview.observe(messages.iter().map(|m| (m.msg_id.as_str(), m.ts)))
                != CatchupProgress::Complete
            {
                return None;
            }
            newest_ts = preview.newest_ts;
            older_cursor = older_cursor.or(preview.cursor);
        } else if let Some(oldest) = messages.iter().min_by_key(|m| m.ts) {
            older_cursor = Some(oldest.msg_id.clone());
        }
        Some(HistoryState {
            thread_type: db::thread_type_code(tt),
            older_cursor,
            newest_ts,
        })
    }

    pub(super) fn invalidate_history_requests(&mut self) {
        for tt in [ThreadType::User, ThreadType::Group] {
            *self.history_requests.entry(tt).or_default() += 1;
        }
        self.history.reset_inflight();
    }

    pub(super) fn start_catchup(&mut self) {
        self.invalidate_history_requests();
        for tt in [ThreadType::User, ThreadType::Group] {
            if self.history_cache_failed.remove(&tt) {
                if let Some(durable) = self.durable_history.get(&tt) {
                    self.history_watermarks.insert(tt, durable.newest_ts);
                    if let Some(cursor) = &durable.older_cursor {
                        self.history_cursor.insert(tt, cursor.clone());
                    } else {
                        self.history_cursor.remove(&tt);
                    }
                } else {
                    self.history_watermarks.remove(&tt);
                    self.history_cursor.remove(&tt);
                }
            }
            self.catchups.insert(
                tt,
                self.history_watermarks
                    .get(&tt)
                    .copied()
                    .map(Catchup::new)
                    .unwrap_or_else(Catchup::initial),
            );
            self.request_catchup(tt);
        }
        self.refresh_chat();
    }

    pub(super) fn request_catchup(&mut self, tt: ThreadType) {
        if self.client.is_none()
            || !self.connected
            || self.history.type_state(tt).inflight_for.is_some()
        {
            return;
        }
        let Some(catchup) = self.catchups.get(&tt).filter(|catchup| !catchup.paused) else {
            return;
        };
        let cursor = catchup.cursor.clone();
        self.history.begin(tt, "", ReqKind::Catchup);
        self.send_history(tt, cursor);
    }

    pub(super) fn apply_catchup_page(&mut self, tt: ThreadType, messages: Vec<ZaloMessage>) {
        let catchup = self.catchups.get_mut(&tt).expect("active catch-up");
        let progress = catchup.observe(messages.iter().map(|m| (m.msg_id.as_str(), m.ts)));
        self.history.finish_failure(tt); // catch-up has an independent page budget
        let selected = self.selected.clone();
        let mut selected_touched = false;
        for message in messages {
            selected_touched |= selected.as_deref() == Some(message.thread_id.as_str());
            self.ingest_with_render(message, false, false);
        }
        if selected_touched {
            if let Some(selected) = &selected {
                self.mark_read(selected);
            }
        }
        if progress == CatchupProgress::Complete {
            let catchup = self.catchups.remove(&tt).expect("completed catch-up");
            if !self.history_cache_failed.contains(&tt) {
                self.history_watermarks.insert(tt, catchup.newest_ts);
                if let Some(cursor) = catchup.cursor {
                    self.history_cursor.entry(tt).or_insert(cursor);
                }
            } else {
                self.show_recovery_notice("History is visible but could not be saved");
            }
        }
        self.rebuild_sidebar();
        self.refresh_chat();
        match progress {
            CatchupProgress::Continue => self.request_catchup(tt),
            CatchupProgress::Complete => {
                if let Some(selected) = selected.filter(|tid| {
                    !self.cache_loading.contains(tid)
                        && self
                            .threads
                            .get(tid)
                            .is_some_and(|thread| thread.thread_type == tt)
                }) {
                    self.request_history(&selected, false, ReqKind::Initial);
                }
            }
            CatchupProgress::Paused => self.show_recovery_notice("Recent message recovery paused"),
        }
    }

    pub(super) fn show_recovery_notice(&self, text: &str) {
        if let Some(main) = &self.main {
            let toast = libadwaita::Toast::new(text);
            toast.set_button_label(Some("Retry"));
            toast.set_timeout(0);
            let tx = self.tx.clone();
            toast.connect_button_clicked(move |_| {
                let _ = tx.unbounded_send(UiEvent::RetryRecovery);
            });
            main.toast_overlay.add_toast(toast);
        }
    }

    pub(super) fn resume_catchups(&mut self) {
        if !self.connected || self.client.is_none() {
            return;
        }
        if !self.history_cache_failed.is_empty() {
            self.start_catchup();
            return;
        }
        for tt in [ThreadType::User, ThreadType::Group] {
            if let Some(catchup) = self.catchups.get_mut(&tt).filter(|catchup| catchup.paused) {
                catchup.paused = false;
                catchup.pages = 0;
                self.request_catchup(tt);
            }
        }
        self.refresh_chat();
    }

    pub(super) fn send_history(&mut self, tt: ThreadType, cursor: Option<String>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let request_id = self.history_requests.entry(tt).or_default();
        *request_id += 1;
        let request_id = *request_id;

        let timeout_tx = self.tx.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let _ = timeout_tx.unbounded_send(UiEvent::HistoryTimeout {
                request_id,
                thread_type: tt,
            });
        });

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Err(error) = client
                .history_tracked(tt, cursor.as_deref(), request_id)
                .await
            {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not load history: {error}"),
                });
                let _ = tx.unbounded_send(UiEvent::HistoryFailed {
                    request_id,
                    thread_type: tt,
                });
            }
        });
    }
}
