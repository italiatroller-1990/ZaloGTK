//! Persist history before advancing its cursor, and drive reconnect catch-up.
//! Protocol decisions live in crate::sync; this module bridges them to GTK events.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use gtk4::gio;
use gtk4::prelude::*;
use zca_rust::{ThreadType, ZaloMessage};

use super::AppState;
use crate::{db, db::StoredMessage, event::UiEvent, history::ReqKind};

pub(super) struct ManualSync {
    pending: HashSet<ThreadType>,
    failed: bool,
    toast: libadwaita::Toast,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        Rc<RefCell<AppState>>,
        futures_channel::mpsc::UnboundedReceiver<UiEvent>,
        tokio::runtime::Runtime,
    ) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let app = gtk4::Application::new(
            Some(format!("io.github.zalogtk.tests.sync-menu.n{id}")),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).unwrap();
        let (tx, rx) = futures_channel::mpsc::unbounded();
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let mut state = AppState::new(app.clone(), tx, rt.handle().clone(), None, shutdown);
        state.main = Some(crate::ui::mainwin::MainUi::new(&app));
        let state = Rc::new(RefCell::new(state));
        AppState::install_sync_action(&state);
        (state, rx, rt)
    }

    fn simulate_inflight_sync(state: &mut AppState) {
        state.sync_connected = true;
        let toast = libadwaita::Toast::new("Synchronizing messages…");
        state
            .main
            .as_ref()
            .unwrap()
            .toast_overlay
            .add_toast(toast.clone());
        state.manual_sync = Some(ManualSync {
            pending: HashSet::from([ThreadType::User, ThreadType::Group]),
            failed: false,
            toast,
        });
        for tt in [ThreadType::User, ThreadType::Group] {
            state.catchups.insert(tt, crate::sync::CatchUp::new(0));
            state.history.begin(tt, "__sync__", ReqKind::Initial);
        }
        state.update_sync_action();
    }

    #[test]
    fn menu_dispatches_sync_and_ignores_activation_when_offline_or_busy() {
        crate::ui::test_support::run_gtk_test(|| {
            let (state, mut rx, _rt) = fixture();
            let menu = crate::ui::dialogs::app_menu_model();
            let section = menu.item_link(0, gio::MENU_LINK_SECTION).unwrap();
            let action_name = section
                .item_attribute_value(0, gio::MENU_ATTRIBUTE_ACTION, None)
                .unwrap();
            assert_eq!(action_name.str(), Some("app.sync-messages"));
            let app = state.borrow().app.clone();
            assert!(!state.borrow().sync_action.as_ref().unwrap().is_enabled());
            app.activate_action("sync-messages", None);
            assert!(rx.try_recv().is_err());

            // Simulate the listener's connected state; verify the real GAction
            // dispatch without sending a request to a live account.
            state.borrow_mut().sync_connected = true;
            state.borrow().update_sync_action();
            app.activate_action("sync-messages", None);
            assert!(matches!(rx.try_recv(), Ok(UiEvent::SyncMessages)));
            state
                .borrow_mut()
                .history
                .begin(ThreadType::User, "__sync__", ReqKind::Initial);
            state.borrow().update_sync_action();
            app.activate_action("sync-messages", None);
            assert!(
                rx.try_recv().is_err(),
                "busy menu must not queue duplicate syncs"
            );

            state.borrow_mut().sync_connected = false;
            let generation = state.borrow().sync_generation;
            AppState::handle(&state, UiEvent::SyncMessages);
            assert_eq!(state.borrow().sync_generation, generation);
            assert!(state.borrow().manual_sync.is_none());
            state.borrow().main.as_ref().unwrap().window.destroy();
        });
    }

    #[test]
    fn manual_sync_waits_for_both_types_and_recovers_from_errors_and_disconnects() {
        crate::ui::test_support::run_gtk_test(|| {
            for fail_group in [false, true] {
                let (state, _rx, _rt) = fixture();
                simulate_inflight_sync(&mut state.borrow_mut());
                AppState::handle(
                    &state,
                    UiEvent::HistoryStored {
                        generation: 0,
                        thread_type: ThreadType::User,
                        messages: Vec::new(),
                    },
                );
                assert_eq!(
                    state.borrow().manual_sync.as_ref().unwrap().pending.len(),
                    1
                );
                assert!(!state.borrow().sync_action.as_ref().unwrap().is_enabled());
                let event = if fail_group {
                    UiEvent::HistoryFailed {
                        thread_type: ThreadType::Group,
                    }
                } else {
                    UiEvent::HistoryStored {
                        generation: 0,
                        thread_type: ThreadType::Group,
                        messages: Vec::new(),
                    }
                };
                AppState::handle(&state, event);
                assert!(state.borrow().manual_sync.is_none());
                assert!(state.borrow().sync_action.as_ref().unwrap().is_enabled());
                if fail_group {
                    assert!(state.borrow().catchups.contains_key(&ThreadType::Group));
                }

                simulate_inflight_sync(&mut state.borrow_mut());
                AppState::handle(
                    &state,
                    UiEvent::Disconnected {
                        reason: "test connection loss".into(),
                    },
                );
                assert!(state.borrow().manual_sync.is_none());
                assert!(!state.borrow().sync_action.as_ref().unwrap().is_enabled());
                state.borrow().main.as_ref().unwrap().window.destroy();
            }
        });
    }
}

impl AppState {
    pub fn install_sync_action(me: &Rc<RefCell<Self>>) {
        let action = gio::SimpleAction::new("sync-messages", None);
        action.set_enabled(false);
        let tx = me.borrow().tx.clone();
        action.connect_activate(move |_, _| {
            let _ = tx.unbounded_send(UiEvent::SyncMessages);
        });
        let mut state = me.borrow_mut();
        state.app.add_action(&action);
        state.sync_action = Some(action);
        state.update_sync_action();
    }

