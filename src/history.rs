//! Per-conversation history state.
//!
//! `zca-rs` history is global per [`ThreadType`]: one page answers with the
//! newest messages of *all* DMs (or groups) older than a cursor message id.
//! There is no per-conversation API, so per-conversation progress is tracked
//! here and the decision to keep paging is made from it. Pure logic — no GTK,
//! unit-testable without a display.

use zca_rust::ThreadType;

/// Global pages fetched per thread type, per run. zca-rs pages are global, so
/// this bounds the cost of paging even when several conversations are read.
pub const MAX_TYPE_PAGES: u32 = 24;
/// Consecutive global pages that contained no message of the conversation we
/// are paging for. Quiet pages mean other conversations are using up the page;
/// after this many we stop automatically (the user can scroll again later).
pub const MAX_QUIET_PAGES: u32 = 3;
/// Failed requests in a row before automatic paging stops for a conversation.
pub const MAX_FAILURES: u32 = 3;

/// Why a global page request was sent: the first request when a conversation
/// opens, or scroll-up pagination for older messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReqKind {
    Catchup,
    Initial,
    Older,
}

/// Reconnect paging uses its own cursor and budget, preserving scroll-up state.
#[derive(Debug, Clone)]
pub struct Catchup {
    initial_page: bool,
    pub since_ts: i64,
    pub newest_ts: i64,
    pub cursor: Option<String>,
    pub pages: u32,
    pub paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchupProgress {
    Continue,
    Complete,
    Paused,
}

impl Catchup {
    pub fn new(since_ts: i64) -> Self {
        Self {
            initial_page: false,
            since_ts,
            newest_ts: since_ts,
            cursor: None,
            pages: 0,
            paused: false,
        }
    }

    /// A new account establishes its first checkpoint from the newest page.
    pub fn initial() -> Self {
        Self {
            initial_page: true,
            ..Self::new(0)
        }
    }

    pub fn observe<'a>(
        &mut self,
        messages: impl IntoIterator<Item = (&'a str, i64)>,
    ) -> CatchupProgress {
        let mut oldest: Option<(&str, i64)> = None;
        for (id, ts) in messages {
            self.newest_ts = self.newest_ts.max(ts);
            if oldest.is_none_or(|(_, oldest_ts)| ts < oldest_ts) {
                oldest = Some((id, ts));
            }
        }
        self.pages += 1;
        let Some((id, ts)) = oldest else {
            return CatchupProgress::Complete;
        };
        let repeated = self.cursor.as_deref() == Some(id);
        self.cursor = Some(id.to_string());
        // Continue through equal timestamps so overlapping pages cannot hide messages.
        if self.initial_page || ts < self.since_ts {
            return CatchupProgress::Complete;
        }
        if repeated || self.pages >= MAX_TYPE_PAGES {
            self.paused = true;
            CatchupProgress::Paused
        } else {
            CatchupProgress::Continue
        }
    }
}

/// Per-conversation history progress. Cursors and flags only; messages live in
/// the thread itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadHistory {
    /// Oldest message id known for this conversation (cache or history).
    pub oldest_msg_id: Option<String>,
    /// Pages received that contained at least one message of this conversation.
    pub pages: u32,
    /// Consecutive pages without a message of this conversation.
    pub quiet_pages: u32,
    /// Failed requests in a row.
    pub failures: u32,
}

/// Whether a history page may be requested on behalf of a conversation now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Send the (global) page request.
    Request,
    /// Do nothing: waiting on an identical request, out of budget, exhausted
    /// or too many consecutive failures / empty pages. Never ambiguous.
    Wait,
}

/// All inputs the paging decision depends on. Constructed by the caller so the
/// decision stays a pure function.
#[derive(Debug, Clone, Copy)]
pub struct Paging<'a> {
    /// Global pages already fetched for the thread type.
    pub type_pages: u32,
    /// The thread type has no older messages at all.
    pub type_exhausted: bool,
    /// The conversation a currently in-flight page was requested for, if any.
    pub type_inflight_for: Option<&'a str>,
    /// Global pages allowed per thread type per run.
    pub max_type_pages: u32,
    /// Quiet pages allowed before automatic paging stops.
    pub max_quiet_pages: u32,
    /// Failed requests allowed in a row before paging stops.
    pub max_failures: u32,
}

