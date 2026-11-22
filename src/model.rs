//! Message containers and the unified ingest path's pure half.
//!
//! One conversation's messages live in a [`Thread`]: sorted by timestamp,
//! deduplicated by message id (and client-side id where Zalo provides one),
//! merged from history pages, the realtime listener, locally sent echoes and
//! the SQLite cache. Pure data — no GTK, unit-testable without a display.

use std::collections::HashMap;
use std::collections::HashSet;

use zca_rust::{ThreadType, ZaloMessage};

use crate::history::ThreadHistory;

/// How far one of our own messages got: sent (no news), delivered to the
/// other party's device, or seen. Extras beyond Sent arrive as events; history
/// restores know only "was sent".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receipt {
    Sent,
    Delivered,
    Seen,
}

impl Receipt {
    pub fn from_code(code: u8) -> Self {
        match code {
            1 => Receipt::Delivered,
            2 => Receipt::Seen,
            _ => Receipt::Sent,
        }
    }
    pub fn code(self) -> u8 {
        match self {
            Receipt::Sent => 0,
            Receipt::Delivered => 1,
            Receipt::Seen => 2,
        }
    }
    /// Short marker shown after the timestamp of our own messages.
    pub fn marks(self) -> &'static str {
        match self {
            Receipt::Sent => "✓",
            Receipt::Delivered => "✓✓",
            Receipt::Seen => "✓✓",
        }
    }
}

/// One person's reaction on one message. The icon is zca-rs's `rIcon` code
/// ("" never occurs here: removals delete the entry instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionEntry {
    pub user_id: String,
    pub icon: String,
}

#[derive(Debug, Clone)]
pub struct MessageSummary {
    pub ts: i64,
    pub name: String,
    pub preview: String,
    pub is_self: bool,
}

/// One conversation's messages and history progress.
#[derive(Debug)]
pub struct Thread {
    pub thread_type: ThreadType,
    seen: HashSet<String>,
    /// Oldest message last.
    pub messages: Vec<ZaloMessage>,
    pub history: ThreadHistory,
    /// The SQLite cache for this conversation was loaded at least once.
    pub cache_loaded: bool,
    /// Messages up to this time were read (client-side unread tracking;
    /// zca-rs has no unread API). Unix ms.
    pub last_read_ts: i64,
    /// Receipt state of our own messages, by message id.
    receipts: HashMap<String, Receipt>,
    /// Reactions per message id (one entry per person).
    reactions: HashMap<String, Vec<ReactionEntry>>,
    pub summary: Option<MessageSummary>,
    pub unread_total: Option<usize>,
    saved: HashSet<String>,
}

impl Thread {
    pub fn new(thread_type: ThreadType) -> Self {
        Self {
            thread_type,
            seen: HashSet::new(),
            messages: Vec::new(),
            history: ThreadHistory::default(),
            cache_loaded: false,
            last_read_ts: 0,
            receipts: HashMap::new(),
            reactions: HashMap::new(),
            summary: None,
            unread_total: None,
            saved: HashSet::new(),
        }
    }

    /// Insert a message if it is new. Deduplication is by global id and, when
    /// present, the client-side id (the echo of a locally sent message often
    /// carries both, server and local ordering can differ for equal
    /// timestamps). Inserting is idempotent: history pages, listener events,
    /// local echoes and cached rows may all reference the same message.
    /// Returns true when the thread gained a message.
    pub fn insert(&mut self, m: ZaloMessage) -> bool {
        if m.msg_id.is_empty() {
            return false; // nothing stable to dedupe against; would corrupt the cache key
        }
        if !self.seen.insert(format!("id:{}", m.msg_id)) {
            return false;
        }
        if !m.cli_msg_id.is_empty() && !self.seen.insert(format!("cli:{}", m.cli_msg_id)) {
            // Keep the two key spaces consistent on rejection.
            self.seen.remove(&format!("id:{}", m.msg_id));
            return false;
        }
        // Keep ts ascending; equal timestamps keep arrival order (stable).
        let idx = self.messages.partition_point(|old| old.ts <= m.ts);
        let newer = self.summary.as_ref().is_none_or(|last| m.ts >= last.ts);
        if newer {
            if !m.is_self && m.ts > self.last_read_ts {
                if let Some(total) = &mut self.unread_total {
                    *total += 1;
                }
            }
            self.summary = Some(MessageSummary {
                ts: m.ts,
                name: m.d_name.clone(),
                is_self: m.is_self,
                preview: preview_text(&m.content, m.is_self)
                    .chars()
                    .take(160)
                    .collect(),
            });
        }
        if m.is_self {
            // Our own messages start at "sent" until receipts arrive.
            self.receipts
                .entry(m.msg_id.clone())
                .or_insert(Receipt::Sent);
        }
        self.messages.insert(idx, m);
        self.sync_oldest();
        true
    }

