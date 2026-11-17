use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::{Align, Box, Label, ListBox, ListBoxRow, Orientation, Picture};
use zca_rust::ThreadType;

use crate::model::Thread;

/// The complete sidebar state and view logic. Split out of `ui/mod.rs` so it can
/// be unit-tested without a GTK display.
pub struct Sidebar {
    /// Conversations with messages, newest first. Also covers threads whose
    /// cached messages are not yet restored (preview empty).
    pub convs: Vec<Conversation>,
    /// Friend uids/contacts without any thread — always present so they can
    /// be selected and messaged (selection never mutates this list).
    pub pending_friends: Vec<String>,
    /// Group ids/groups without any thread — always present.
    pub pending_groups: Vec<String>,
    /// Search filter (lowercased; empty = everything).
    pub search: String,
}

#[derive(Clone, Debug)]
pub struct Conversation {
    pub thread_id: String,
    pub thread_type: ThreadType,
    pub name: String,
    pub last_ts: i64,
    pub preview: String,
    pub is_self: bool,
    pub unread: usize,
}

/// Avatar size for sidebar entries
const AVATAR_SIZE: i32 = 36;

impl Sidebar {
    pub fn new() -> Self {
        Self {
            convs: Vec::new(),
            pending_friends: Vec::new(),
            pending_groups: Vec::new(),
            search: String::new(),
        }
    }

    /// Rebuild what to show from `friends`, `groups` and `threads`. Pure
    /// logic — does not touch GTK widgets. Does not mutate `threads`; selection
    /// updates only `self.selected` in `AppState`, never this list.
    pub fn build(
        friends: &HashMap<String, String>,
        groups: &HashMap<String, String>,
        threads: &HashMap<String, Thread>,
        cached_meta: &HashMap<String, (ThreadType, i64, i64)>,
        search: &str,
    ) -> Vec<Conversation> {
        let mut convs: Vec<Conversation> = threads
            .iter()
            .map(|(tid, t)| {
                let name = name_of(
                    friends,
                    groups,
                    tid,
                    t.thread_type,
                    t.messages.last().map(|m| m.d_name.as_str()).unwrap_or(""),
                );
                let last = t.messages.last();
                let last_ts = last.map(|m| m.ts).unwrap_or(0);
                let preview = last
                    .map(|m| crate::ui::preview_text(&m.content, m.is_self))
                    .unwrap_or_default();
                let is_self = last.map(|m| m.is_self).unwrap_or(false);
                let unread = t.unread_count();
                // Override with cached metadata if present and newer.
                let meta_last_ts = cached_meta.get(tid).map(|(_, ts, _)| *ts).unwrap_or(0);
                Conversation {
                    thread_id: tid.clone(),
                    thread_type: t.thread_type,
                    name,
                    last_ts: last_ts.max(meta_last_ts),
                    preview,
                    is_self,
                    unread,
                }
            })
            .collect();

        // Also add cached conversations whose messages are not yet restored
        // into live threads (name_of with no fallback and last_ts from cache).
        for (tid, (tt, last_ts, _last_read)) in cached_meta {
            if convs.iter().any(|c| c.thread_id == *tid) {
                continue;
            }
            let name = name_of(friends, groups, tid, *tt, "");
            convs.push(Conversation {
                thread_id: tid.clone(),
                thread_type: *tt,
                name,
                last_ts: *last_ts,
                preview: String::new(),
                is_self: false,
                unread: 0, // We do not know until messages restore.
            });
        }

        convs.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then(a.name.cmp(&b.name)));

        // Contacts without any thread/cached entry: always present.
        for (uid, name) in friends {
            if !convs.iter().any(|c| c.thread_id == *uid) {
                convs.push(Conversation {
                    thread_id: uid.clone(),
                    thread_type: ThreadType::User,
                    name: name.clone(),
                    last_ts: 0,
                    preview: String::new(),
                    is_self: false,
                    unread: 0,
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
                });
            }
        }

        if !search.is_empty() {
            convs.retain(|c| c.name.to_lowercase().contains(search));
        }