impl<'a> Paging<'a> {
    pub fn new(type_pages: u32, type_exhausted: bool, type_inflight_for: Option<&'a str>) -> Self {
        Self {
            type_pages,
            type_exhausted,
            type_inflight_for,
            max_type_pages: MAX_TYPE_PAGES,
            max_quiet_pages: MAX_QUIET_PAGES,
            max_failures: MAX_FAILURES,
        }
    }

    /// Decide whether a page may be requested on behalf of `thread_id`.
    pub fn decide(&self, thread_id: &str, thread: &ThreadHistory) -> Decision {
        if self.type_inflight_for.is_some() {
            return Decision::Wait; // one global request per type at a time
        }
        if self.type_exhausted {
            return Decision::Wait;
        }
        if self.type_pages >= self.max_type_pages {
            return Decision::Wait;
        }
        if thread.quiet_pages >= self.max_quiet_pages {
            return Decision::Wait;
        }
        if thread.failures >= self.max_failures {
            return Decision::Wait;
        }
        let _ = thread_id;
        Decision::Request
    }
}

impl ThreadHistory {
    /// A page answered. `had_thread_msgs` is true when the page contained at
    /// least one message of this conversation; `oldest` is the conversation's
    /// oldest known message id after merging the page.
    pub fn finish_page(&mut self, had_thread_msgs: bool, oldest: Option<String>) {
        // A page arriving proves the connection and API work again.
        self.failures = 0;
        if had_thread_msgs {
            self.pages += 1;
            self.quiet_pages = 0;
        } else {
            self.quiet_pages += 1;
        }
        if let Some(oldest) = oldest {
            self.oldest_msg_id = Some(oldest);
        }
    }

    /// The request failed. Cursors and budgets stay intact so a later request
    /// retries the same position.
    pub fn finish_failure(&mut self) {
        self.quiet_pages = 0;
        self.failures += 1;
    }

    /// A new automatic paging run for this conversation (selection change):
    /// quiet pages and failures may be retried.
    pub fn reset_retries(&mut self) {
        self.quiet_pages = 0;
        self.failures = 0;
    }
}

/// Per-thread-type paging bookkeeping owned by the application state.
#[derive(Debug, Default, Clone)]
pub struct TypeHistory {
    /// Global pages fetched for this type, per run.
    pub pages: u32,
    /// A page came back completely empty: no older messages exist for anyone.
    pub exhausted: bool,
    /// The conversation the in-flight page was requested for.
    pub inflight_for: Option<String>,
    /// Why the in-flight page was requested (open vs. scroll-up).
    pub inflight_kind: Option<ReqKind>,
}

/// Paging bookkeeping for both thread types.
#[derive(Debug, Default, Clone)]
pub struct HistoryStore {
    pub user: TypeHistory,
    pub group: TypeHistory,
}

impl HistoryStore {
    pub fn type_state(&self, tt: ThreadType) -> &TypeHistory {
        match tt {
            ThreadType::User => &self.user,
            ThreadType::Group => &self.group,
        }
    }
    fn type_state_mut(&mut self, tt: ThreadType) -> &mut TypeHistory {
        match tt {
            ThreadType::User => &mut self.user,
            ThreadType::Group => &mut self.group,
        }
    }

    /// Whether a page may be requested for `thread_id` (of type `tt`).
    pub fn decide(&self, thread_id: &str, tt: ThreadType, thread: &ThreadHistory) -> Decision {
        let ty = self.type_state(tt);
        let paging = Paging::new(ty.pages, ty.exhausted, ty.inflight_for.as_deref());
        paging.decide(thread_id, thread)
    }

    /// Mark a page request as sent on behalf of `thread_id`.
    pub fn begin(&mut self, tt: ThreadType, thread_id: &str, kind: ReqKind) {
        let ty = self.type_state_mut(tt);
        debug_assert!(
            ty.inflight_for.is_none(),
            "one global history request per type at a time"
        );
        ty.inflight_for = Some(thread_id.to_string());
        ty.inflight_kind = Some(kind);
    }