    /// Remove a message (recall / undo). True when it was present.
    pub fn remove(&mut self, msg_id: &str) -> bool {
        let removed = self
            .messages
            .iter()
            .find(|m| m.msg_id == msg_id)
            .map(|m| (m.cli_msg_id.clone(), m.ts, m.is_self));
        let before = self.messages.len();
        self.messages.retain(|m| m.msg_id != msg_id);
        if self.messages.len() == before {
            return false;
        }
        self.seen.remove(&format!("id:{msg_id}"));
        if let Some((cli_id, ts, is_self)) = removed {
            self.seen.remove(&format!("cli:{cli_id}"));
            self.saved.remove(msg_id);
            self.receipts.remove(msg_id);
            self.reactions.remove(msg_id);
            if !is_self && ts > self.last_read_ts {
                if let Some(unread) = &mut self.unread_total {
                    *unread = unread.saturating_sub(1);
                }
            }
            if self
                .summary
                .as_ref()
                .is_some_and(|summary| summary.ts == ts)
            {
                self.summary = self.messages.last().map(|m| MessageSummary {
                    ts: m.ts,
                    name: m.d_name.clone(),
                    preview: preview_text(&m.content, m.is_self)
                        .chars()
                        .take(160)
                        .collect(),
                    is_self: m.is_self,
                });
            }
        }
        self.sync_oldest();
        true
    }

    /// The oldest known message id, for history-position debugging and tests.
    #[cfg(test)]
    pub fn oldest_msg_id(&self) -> Option<&str> {
        self.messages.first().map(|m| m.msg_id.as_str())
    }

    // ---- unread tracking ----

    /// Messages the user has not seen yet (incoming, newer than the last-read
    /// cursor).
    pub fn unread_count(&self) -> usize {
        if let Some(total) = self.unread_total {
            return total;
        }
        self.messages
            .iter()
            .filter(|m| !m.is_self && m.ts > self.last_read_ts)
            .count()
    }

    /// Everything up to the newest message is now read. Returns the new
    /// last-read timestamp (0 when the thread has no messages).
    pub fn mark_read(&mut self) -> i64 {
        if let Some(summary) = &self.summary {
            self.last_read_ts = self.last_read_ts.max(summary.ts);
        }
        self.unread_total = Some(0);
        match self.messages.last() {
            Some(last) => {
                if last.ts > self.last_read_ts {
                    self.last_read_ts = last.ts;
                }
                self.last_read_ts
            }
            None => self.last_read_ts,
        }
    }

    // ---- receipts (our own messages) ----

    /// Upgrade the receipt state of one of our messages. Monotone:
    /// delivered never goes back to sent. Returns true when it changed.
    pub fn set_receipt(&mut self, msg_id: &str, receipt: Receipt) -> bool {
        let current = self.receipts.get(msg_id).copied().unwrap_or(Receipt::Sent);
        if (receipt as u8) <= (current as u8) {
            return false;
        }
        self.receipts.insert(msg_id.to_string(), receipt);
        true
    }

    /// The receipt state of a message (Sent when nothing was reported).
    pub fn receipt_of(&self, msg_id: &str) -> Receipt {
        self.receipts.get(msg_id).copied().unwrap_or(Receipt::Sent)
    }

    // ---- reactions ----

    /// Apply a reaction event: the person's reaction on the message is
    /// replaced by the icon, or removed when `icon` is None (the server
    /// replaces a person's older reaction with their newer one).
    /// Returns true when the message's set changed.
    pub fn apply_reaction(&mut self, msg_id: &str, user_id: &str, icon: Option<&str>) -> bool {
        let before = self.reactions.get(msg_id).cloned();
        let list = self.reactions.entry(msg_id.to_string()).or_default();
        list.retain(|r| r.user_id != user_id);
        if let Some(icon) = icon {
            list.push(ReactionEntry {
                user_id: user_id.to_string(),
                icon: icon.to_string(),
            });
        }
        if list.is_empty() {
            self.reactions.remove(msg_id);
        }
        self.reactions.get(msg_id) != before.as_ref()
    }

