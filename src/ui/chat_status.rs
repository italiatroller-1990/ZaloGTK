use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::{Align, Box, Button, Label, Orientation, Stack};

use crate::history::ReqKind;
use crate::model::Thread;
use zca_rust::ThreadType;

/// The visible synchronization status of a single conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatStatus {
    /// Disk restore is running for this conversation.
    LoadingCache,
    /// Initial history page is in flight (opened a conversation with no messages yet).
    SyncingInitial,
    /// Scroll-up pagination is in flight.
    SyncingOlder,
    /// The initial page answered empty/failed, and a listener may still deliver
    /// realtime messages. No more automatic paging is scheduled for now.
    WaitingForRealtime,
    /// No automatic paging is running, no cache load, no in-flight history.
    /// Only reachable after all of the above have finished.
    NoMessages,
    /// History request failed; show error + retry button.
    HistoryFailed { is_initial: bool },
}

impl ChatStatus {
    /// Main label text.
    pub fn text(&self) -> &'static str {
        match self {
            ChatStatus::LoadingCache => "Loading cached messages…",
            ChatStatus::SyncingInitial => "Syncing messages…",
            ChatStatus::SyncingOlder => "Syncing older messages…",
            ChatStatus::WaitingForRealtime => "Waiting for messages…",
            ChatStatus::NoMessages => "No messages yet",
            ChatStatus::HistoryFailed { is_initial: true } => "Failed to load history",
            ChatStatus::HistoryFailed { is_initial: false } => "Failed to load older messages",
        }
    }

    /// Whether to show a retry button.
    pub fn show_retry(&self) -> bool {
        matches!(self, ChatStatus::HistoryFailed { .. })
    }
}

/// Derives the status for a conversation from pure state (no GTK).
pub fn derive_status(
    selected: Option<&str>,
    threads: &HashMap<String, Thread>,
    cache_loading: &HashMap<String, bool>,
    type_state: &HashMap<ThreadType, TypeState>,
) -> ChatStatus {
    let Some(tid) = selected else {
        return ChatStatus::NoMessages;
    };
    let Some(t) = threads.get(tid) else {
        return ChatStatus::NoMessages;
    };
    let tt = t.thread_type;

    // 1. Cache restore still running?
    if cache_loading.get(tid).copied().unwrap_or(false) {
        return ChatStatus::LoadingCache;
    }

    // 2. In-flight history page for this thread type?
    if let Some(ts) = type_state.get(&tt) {
        if ts.inflight_for.as_deref() == Some(tid) {
            return match ts.inflight_kind {
                Some(ReqKind::Initial) => ChatStatus::SyncingInitial,
                Some(ReqKind::Older) => ChatStatus::SyncingOlder,
                None => ChatStatus::SyncingInitial,
            };
        }
    }

    // 3. Thread has no messages. What is the history state for this conversation?
    if t.messages.is_empty() {
        let can_continue_auto = type_state
            .get(&tt)
            .map(|ts| {
                ts.pages < ts.max_type_pages
                    && !ts.exhausted
                    && t.history.quiet_pages < ts.max_quiet_pages
                    && t.history.failures < ts.max_failures
            })
            .unwrap_or(false);

        if can_continue_auto {
            // A global request could still be sent (maybe for another conversation);
            // listener is alive → "Waiting for messages…" until we know otherwise.
            return ChatStatus::WaitingForRealtime;
        }

        // Automatic paging has stopped (exhausted, budget, quiet, or failures).
        // If we had failures, surface the error with retry.
        if t.history.failures > 0 {
            return ChatStatus::HistoryFailed {
                is_initial: t.history.pages == 0,
            };
        }

        return ChatStatus::NoMessages;
    }

    // 4. Thread has messages. If a scroll-up request is running for *this*
    // conversation, show the older-messages status.
    if let Some(ts) = type_state.get(&tt) {
        if ts.inflight_for.as_deref() == Some(tid)
            && matches!(ts.inflight_kind, Some(ReqKind::Older))
        {
            return ChatStatus::SyncingOlder;
        }
    }

    ChatStatus::NoMessages
}

/// Per-thread-type state needed for the status decision (subset of TypeHistory).
#[derive(Debug, Clone)]
pub struct TypeState {
    pub pages: u32,
    pub exhausted: bool,
    pub inflight_for: Option<String>,
    pub inflight_kind: Option<ReqKind>,
    pub max_type_pages: u32,
    pub max_quiet_pages: u32,
    pub max_failures: u32,
}