    pub(super) fn update_sync_action(&self) {
        if let Some(action) = &self.sync_action {
            action.set_enabled(
                self.sync_connected
                    && self.main.is_some()
                    && self.manual_sync.is_none()
                    && self.history.user.inflight_for.is_none()
                    && self.history.group.inflight_for.is_none(),
            );
        }
    }

    pub(super) fn sync_messages(&mut self) {
        if !self.sync_connected || self.client.is_none() {
            self.set_status("Connect to Zalo before synchronizing messages");
            return;
        }
        if self.manual_sync.is_some()
            || self.history.user.inflight_for.is_some()
            || self.history.group.inflight_for.is_some()
        {
            self.set_status("Messages are already synchronizing");
            return;
        }
        let Some(main) = &self.main else { return };
        let toast = libadwaita::Toast::new("Synchronizing messages…");
        toast.set_timeout(0);
        toast.set_priority(libadwaita::ToastPriority::High);
        main.toast_overlay.add_toast(toast.clone());
        self.manual_sync = Some(ManualSync {
            pending: HashSet::from([ThreadType::User, ThreadType::Group]),
            failed: false,
            toast,
        });
        self.sync_generation += 1;
        for tt in [ThreadType::User, ThreadType::Group] {
            // Continue any paused catch-up at its previous cursor. Completed
            // types start at the newest page and their saved sync boundary.
            self.catchups
                .entry(tt)
                .or_insert_with(|| {
                    crate::sync::CatchUp::new(self.sync_watermarks.get(&tt).copied().unwrap_or(0))
                })
                .pages = 0;
            self.request_catchup(tt);
        }
        self.update_sync_action();
    }

    pub(super) fn finish_manual_sync_type(&mut self, tt: ThreadType, success: bool) {
        let Some(sync) = &mut self.manual_sync else {
            return;
        };
        if !sync.pending.remove(&tt) {
            return;
        }
        sync.failed |= !success;
        if !sync.pending.is_empty() {
            return;
        }
        let sync = self.manual_sync.take().unwrap();
        sync.toast.dismiss();
        self.set_status(if sync.failed {
            "Some messages could not be synchronized. Try Sync messages again."
        } else {
            "Messages synchronized"
        });
    }

    pub(super) fn interrupt_manual_sync(&mut self) {
        if let Some(sync) = self.manual_sync.take() {
            sync.toast.dismiss();
            self.set_status("Message synchronization interrupted — reconnect and try again");
        }
    }

    pub(super) fn apply_history(&mut self, tt: ThreadType, messages: Vec<ZaloMessage>) {
        let Some(db) = self.db.clone() else {
            self.apply_history_page(tt, messages);
            return;
        };
        let cursor = messages
            .iter()
            .min_by_key(|message| message.ts)
            .map(|message| message.msg_id.clone());
        let advance = !self.catchups.contains_key(&tt) || !self.history_cursor.contains_key(&tt);
        let watermark = self.catchups.get(&tt).cloned().and_then(|mut catchup| {
            (catchup.observe(
                messages
                    .iter()
                    .map(|message| (message.msg_id.clone(), message.ts)),
            ) == crate::sync::Progress::Complete)
                .then_some(catchup.newest_ts)
        });
        let rows = messages.iter().map(StoredMessage::from_message).collect();
        let (tx, generation) = (self.tx.clone(), self.sync_generation);
        self.rt.spawn(async move {
            match db
                .put_history(rows, db::thread_type_code(tt), cursor, advance, watermark)
                .await
            {
                Ok(()) => {
                    let _ = tx.unbounded_send(UiEvent::HistoryStored {
                        generation,
                        thread_type: tt,
                        messages,
                    });
                }
                Err(error) => {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Could not save history: {error}"),
                    });
                    let _ = tx.unbounded_send(UiEvent::HistoryFailed { thread_type: tt });
                }
            }
        });
    }

    pub(super) fn start_catchup(&mut self) {
        self.interrupt_manual_sync();
        self.sync_generation += 1;
        self.history.reset_inflight();
        for tt in [ThreadType::User, ThreadType::Group] {
            self.catchups.insert(
                tt,
                crate::sync::CatchUp::new(self.sync_watermarks.get(&tt).copied().unwrap_or(0)),
            );
            self.request_catchup(tt);
        }
        self.update_sync_action();
    }

    pub(super) fn request_catchup(&mut self, tt: ThreadType) {
        if self.client.is_none() || self.history.type_state(tt).inflight_for.is_some() {
            return;
        }
        let cursor = self
            .catchups
            .get(&tt)
            .and_then(|state| state.cursor.clone());
        self.history.begin(tt, "__sync__", ReqKind::Initial);
        self.send_history(tt, cursor);
    }

    pub(super) fn send_history(&mut self, tt: ThreadType, cursor: Option<String>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.update_sync_action();
        let request_id = self.history_requests.entry(tt).or_default();
        *request_id += 1;
        let (request_id, generation) = (*request_id, self.sync_generation);
        let timeout_tx = self.tx.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let _ = timeout_tx.unbounded_send(UiEvent::HistoryTimeout {
                generation,
                request_id,
                thread_type: tt,
            });
        });
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Err(error) = client.history(tt, cursor.as_deref()).await {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not load history: {error}"),
                });
                let _ = tx.unbounded_send(UiEvent::HistoryFailed { thread_type: tt });
            }
        });
    }
}
