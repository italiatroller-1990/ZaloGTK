//! Desktop notifications for incoming messages.
//!
//! The GTK application sends `gio::Notification`s so messages surface in the
//! GNOME notification center (and desktop equivalents) even when the window
//! is hidden in the background. Clicking one opens the conversation through
//! the `app.open-thread` action, which carries the thread id.

use gtk4::gio;
use gtk4::gio::prelude::*;
use gtk4::glib;

pub fn viewing(selected: bool, visible: bool, active: bool, content_visible: bool) -> bool {
    selected && visible && active && content_visible
}

/// Announce one incoming message. A notification for the same conversation
/// replaces the previous one, so a busy chat does not flood the center.
pub fn incoming(
    app: &gtk4::Application,
    generation: u64,
    account: &str,
    thread_id: &str,
    title: &str,
    body: &str,
) {
    let notification = gio::Notification::new(title);
    notification.set_body(Some(body));
    notification.set_default_action_and_target_value(
        "app.open-thread",
        Some(&glib::Variant::from(&(generation, account, thread_id))),
    );
    app.send_notification(Some(&format!("msg-{thread_id}")), &notification);
}

pub fn open_target(target: &glib::Variant, generation: u64, account: &str) -> Option<String> {
    let (target_generation, target_account, thread_id) = target.get::<(u64, String, String)>()?;
    (target_generation == generation && target_account == account).then_some(thread_id)
}

/// Take a conversation's notification back (its messages were read).
pub fn clear(app: &gtk4::Application, thread_id: &str) {
    app.withdraw_notification(&format!("msg-{thread_id}"));
}

#[cfg(test)]
mod tests {
    #[test]
    fn notification_clicks_cannot_open_a_different_account_or_session() {
        let target = gtk4::glib::Variant::from(&(9u64, "account-a", "friend"));
        assert_eq!(
            super::open_target(&target, 9, "account-a").as_deref(),
            Some("friend")
        );
        assert!(super::open_target(&target, 10, "account-a").is_none());
        assert!(super::open_target(&target, 9, "account-b").is_none());
        assert!(super::open_target(
            &gtk4::glib::Variant::from("old-notification"),
            9,
            "account-a"
        )
        .is_none());
    }
    #[test]
    fn unread_and_notifications_require_an_actively_visible_conversation() {
        for selected in [false, true] {
            for visible in [false, true] {
                for active in [false, true] {
                    for content in [false, true] {
                        assert_eq!(
                            super::viewing(selected, visible, active, content),
                            selected && visible && active && content
                        );
                    }
                }
            }
        }
        assert!(
            !super::viewing(true, false, true, true),
            "hidden windows cannot read messages"
        );
        assert!(
            !super::viewing(true, true, false, true),
            "inactive windows cannot read messages"
        );
        assert!(super::viewing(true, true, true, true));
    }
}
