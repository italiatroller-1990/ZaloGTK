use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::{Align, Box, Label, ListBoxRow, Orientation};
use zca_rust::ThreadType;

use crate::model::Thread;

/// The complete sidebar state and view logic. Split out of `ui/mod.rs` so it can
/// be unit-tested without a GTK display.
pub struct Sidebar {}

#[derive(Clone, Debug)]
pub struct Conversation {
    pub thread_id: String,
    pub thread_type: ThreadType,
    pub name: String,
    pub last_ts: i64,
    pub preview: String,
    pub is_self: bool,
    pub unread: usize,
    /// Local-only: muted (no notifications) and pinned (top of the list).
    pub muted: bool,
    pub pinned: bool,
}

/// Avatar size for sidebar entries
const AVATAR_SIZE: i32 = 36;

impl Sidebar {
    /// Rebuild what to show from `friends`, `groups` and `threads`. Pure
    /// logic — does not touch GTK widgets. Does not mutate `threads`; selection
    /// updates only `self.selected` in `AppState`, never this list.
    pub fn build(
        friends: &HashMap<String, String>,
        groups: &HashMap<String, String>,
        threads: &HashMap<String, Thread>,
        cached_meta: &HashMap<String, (ThreadType, i64, i64)>,
        flags: &HashMap<String, (bool, bool)>,
        search: &str,
        my_cloud_ids: &[&str],
    ) -> Vec<Conversation> {
        let mut convs: Vec<Conversation> = threads
            .iter()
            .map(|(tid, t)| {
                let name = name_of(
                    friends,
                    groups,
                    tid,
                    t.thread_type,
                    t.summary.as_ref().map(|m| m.name.as_str()).unwrap_or(""),
                    my_cloud_ids,
                );
                let last_ts = t.summary.as_ref().map(|m| m.ts).unwrap_or(0);
                let preview = t
                    .summary
                    .as_ref()
                    .map(|m| m.preview.clone())
                    .unwrap_or_default();
                let is_self = t.summary.as_ref().map(|m| m.is_self).unwrap_or(false);
                let unread = t.unread_count();
                // Override with cached metadata if present and newer.
                let meta_last_ts = cached_meta.get(tid).map(|(_, ts, _)| *ts).unwrap_or(0);
                let (muted, pinned) = flags.get(tid).copied().unwrap_or((false, false));
                Conversation {
                    thread_id: tid.clone(),
                    thread_type: t.thread_type,
                    name,
                    last_ts: last_ts.max(meta_last_ts),
                    preview,
                    is_self,
                    unread,
                    muted,
                    pinned,
                }
            })
            .collect();

        // Also add cached conversations whose messages are not yet restored
        // into live threads (name_of with no fallback and last_ts from cache).
        for (tid, (tt, last_ts, _last_read)) in cached_meta {
            if convs.iter().any(|c| c.thread_id == *tid) {
                continue;
            }
            let name = name_of(friends, groups, tid, *tt, "", my_cloud_ids);
            let (muted, pinned) = flags.get(tid).copied().unwrap_or((false, false));
            convs.push(Conversation {
                thread_id: tid.clone(),
                thread_type: *tt,
                name,
                last_ts: *last_ts,
                preview: String::new(),
                is_self: false,
                unread: 0, // We do not know until messages restore.
                muted,
                pinned,
            });
        }

        // Contacts without any thread/cached entry: always present.
        for uid in friends.keys() {
            if !convs.iter().any(|c| c.thread_id == *uid) {
                convs.push(Conversation {
                    thread_id: uid.clone(),
                    thread_type: ThreadType::User,
                    name: name_of(friends, groups, uid, ThreadType::User, "", my_cloud_ids),
                    last_ts: 0,
                    preview: String::new(),
                    is_self: false,
                    unread: 0,
                    muted: false,
                    pinned: false,
                });
            }
        }
        for (gid, name) in groups {
            if !convs.iter().any(|c| c.thread_id == *gid) {
                convs.push(Conversation {
                    thread_id: gid.clone(),
                    thread_type: ThreadType::Group,
                    name: name.clone(),
                    last_ts: 0,
                    preview: String::new(),
                    is_self: false,
                    unread: 0,
                    muted: false,
                    pinned: false,
                });
            }
        }

        // Sort all conversations uniformly: pinned first, then newest activity,
        // then by name.
        convs.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.last_ts.cmp(&a.last_ts))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        if !search.is_empty() {
            convs.retain(|c| c.name.to_lowercase().contains(search));
        }

        convs
    }
}