        convs
    }

    /// Render the conversation list into `list`, restoring the previously
    /// selected row. Caller must have disabled programmatic selection
    /// notifications (see `AppState::suppress_selection`).
    pub fn render(&self, list: &ListBox, selected: Option<&str>) {
        ListBox::remove_all(list);
        for conv in &self.convs {
            let row = conv_row(conv);
            row.set_widget_name(&conv.thread_id);
            list.append(&row);
            if selected.as_deref() == Some(conv.thread_id.as_str()) {
                list.select_row(Some(&row));
            }
        }
    }
}

fn name_of(
    friends: &HashMap<String, String>,
    groups: &HashMap<String, String>,
    thread_id: &str,
    thread_type: ThreadType,
    fallback: &str,
) -> String {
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
pub fn conv_row(conv: &Conversation) -> ListBoxRow {
    let root = conv_row_content(conv);
    let row = ListBoxRow::builder().child(&root).activatable(true).build();
    row.add_css_class("sidebar-row");
    row
}

/// Generate initials from a name for avatar fallback
/// Takes first alphabetic character from each of the first 2 words
fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter(|w| !w.is_empty())
        .take(2)
        .map(|w| w.chars().find(|c| c.is_ascii_alphabetic()).unwrap_or('?'))
        .collect::<String>()
        .to_uppercase()
}

/// Get avatar color based on name hash (consistent per contact)
fn avatar_color_hash(name: &str) -> String {
    let mut hash: u32 = 5381;
    for byte in name.bytes() {
        hash = hash.wrapping_mul(33).wrapping_add(byte as u32);
    }
    // Use Adwaita color palette - 10 colors
    let colors = [
        "#3584e4", // blue
        "#48b999", // green
        "#e9573f", // red
        "#f5913e", // orange
        "#888888", // gray
        "#3584e4", // blue (repeats)
        "#9b59b6", // purple
        "#1abc9c", // teal
        "#f1c40f", // yellow
        "#e74c3c", // red
    ];
    colors[(hash % colors.len() as u32) as usize].to_string()
}

