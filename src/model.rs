//! Message containers and the unified ingest path's pure half.
//!
//! One conversation's messages live in a [`Thread`]: sorted by timestamp,
//! deduplicated by message id (and client-side id where Zalo provides one),
//! merged from history pages, the realtime listener, locally sent echoes and
//! the SQLite cache. Pure data — no GTK, unit-testable without a display.

use std::collections::HashSet;

use zca_rust::{ThreadType, ZaloMessage};

use crate::history::ThreadHistory;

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
}

impl Thread {
    pub fn new(thread_type: ThreadType) -> Self {
        Self {
            thread_type,
            seen: HashSet::new(),
            messages: Vec::new(),
            history: ThreadHistory::default(),
            cache_loaded: false,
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
        self.messages.insert(idx, m);
        self.sync_oldest();
        true
    }

    /// Remove a message (recall / undo). True when it was present.
    pub fn remove(&mut self, msg_id: &str) -> bool {
        let before = self.messages.len();
        self.messages.retain(|m| m.msg_id != msg_id);
        if self.messages.len() == before {
            return false;
        }
        self.seen.remove(&format!("id:{msg_id}"));
        self.sync_oldest();
        true
    }

    /// The oldest known message id, for history-position debugging and tests.
    #[cfg(test)]
    pub fn oldest_msg_id(&self) -> Option<&str> {
        self.messages.first().map(|m| m.msg_id.as_str())
    }

    /// Keep the per-conversation oldest-message cursor in step with the
    /// actual message list (covers cache merges and recalls too).
    fn sync_oldest(&mut self) {
        self.history.oldest_msg_id = self.messages.first().map(|m| m.msg_id.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