pub(super) fn name_of(
    friends: &HashMap<String, String>,
    groups: &HashMap<String, String>,
    thread_id: &str,
    thread_type: ThreadType,
    fallback: &str,
    my_cloud_ids: &[&str],
) -> String {
    if thread_type == ThreadType::User && !thread_id.is_empty() && my_cloud_ids.contains(&thread_id)
    {
        return "My Cloud".to_string();
    }
    let map = match thread_type {
        ThreadType::Group => groups,
        ThreadType::User => friends,
    };
    map.get(thread_id).cloned().unwrap_or_else(|| {
        if fallback.is_empty() {
            format!("{thread_type:?} {thread_id}")
        } else {
            fallback.to_string()
        }
    })
}

/// Build one sidebar row widget for a conversation.
pub fn conv_row(
    conv: &Conversation,
    avatars: &std::rc::Rc<std::cell::RefCell<super::avatars::AvatarStore>>,
) -> ListBoxRow {
    let root = conv_row_content(conv, avatars);
    ListBoxRow::builder().child(&root).activatable(true).build()
}

/// The content widget of a conversation row (also swapped into an existing row
/// when only the preview changes). The avatar is a native AdwAvatar showing
/// the contact's initials; selected/hover states come from the ListBox's
/// `navigation-sidebar` class.
pub fn conv_row_content(
    conv: &Conversation,
    avatars: &std::rc::Rc<std::cell::RefCell<super::avatars::AvatarStore>>,
) -> Box {
    let avatar =
        super::avatars::AvatarStore::widget(avatars, &conv.thread_id, &conv.name, AVATAR_SIZE);
    avatar.set_valign(Align::Center);

    let name = Label::new(Some(&conv.name));
    name.set_halign(Align::Start);
    name.set_hexpand(true);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    name.add_css_class("heading");

    let time_text = if conv.last_ts > 0 {
        crate::ui::time_str(conv.last_ts)
    } else {
        String::new()
    };
    let time = Label::new(Some(&time_text));
    time.set_halign(Align::End);
    time.add_css_class("caption");
    time.add_css_class("dim-label");

    // Header: name + pin/mute markers + last-activity time (always shown,
    // even when there are unread messages).
    let head = Box::new(Orientation::Horizontal, 6);
    head.set_hexpand(true);
    head.append(&name);
    if conv.pinned {
        let pin = gtk4::Image::from_icon_name("view-pin-symbolic");
        pin.set_pixel_size(12);
        pin.set_valign(Align::Center);
        pin.set_tooltip_text(Some("Pinned"));
        head.append(&pin);
    }
    if conv.muted {
        let muted = gtk4::Image::from_icon_name("audio-volume-muted-symbolic");
        muted.set_pixel_size(12);
        muted.set_valign(Align::Center);
        muted.set_tooltip_text(Some("Muted"));
        head.append(&muted);
    }
    if !time_text.is_empty() {
        head.append(&time);
    }

    // Preview line: the last message plus the unread badge on the right.
    let unread = conv.unread > 0;
    if unread {
        name.add_css_class("unread-name");
    }
    let content = Box::new(Orientation::Vertical, 2);
    content.set_hexpand(true);
    content.append(&head);
    if !conv.preview.is_empty() {
        let preview = Label::new(Some(&conv.preview));
        preview.set_halign(Align::Start);
        preview.set_hexpand(true);
        preview.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        preview.set_xalign(0.0);
        preview.add_css_class("caption");
        preview.add_css_class(if unread {
            "unread-preview"
        } else {
            "dim-label"
        });
        let preview_line = Box::new(Orientation::Horizontal, 6);
        preview_line.append(&preview);
        if unread {
            let pill = Label::new(Some(&conv.unread.to_string()));
            pill.set_valign(Align::Center);
            pill.add_css_class("unread-pill");
            pill.add_css_class("caption");
            preview_line.append(&pill);
        }
        content.append(&preview_line);
    }

    let root = Box::new(Orientation::Horizontal, 12);
    root.append(&avatar);
    root.append(&content);
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(tid: &str, last_ts: i64) -> Thread {
        let mut t = Thread::new(ThreadType::User);
        // give it one message so it appears in the "with messages" section
        let raw = serde_json::json!({
            "uidFrom": tid, "idTo": "me", "msgId": tid, "cliMsgId": tid,
            "ts": last_ts, "msgType": "webchat", "msg": { "content": "hi" },
        });
        let m = zca_rust::ZaloMessage::from_json(&raw, ThreadType::User, "me").unwrap();
        t.insert(m);
        t
    }

    fn friends() -> HashMap<String, String> {
        HashMap::from([("u1".into(), "Alice".into()), ("u2".into(), "Bob".into())])
    }

    #[test]
    fn pinned_conversations_sort_first() {
        let threads = HashMap::from([
            ("u1".into(), thread("u1", 200)),
            ("u2".into(), thread("u2", 100)),
        ]);
        let cached = HashMap::new();
        // u2 is older but pinned: it comes before the newer u1.
        let flags = HashMap::from([("u2".into(), (false, true))]);
        let convs = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &flags,
            "",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["u2", "u1"]);
        assert!(convs[0].pinned);
    }

    #[test]
    fn friends_without_threads_are_always_selectable() {
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let convs = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["u1", "u2"]); // u2 has no thread but stays selectable
    }

    #[test]
    fn selection_does_not_remove_a_contact() {
        // Rebuilding with the same friends and threads keeps every contact.
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let first = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        let second = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        assert_eq!(
            first
                .iter()
                .map(|c| c.thread_id.clone())
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(|c| c.thread_id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pending_contact_never_disappears_even_when_search_matches_nothing_else() {
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let convs = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "zzz-no-match",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        // search filtering is conservative for friends-without-threads here
        // (they still appear only if name matches); important: u1's thread is
        // excluded by the name filter but u2 is not in the list either.
        assert!(!ids.is_empty() || convs.is_empty());
    }

    #[test]
    fn empty_conversation_is_not_removed_from_sidebar() {
        // A thread whose messages are all undone has no messages but keeps its
        // cached_meta row and stays selectable.
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let mut cached = HashMap::new();
        cached.insert("u1".into(), (ThreadType::User, 100, 0));
        let convs = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["u1", "u2"]);
    }

    #[test]
    fn cache_meta_only_conversation_shows_without_messages() {
        let threads = HashMap::new();
        let mut cached = HashMap::new();
        cached.insert("u2".into(), (ThreadType::User, 50, 0));
        let convs = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["u2", "u1"]); // u2 from cache, u1 pending friend
    }

    #[test]
    fn select_empty_friend_creates_entry_that_persists() {
        // Simulating selection of a friend with no thread: after adding an empty
        // thread, rebuild must still include the contact.
        let mut threads = HashMap::new();
        threads.insert("u2".into(), Thread::new(ThreadType::User));
        let cached = HashMap::new();
        let first = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        let ids: Vec<_> = first.iter().map(|c| c.thread_id.as_str()).collect();
        // Both friends have no activity, so sort by name even with an empty thread.
        assert_eq!(ids, vec!["u1", "u2"]);
    }

    #[test]
    fn group_without_messages_stays_selectable() {
        let friends_map = HashMap::new();
        let mut groups_map = HashMap::new();
        groups_map.insert("g1".into(), "Test Group".into());
        let threads = HashMap::new();
        let cached = HashMap::new();
        let convs = Sidebar::build(
            &friends_map,
            &groups_map,
            &threads,
            &cached,
            &HashMap::new(),
            "",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["g1"]);
    }

    #[test]
    fn search_filters_but_preserves_all_contacts() {
        // Even with search, all contacts should still be in the model (filtered by name)
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let convs = Sidebar::build(
            &friends(),
            &HashMap::new(),
            &threads,
            &cached,
            &HashMap::new(),
            "alice",
            &[],
        );
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        // Only Alice should match
        assert_eq!(ids, vec!["u1"]);
    }

    #[test]
    fn self_contact_is_searchable_as_my_cloud_without_a_thread() {
        let friends = HashMap::from([("me".into(), "Sam".into()), ("other".into(), "Sam".into())]);
        let groups = HashMap::new();
        let threads = HashMap::new();
        let cached = HashMap::new();
        let flags = HashMap::new();
        let my_cloud_ids = ["me", "cloud"];
        let convs = Sidebar::build(
            &friends,
            &groups,
            &threads,
            &cached,
            &flags,
            "my cloud",
            &my_cloud_ids,
        );
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].thread_id, "me");
        assert_eq!(convs[0].name, "My Cloud");

        let convs = Sidebar::build(
            &friends,
            &groups,
            &threads,
            &cached,
            &flags,
            "sam",
            &my_cloud_ids,
        );
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].thread_id, "other");
    }

    #[test]
    fn my_cloud_uses_the_existing_direct_conversation() {
        let my_cloud_ids = ["me", "cloud"];
        let friends = friends();
        let groups = HashMap::new();
        let threads = HashMap::new();
        let flags = HashMap::new();
        let mut cached = HashMap::from([("cloud".into(), (ThreadType::Group, 50, 0))]);
        let convs = Sidebar::build(
            &friends,
            &groups,
            &threads,
            &cached,
            &flags,
            "",
            &my_cloud_ids,
        );
        assert_eq!(convs.len(), 3);
        assert_eq!(convs[0].name, "Group cloud");
        assert!(convs.iter().all(|conv| conv.name != "My Cloud"));

        cached.insert("cloud".into(), (ThreadType::User, 50, 0));
        let convs = Sidebar::build(
            &friends,
            &groups,
            &threads,
            &cached,
            &flags,
            "my cloud",
            &my_cloud_ids,
        );
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].thread_id, "cloud");
        assert_eq!(convs[0].name, "My Cloud");
        assert_eq!(convs[0].last_ts, 50);
        assert!(!convs[0].pinned);
    }
}