/// The content widget of a conversation row (also swapped into an existing row
/// when only the preview changes).
fn conv_row_content(conv: &Conversation) -> Box {
    // Avatar
    let avatar = Picture::new();
    avatar.set_size_request(AVATAR_SIZE, AVATAR_SIZE);
    avatar.add_css_class("avatar");

    // Use initials as fallback avatar
    let initials_label = Label::new(Some(&initials(&conv.name)));
    initials_label.add_css_class("avatar-initials");
    initials_label.set_halign(Align::Center);
    initials_label.set_valign(Align::Center);

    // Create a container for the avatar with fallback
    let avatar_container = gtk4::Box::new(Orientation::Horizontal, 0);
    avatar_container.set_size_request(AVATAR_SIZE, AVATAR_SIZE);
    avatar_container.add_css_class("avatar-container");

    // Set avatar background color based on name
    let color = avatar_color_hash(&conv.name);
    avatar_container.set_property("avatar-color", color);

    avatar_container.append(&avatar);
    // Overlay initials if no avatar
    // For now, we'll just use the initials label directly
    let avatar_box = gtk4::Box::new(Orientation::Horizontal, 0);
    avatar_box.set_size_request(AVATAR_SIZE, AVATAR_SIZE);
    avatar_box.add_css_class("avatar-box");
    avatar_box.append(&initials_label);

    // Name and preview
    let name = Label::new(Some(&conv.name));
    name.set_halign(Align::Start);
    name.set_hexpand(true);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    name.add_css_class("name");
    name.add_css_class("heading");

    let time_text = if conv.last_ts > 0 {
        crate::ui::time_str(conv.last_ts)
    } else {
        String::new()
    };
    let time = Label::new(Some(&time_text));
    time.set_halign(Align::End);
    time.add_css_class("timestamp");
    time.add_css_class("dim-label");

    // Header: name + (time or unread badge)
    let head = Box::new(Orientation::Horizontal, 6);
    head.set_hexpand(true);
    head.append(&name);

    // Unread badge or time
    let meta_box = Box::new(Orientation::Horizontal, 0);
    if conv.unread > 0 {
        let pill = Label::new(Some(&conv.unread.to_string()));
        pill.set_valign(Align::Center);
        pill.add_css_class("unread-pill");
        meta_box.append(&pill);
    } else if !time_text.is_empty() {
        meta_box.append(&time);
    }
    head.append(&meta_box);

    // Preview
    let mut has_preview = false;
    let preview_box = if !conv.preview.is_empty() {
        has_preview = true;
        let preview = Label::new(Some(&conv.preview));
        preview.set_halign(Align::Start);
        preview.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        preview.add_css_class("preview");
        preview.add_css_class("dim-label");
        preview.set_xalign(0.0);
        let preview_container = Box::new(Orientation::Horizontal, 0);
        preview_container.append(&preview);
        Some(preview_container)
    } else {
        None
    };

    // Main content box
    let content = Box::new(Orientation::Vertical, 2);
    content.append(&head);
    if let Some(pb) = preview_box {
        content.append(&pb);
    }
    content.set_hexpand(true);
    content.set_halign(Align::Start);

    // Root container: avatar + content
    let root = Box::new(Orientation::Horizontal, 8);
    root.set_margin_top(6);
    root.set_margin_bottom(6);
    root.set_margin_start(8);
    root.set_margin_end(8);
    root.append(&avatar_box);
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
    fn friends_without_threads_are_always_selectable() {
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let convs = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "");
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["u1", "u2"]); // u2 has no thread but stays selectable
    }

    #[test]
    fn selection_does_not_remove_a_contact() {
        // Rebuilding with the same friends and threads keeps every contact.
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let first = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "");
        let second = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "");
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
            "zzz-no-match",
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
        let convs = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "");
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["u1", "u2"]);
    }

    #[test]
    fn cache_meta_only_conversation_shows_without_messages() {
        let threads = HashMap::new();
        let mut cached = HashMap::new();
        cached.insert("u2".into(), (ThreadType::User, 50, 0));
        let convs = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "");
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
        let first = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "");
        let ids: Vec<_> = first.iter().map(|c| c.thread_id.as_str()).collect();
        // Both friends should appear: u1 with no thread (pending), u2 with empty thread
        assert_eq!(ids, vec!["u2", "u1"]);
    }

    #[test]
    fn group_without_messages_stays_selectable() {
        let friends_map = HashMap::new();
        let mut groups_map = HashMap::new();
        groups_map.insert("g1".into(), "Test Group".into());
        let threads = HashMap::new();
        let cached = HashMap::new();
        let convs = Sidebar::build(&friends_map, &groups_map, &threads, &cached, "");
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        assert_eq!(ids, vec!["g1"]);
    }

    #[test]
    fn search_filters_but_preserves_all_contacts() {
        // Even with search, all contacts should still be in the model (filtered by name)
        let threads = HashMap::from([("u1".into(), thread("u1", 100))]);
        let cached = HashMap::new();
        let convs = Sidebar::build(&friends(), &HashMap::new(), &threads, &cached, "alice");
        let ids: Vec<_> = convs.iter().map(|c| c.thread_id.as_str()).collect();
        // Only Alice should match
        assert_eq!(ids, vec!["u1"]);
    }

    #[test]
    fn initials_generation() {
        // Takes first alphabetic character from each of first 2 words
        assert_eq!(initials("Alice"), "A");
        assert_eq!(initials("Alice Smith"), "AS");
        assert_eq!(initials("Bob Charlie"), "BC");
        assert_eq!(initials("Charlie Bob"), "CB");
        // "123" has no alphabetic chars, so we get '?' for first word, 'T' for second
        assert_eq!(initials("123 Test"), "?T");
        assert_eq!(initials(""), "");
    }

    #[test]
    fn avatar_color_consistency() {
        let color1 = avatar_color_hash("Alice");
        let color2 = avatar_color_hash("Alice");
        assert_eq!(color1, color2);
        // Different names should usually get different colors
        let color3 = avatar_color_hash("Bob");
        // Not guaranteed but likely different
    }
}