    /// The reactions of one message (may be empty).
    pub fn reactions_of(&self, msg_id: &str) -> &[ReactionEntry] {
        self.reactions.get(msg_id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Whether a message with this global id is in the thread.
    pub fn contains_msg(&self, msg_id: &str) -> bool {
        self.seen.contains(&format!("id:{msg_id}"))
    }

    /// Whether the message was sent by us.
    pub fn is_own(&self, msg_id: &str) -> bool {
        self.contains_msg(msg_id)
            && self
                .messages
                .iter()
                .any(|m| m.msg_id == msg_id && m.is_self)
    }

    /// Keep the per-conversation oldest-message cursor in step with the
    /// actual message list (covers cache merges and recalls too).
    fn sync_oldest(&mut self) {
        self.history.oldest_msg_id = self.messages.first().map(|m| m.msg_id.clone());
    }

    pub fn mark_saved(&mut self, msg_id: &str) {
        if self.contains_msg(msg_id) {
            self.saved.insert(msg_id.to_string());
        }
    }

    /// Evict only messages acknowledged by SQLite. Unsaved messages stay available.
    pub fn trim_saved(&mut self, limit: usize, keep_oldest: bool) -> bool {
        if self.messages.len() <= limit {
            return false;
        }
        let unread = self.unread_count();
        let mut remaining = self.messages.len() - limit;
        let mut remove = HashSet::new();
        let order: Box<dyn Iterator<Item = &ZaloMessage>> = if keep_oldest {
            Box::new(self.messages.iter().rev())
        } else {
            Box::new(self.messages.iter())
        };
        for message in order {
            if remaining == 0 {
                break;
            }
            if self.saved.contains(&message.msg_id) {
                remove.insert(message.msg_id.clone());
                remaining -= 1;
            }
        }
        if remove.is_empty() {
            return false;
        }
        self.messages.retain(|m| !remove.contains(&m.msg_id));
        self.saved.retain(|id| !remove.contains(id));
        self.receipts.retain(|id, _| !remove.contains(id));
        self.reactions.retain(|id, _| !remove.contains(id));
        self.seen.clear();
        for m in &self.messages {
            self.seen.insert(format!("id:{}", m.msg_id));
            if !m.cli_msg_id.is_empty() {
                self.seen.insert(format!("cli:{}", m.cli_msg_id));
            }
        }
        self.unread_total = Some(unread);
        self.cache_loaded = false;
        self.sync_oldest();
        true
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trimming_retains_unsaved_messages_summary_and_unread_count() {
        let mut thread = Thread::new(ThreadType::User);
        for i in 0..1000 {
            thread.insert(msg(&i.to_string(), i + 1, "hello"));
            if i != 0 {
                thread.mark_saved(&i.to_string());
            }
        }
        let unread = thread.unread_count();
        assert!(thread.trim_saved(20, false));
        assert_eq!(thread.messages.len(), 20);
        assert_eq!(thread.messages[0].msg_id, "0");
        assert_eq!(thread.summary.as_ref().unwrap().ts, 1000);
        assert_eq!(thread.unread_count(), unread);
        assert_eq!(thread.seen.len(), 40);
        assert!(thread.trim_saved(0, true));
        assert_eq!(thread.messages.len(), 1);
        assert_eq!(thread.mark_read(), 1000);
        assert_eq!(thread.unread_count(), 0);
    }

    fn msg(id: &str, ts: i64, text: &str) -> ZaloMessage {
        let raw = json!({
            "uidFrom": "friend1", "idTo": "me1", "msgId": id,
            "cliMsgId": format!("c{id}"), "ts": ts, "msgType": "webchat",
            "msg": { "content": text },
        });
        ZaloMessage::from_json(&raw, ThreadType::User, "me1").expect("test message decodes")
    }

    #[test]
    fn inserts_and_keeps_chronological_order() {
        let mut t = Thread::new(ThreadType::User);
        assert!(t.insert(msg("2", 200, "later")));
        assert!(t.insert(msg("1", 100, "earlier")));
        assert!(t.insert(msg("3", 300, "latest")));
        let ids: Vec<&str> = t.messages.iter().map(|m| m.msg_id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!(t.oldest_msg_id(), Some("1"));
    }

    #[test]
    fn out_of_order_events_settle_and_dedupe() {
        let mut t = Thread::new(ThreadType::User);
        let m = msg("5", 500, "x");
        assert!(t.insert(m.clone()));
        assert!(!t.insert(m.clone()), "same global id must not insert twice");
        assert!(t.insert(msg("4", 400, "y")));
        assert_eq!(t.messages.len(), 2);
    }

    #[test]
    fn overlapping_history_pages_merge_safely() {
        // Page 1: ids 30,25,20 (newest first). Page 2: ids 25,20,15.
        let mut t = Thread::new(ThreadType::User);
        for (id, ts) in [("30", 300), ("25", 250), ("20", 200)] {
            t.insert(msg(id, ts, "page"));
        }
        t.insert(msg("15", 150, "page2-oldest"));
        t.insert(msg("25", 250, "page2")); // overlap
        t.insert(msg("20", 200, "page2")); // overlap
        let ids: Vec<&str> = t.messages.iter().map(|m| m.msg_id.as_str()).collect();
        assert_eq!(ids, ["15", "20", "25", "30"]);
        assert_eq!(t.messages.len(), 4);
    }

    #[test]
    fn cli_msg_id_dedupes_local_echo_of_same_message() {
        let mut t = Thread::new(ThreadType::User);
        let m1 = msg("server1", 100, "hi");
        let mut m1 = m1;
        m1.cli_msg_id = "987654".into();
        let mut m2 = m1.clone();
        m2.msg_id = String::new(); // would be skipped anyway (empty id)
        assert!(t.insert(m1));
        assert!(!t.insert(m2));
        assert_eq!(t.messages.len(), 1);
    }

    #[test]
    fn empty_global_id_is_rejected() {
        let mut t = Thread::new(ThreadType::User);
        let mut m = msg("x", 100, "hi");
        m.msg_id = String::new();
        assert!(!t.insert(m));
        assert!(t.messages.is_empty());
    }

    #[test]
    fn undo_removes_and_keeps_oldest_in_sync() {
        let mut t = Thread::new(ThreadType::User);
        t.insert(msg("1", 100, "a"));
        t.insert(msg("2", 200, "b"));
        assert!(t.remove("1"));
        assert!(!t.remove("1"), "second undo is a no-op");
        assert_eq!(t.oldest_msg_id(), Some("2"));
        assert_eq!(t.messages.len(), 1);
    }

    fn own(id: &str, ts: i64) -> ZaloMessage {
        let raw = json!({
            "uidFrom": "me1", "idTo": "friend1", "msgId": id,
            "cliMsgId": format!("c{id}"), "ts": ts, "msgType": "webchat",
            "msg": { "content": "from me" },
        });
        ZaloMessage::from_json(&raw, ThreadType::User, "me1").expect("own test message decodes")
    }

    #[test]
    fn receipt_state_is_monotone() {
        let mut t = Thread::new(ThreadType::User);
        t.insert(own("10", 100));
        assert_eq!(t.receipt_of("10"), Receipt::Sent);
        assert_eq!(
            t.receipt_of("missing"),
            Receipt::Sent,
            "unknown messages report sent"
        );
        assert!(t.set_receipt("10", Receipt::Delivered));
        assert!(!t.set_receipt("10", Receipt::Sent), "never downgrade");
        assert!(
            !t.set_receipt("10", Receipt::Delivered),
            "unchanged reports false"
        );
        assert!(t.set_receipt("10", Receipt::Seen));
        assert_eq!(t.receipt_of("10"), Receipt::Seen);
    }

    #[test]
    fn reactions_add_replace_and_remove_per_person() {
        let mut t = Thread::new(ThreadType::User);
        assert!(t.apply_reaction("10", "u1", Some("/-heart")));
        assert!(t.apply_reaction("10", "u2", Some(":-h")));
        assert_eq!(t.reactions_of("10").len(), 2);
        // The same person's newer reaction replaces their older one.
        assert!(t.apply_reaction("10", "u1", Some(":>")));
        assert_eq!(
            t.reactions_of("10"),
            [
                ReactionEntry {
                    user_id: "u2".into(),
                    icon: ":-h".into()
                },
                ReactionEntry {
                    user_id: "u1".into(),
                    icon: ":>".into()
                },
            ]
        );
        // Removing the last person's reaction clears the message entirely.
        assert!(t.apply_reaction("10", "u1", None));
        assert_eq!(t.reactions_of("10").len(), 1);
        assert!(
            !t.apply_reaction("10", "u1", None),
            "removing an absent reaction is a no-op"
        );
        assert!(
            !t.apply_reaction("11", "u9", None),
            "removal on another message is a no-op"
        );
        assert!(t.apply_reaction("10", "u2", None));
        assert!(t.reactions_of("10").is_empty());
    }

    #[test]
    fn unread_counts_ignore_own_messages() {
        let mut t = Thread::new(ThreadType::User);
        t.insert(msg("1", 100, "a"));
        t.insert(own("2", 150));
        t.insert(msg("3", 200, "b"));
        assert_eq!(t.unread_count(), 2);
        assert_eq!(t.mark_read(), 200);
        assert_eq!(t.unread_count(), 0);
        t.insert(own("4", 250));
        assert_eq!(t.unread_count(), 0, "own messages are never unread");
    }

    #[test]
    fn mark_read_on_empty_thread_reports_zero() {
        let mut t = Thread::new(ThreadType::User);
        assert_eq!(t.mark_read(), 0);
        assert_eq!(t.unread_count(), 0);
    }
}
