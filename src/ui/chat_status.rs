use gtk4::prelude::*;
use gtk4::{Align, Box, Button, Label, Orientation, Stack};
use libadwaita as adw;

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
}

/// GTK widget that renders the chat status and handles the retry action:
/// a centered spinner while syncing, an AdwStatusPage for the empty and
/// error states (with a Retry button on errors).
pub struct ChatStatusWidget {
    pub stack: Stack,
    spinner: gtk4::Spinner,
    loading_label: Label,
    status_page: adw::StatusPage,
    retry: Button,
}

impl ChatStatusWidget {
    pub fn new() -> Self {
        let spinner = gtk4::Spinner::new();
        spinner.set_size_request(32, 32);
        let loading_label = Label::new(Some("Syncing messages…"));
        loading_label.add_css_class("dim-label");

        let loading = Box::new(Orientation::Vertical, 12);
        loading.set_valign(Align::Center);
        loading.set_halign(Align::Center);
        loading.set_vexpand(true);
        loading.set_hexpand(true);
        loading.append(&spinner);
        loading.append(&loading_label);

        let retry = Button::with_label("Retry");
        retry.add_css_class("suggested-action");
        retry.set_halign(Align::Center);
        retry.set_visible(false);

        let status_page = adw::StatusPage::new();
        status_page.set_child(Some(&retry));

        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&status_page, Some("page"));

        Self {
            stack,
            spinner,
            loading_label,
            status_page,
            retry,
        }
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
        match status {
            ChatStatus::LoadingCache
            | ChatStatus::SyncingInitial
            | ChatStatus::SyncingOlder
            | ChatStatus::WaitingForRealtime => {
                self.stack.set_visible_child_name("loading");
                if matches!(status, ChatStatus::WaitingForRealtime) {
                    self.spinner.stop();
                } else {
                    self.spinner.start();
                }
                self.loading_label.set_text(status.text());
            }
            ChatStatus::NoMessages => {
                self.stack.set_visible_child_name("page");
                self.status_page.set_icon_name(Some("mail-unread-symbolic"));
                self.status_page.set_title("No messages yet");
                self.status_page
                    .set_description(Some("Messages you receive will appear here"));
                self.retry.set_visible(false);
            }
            ChatStatus::HistoryFailed { is_initial } => {
                self.stack.set_visible_child_name("page");
                self.status_page
                    .set_icon_name(Some("dialog-error-symbolic"));
                self.status_page.set_title(if is_initial {
                    "Failed to load history"
                } else {
                    "Failed to load older messages"
                });
                self.status_page
                    .set_description(Some("Check your connection, then try again."));
                self.retry.set_visible(true);
            }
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
}