    /// Resolve the in-flight request after its page arrived. `page_is_empty`
    /// is true when the global page contained no messages at all — no older
    /// messages of this kind exist. A page that has messages but none of a
    /// particular conversation does NOT exhaust that conversation.
    pub fn finish_page(&mut self, tt: ThreadType, page_is_empty: bool) {
        let ty = self.type_state_mut(tt);
        ty.pages += 1;
        if page_is_empty {
            ty.exhausted = true;
        }
        ty.inflight_for = None;
        ty.inflight_kind = None;
    }

    /// Resolve the in-flight request after it failed; the requesting
    /// conversation records the failure (cursors stay intact).
    pub fn finish_failure(&mut self, tt: ThreadType) {
        self.type_state_mut(tt).inflight_for = None;
        self.type_state_mut(tt).inflight_kind = None;
    }

    /// Drop every in-flight marker (listener lost; nothing will answer).
    pub fn reset_inflight(&mut self) {
        self.user.inflight_for = None;
        self.user.inflight_kind = None;
        self.group.inflight_for = None;
        self.group.inflight_kind = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catchup_covers_equal_timestamps_and_pauses_without_completing_the_gap() {
        let mut recovery = Catchup::new(100);
        assert_eq!(
            recovery.observe([("new", 300), ("boundary-a", 100)]),
            CatchupProgress::Continue
        );
        assert_eq!(
            recovery.observe([("boundary-b", 100)]),
            CatchupProgress::Continue
        );
        assert_eq!(recovery.observe([("older", 99)]), CatchupProgress::Complete);
        assert_eq!(recovery.newest_ts, 300);
        let mut recovery = Catchup::new(100);
        for page in 0..MAX_TYPE_PAGES {
            let id = format!("page-{page}");
            let progress = recovery.observe([(id.as_str(), 300)]);
            assert_eq!(
                progress,
                if page + 1 == MAX_TYPE_PAGES {
                    CatchupProgress::Paused
                } else {
                    CatchupProgress::Continue
                }
            );
        }
        assert_eq!(recovery.since_ts, 100);
        assert!(recovery.paused);
        recovery.pages = 0;
        recovery.paused = false;
        assert_eq!(recovery.observe([("older", 99)]), CatchupProgress::Complete);
    }

    #[test]
    fn repeated_catchup_cursor_pauses_and_empty_history_completes() {
        let mut recovery = Catchup::new(0);
        assert_eq!(recovery.observe([("same", 100)]), CatchupProgress::Continue);
        assert_eq!(recovery.observe([("same", 100)]), CatchupProgress::Paused);
        assert_eq!(Catchup::new(0).observe([]), CatchupProgress::Complete);
    }

    #[test]
    fn first_page_requested_and_resolved() {
        let mut store = HistoryStore::default();
        let mut thread = ThreadHistory::default();
        assert_eq!(
            store.decide("t1", ThreadType::User, &thread),
            Decision::Request
        );

        store.begin(ThreadType::User, "t1", ReqKind::Initial);
        // A second request must wait while one is in flight.
        assert_eq!(
            store.decide("t1", ThreadType::User, &thread),
            Decision::Wait
        );

        store.finish_page(ThreadType::User, false);
        thread.finish_page(true, Some("m10".to_string()));
        assert_eq!(thread.pages, 1);
        assert_eq!(thread.quiet_pages, 0);
        assert_eq!(thread.oldest_msg_id.as_deref(), Some("m10"));
        assert_eq!(
            store.decide("t1", ThreadType::User, &thread),
            Decision::Request
        );
    }

    #[test]
    fn failed_requests_allow_retry_and_do_not_corrupt_state() {
        let mut store = HistoryStore::default();
        let mut thread = ThreadHistory::default();
        store.begin(ThreadType::Group, "g1", ReqKind::Initial);
        store.finish_failure(ThreadType::Group);
        thread.finish_failure();
        // Cursor would be untouched by the caller; retry is allowed at once
        // (a failure is not a quiet page: retrying cannot infinite-loop
        // because failures cap out after MAX_FAILURES tries).
        assert_eq!(
            store.decide("g1", ThreadType::Group, &thread),
            Decision::Request
        );

        for _ in 0..MAX_FAILURES {
            store.begin(ThreadType::Group, "g1", ReqKind::Initial);
            store.finish_failure(ThreadType::Group);
            thread.finish_failure();
        }
        assert_eq!(
            store.decide("g1", ThreadType::Group, &thread),
            Decision::Wait
        );
        thread.reset_retries();
        assert_eq!(
            store.decide("g1", ThreadType::Group, &thread),
            Decision::Request
        );
    }

    #[test]
    fn empty_page_exhausts_type_but_absence_does_not_exhaust_conversation() {
        let mut store = HistoryStore::default();
        let thread = ThreadHistory::default();
        store.begin(ThreadType::User, "a", ReqKind::Initial);
        store.finish_page(ThreadType::User, true); // empty page: nobody got messages
        assert!(store.user.exhausted);
        assert_eq!(store.decide("b", ThreadType::User, &thread), Decision::Wait);

        // A page that HAS messages but none of "c" is not exhaustion.
        let mut store2 = HistoryStore::default();
        store2.begin(ThreadType::User, "a", ReqKind::Initial);
        store2.finish_page(ThreadType::User, false);
        assert!(!store2.user.exhausted);
        assert_eq!(
            store2.decide("c", ThreadType::User, &thread),
            Decision::Request
        );
    }

    #[test]
    fn quiet_pages_stop_automatic_paging() {
        let mut store = HistoryStore::default();
        let mut thread = ThreadHistory::default();
        for _ in 0..MAX_QUIET_PAGES {
            store.begin(ThreadType::User, "a", ReqKind::Initial);
            store.finish_page(ThreadType::User, false); // messages, but for others
            thread.finish_page(false, None);
        }
        assert_eq!(thread.quiet_pages, MAX_QUIET_PAGES);
        assert_eq!(store.decide("a", ThreadType::User, &thread), Decision::Wait);
    }

    #[test]
    fn global_page_budget_bounds_total_requests() {
        let mut store = HistoryStore::default();
        let thread = ThreadHistory::default();
        while store.decide("a", ThreadType::Group, &thread) == Decision::Request {
            store.begin(ThreadType::Group, "a", ReqKind::Initial);
            store.finish_page(ThreadType::Group, false);
        }
        assert_eq!(store.user.pages, 0);
        assert_eq!(store.group.pages, MAX_TYPE_PAGES);
        assert_eq!(
            store.decide("a", ThreadType::Group, &thread),
            Decision::Wait
        );
        // Different type still has its own budget.
        assert_eq!(
            store.decide("a", ThreadType::User, &thread),
            Decision::Request
        );
    }

    #[test]
    fn switch_conversation_during_active_request_waits_then_recovers() {
        let mut store = HistoryStore::default();
        let mut a = ThreadHistory::default();
        let mut b = ThreadHistory::default();

        store.begin(ThreadType::User, "a", ReqKind::Initial);
        // User switches to b while a's page is on the wire.
        assert_eq!(store.decide("b", ThreadType::User, &b), Decision::Wait);

        store.finish_page(ThreadType::User, false); // page had messages, none for a
        a.finish_page(false, None);
        assert_eq!(a.quiet_pages, 1);
        // Now b can be served.
        assert_eq!(store.decide("b", ThreadType::User, &b), Decision::Request);
        store.begin(ThreadType::User, "b", ReqKind::Older);
        assert_eq!(store.user.inflight_for.as_deref(), Some("b"));
        assert_eq!(store.user.inflight_kind, Some(ReqKind::Older));
        store.finish_page(ThreadType::User, false);
        b.finish_page(true, Some("old".to_string()));
        assert_eq!(b.pages, 1);
        assert_eq!(b.oldest_msg_id.as_deref(), Some("old"));
        assert_eq!(
            store.user.inflight_kind, None,
            "kind clears with the request"
        );
    }

    #[test]
    fn inflight_kind_distinguishes_initial_sync_from_scroll_up() {
        let mut store = HistoryStore::default();
        let thread = ThreadHistory::default();
        store.begin(ThreadType::User, "u1", ReqKind::Initial);
        assert_eq!(store.user.inflight_kind, Some(ReqKind::Initial));
        store.finish_page(ThreadType::User, false);
        store.begin(ThreadType::User, "u1", ReqKind::Older);
        assert_eq!(store.user.inflight_kind, Some(ReqKind::Older));
        store.finish_failure(ThreadType::User);
        assert_eq!(store.user.inflight_kind, None);
        let _ = thread;
    }
}