/// GTK widget that renders the chat status and handles the retry action.
pub struct ChatStatusWidget {
    pub stack: Stack,
    label: Label,
    retry: Button,
    loading: Box,
    spinner: gtk4::Spinner,
    loading_label: Label,
    no_messages: Box,
    error: Box,
}

impl ChatStatusWidget {
    pub fn new() -> Self {
        let label = Label::new(None);
        label.set_halign(Align::Start);
        label.add_css_class("dim-label");
        label.set_margin_start(12);
        label.set_margin_bottom(8);

        let retry = Button::with_label("Retry");
        retry.add_css_class("suggested-action");
        retry.set_margin_start(12);
        retry.set_margin_bottom(8);
        retry.set_visible(false);

        let error_box = Box::new(Orientation::Horizontal, 8);
        error_box.set_margin_start(12);
        error_box.set_margin_bottom(8);
        error_box.append(&label);
        error_box.append(&retry);

        let loading = Box::new(Orientation::Vertical, 12);
        loading.set_valign(Align::Center);
        loading.set_halign(Align::Center);
        let spinner = gtk4::Spinner::new();
        spinner.set_size_request(48, 48);
        let loading_label = Label::new(Some("Syncing messages…"));
        loading.append(&spinner);
        loading.append(&loading_label);

        let no_messages = Box::new(Orientation::Vertical, 8);
        no_messages.set_valign(Align::Center);
        no_messages.set_halign(Align::Center);
        no_messages.append(&Label::new(Some("No messages yet")));

        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&no_messages, Some("no_messages"));
        stack.add_named(&error_box, Some("error"));

        Self {
            stack,
            label,
            retry,
            loading,
            spinner,
            loading_label,
            no_messages,
            error: error_box,
        }
    }

    pub fn widget(&self) -> &Stack {
        &self.stack
    }

    pub fn connect_retry<F>(&self, f: F)
    where
        F: Fn() + 'static,
    {
        self.retry.connect_clicked(move |_| f());
    }

    /// Update the visible state. Does not flash between loading and empty;
    /// the stack switches atomically.
    pub fn set_status(&self, status: ChatStatus) {
        let name = match status {
            ChatStatus::LoadingCache
            | ChatStatus::SyncingInitial
            | ChatStatus::SyncingOlder
            | ChatStatus::WaitingForRealtime => "loading",
            ChatStatus::NoMessages => "no_messages",
            ChatStatus::HistoryFailed { .. } => "error",
        };
        self.stack.set_visible_child_name(name);

        if let ChatStatus::HistoryFailed { is_initial } = status {
            self.label.set_text(if is_initial {
                "Failed to load history. Tap Retry to try again."
            } else {
                "Failed to load older messages. Tap Retry to try again."
            });
            self.retry.set_visible(true);
        } else {
            self.retry.set_visible(false);
        }

        // Update the loading label to match the specific status.
        if matches!(
            status,
            ChatStatus::LoadingCache
                | ChatStatus::SyncingInitial
                | ChatStatus::SyncingOlder
                | ChatStatus::WaitingForRealtime
        ) {
            if matches!(status, ChatStatus::WaitingForRealtime) {
                self.spinner.stop();
            } else {
                self.spinner.start();
            }
            self.loading_label.set_text(status.text());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_text() {
        assert_eq!(ChatStatus::LoadingCache.text(), "Loading cached messages…");
        assert_eq!(ChatStatus::SyncingInitial.text(), "Syncing messages…");
        assert_eq!(ChatStatus::SyncingOlder.text(), "Syncing older messages…");
        assert_eq!(
            ChatStatus::WaitingForRealtime.text(),
            "Waiting for messages…"
        );
        assert_eq!(ChatStatus::NoMessages.text(), "No messages yet");
    }

    #[test]
    fn test_show_retry() {
        assert!(!ChatStatus::LoadingCache.show_retry());
        assert!(!ChatStatus::SyncingInitial.show_retry());
        assert!(!ChatStatus::NoMessages.show_retry());
        assert!(ChatStatus::HistoryFailed { is_initial: true }.show_retry());
        assert!(ChatStatus::HistoryFailed { is_initial: false }.show_retry());
    }
}
