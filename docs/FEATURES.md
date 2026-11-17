# ZaloGTK — features and limitations

Implementation details and the current feature/limitation list. The
[README](../README.md) stays short; this file carries the details.

## Implemented today

### Login and session

- QR-code login: the code is shown in the app window; status updates as the phone
  scans and confirms. An expired code is regenerated automatically.
- Saved-cookie login: session cookies are stored in
  `$XDG_DATA_HOME/zalogtk/credentials.json` (falls back to
  `~/.local/share/zalogtk/`), written mode 0600 by zca-rs. Refreshed cookies are
  saved on every successful login.
- An expired saved session falls back to the QR flow with a clear message.

### Conversation sidebar

- Recent chats (from history), friends and groups; sorted by most recent activity.
- Single-click selection; double click and Enter also work.
- Rows are updated in place when a preview changes; only a reorder triggers a
  full list rebuild.

### Message history

- zca-rs history is global per thread type (one request returns the newest
  messages of all DMs, or all groups, older than a cursor). ZaloGTK keeps
  independent per-conversation history state on top of that: own oldest-message
  cursor, page counters, quiet-page counter (global pages that contained none of
  this conversation's messages) and consecutive-failure counter.
- A conversation is never considered exhausted because it was absent from a
  global page; only a completely empty page ends paging for the whole type.
- Automatic paging on open is capped (3 pages); deeper history loads on scroll-up,
  bounded by a global budget of 24 pages per thread type per run.
- Failed requests never corrupt cursors or budgets; automatic retry stops after 3
  consecutive failures and resumes when the conversation is selected again.
- Messages are deduplicated by global message id and client-side message id, so
  overlapping history pages, listener echoes, locally sent echoes and cached rows
  can all merge safely. Ordering is chronological, stable for equal timestamps.

### Scroll-up loading

- When the message view reaches the top (≤ 30 px), older history is requested
  asynchronously. Duplicate parallel requests are impossible (one global request
  per thread type at a time), quiet pages stop the run after 3 empty answers, and
  the scroll position is preserved across the prepend (the viewport keeps showing
  the messages you were reading).

### Local SQLite cache

- `$XDG_DATA_HOME/zalogtk/messages.db` (system SQLite via rusqlite, WAL mode).
- Schema version is tracked with `PRAGMA user_version`; migrations run in order
  on open, and a database from a newer build is never downgraded.
- Conversations and messages are stored with stable ids, sender, thread,
  timestamps, direction and the raw Zalo JSON (so messages restore losslessly
  through zca-rs's own decoder), indexed by `(thread_id, ts)`.
- Writes are idempotent (`INSERT OR IGNORE`, primary-keyed) and batched in
  transactions. All SQL runs on blocking threads; the GTK main loop never waits
  for the disk.
- The cache is a cache: the Zalo server stays the source of truth; on disk read
  or write failure the app keeps working from memory and reports the problem in
  the status bar.

### Startup restoration

- Cached conversations appear in the sidebar immediately at startup.
- Selecting a conversation shows its cached messages instantly, then newer
  history arrives from the server without a visible rebuild; duplicates merge.
- Loading (cache restore or a possible history page pending) is shown as a
  spinner; "No messages yet" only appears once nothing more can arrive.

### Realtime synchronization

- One zca-rs listener for the whole session (never two). Incoming DM and group
  messages go through the same ingest path as history pages, local sends and
  cache restores, so everything dedupes.
- Reconnection is bounded exponential backoff per connection (2 s, 4 s, … capped
  at 60 s, 8 attempts). When the budget runs out, one fresh connection opens
  after a 30 s cooldown, which re-arms the budget.
- Recalled (undone) messages disappear from the thread and from the cache.
- Sent messages appear immediately when the server accepts them (echo dedupes);
  without a server-assigned id they appear when the echo arrives.
- The listener and its reconnect loop stop cleanly on application shutdown
  (watch channel), including during logout of an expired session.

## Architecture

- `zca-rs` — Zalo protocol and API integration (login, send, history, listener).
- `src/history.rs` — pure per-conversation/per-type paging state machine.
- `src/model.rs` — pure message container: dedup, merge, ordering, recall.
- `src/db.rs` — the SQLite cache (schema, migrations, idempotent writes).
- `src/tasks.rs` — tokio-side work: login flows, listener supervisor, contacts,
  image downloads.
- `src/ui/` — GTK4 rendering and interaction; UI objects are only touched on the
  main loop (tokio → GTK bridge over a futures channel).
- `src/store.rs` — data-directory paths.

## Testing

Unit tests (no display needed) cover: chronological insert, out-of-order events,
overlapping history pages, id-based and client-id-based deduplication, undo,
per-conversation paging decisions (budget, exhaustion, failures, quiet pages,
switching conversations during an in-flight request), reconnect policy bounds,
SQLite round trips, idempotent writes, batch overlap, limits, thread isolation,
cache deletion, migration reruns and never downgrading a newer database.

## Known limitations

- zca-rs has no per-conversation history API, so "load older messages of this
  conversation" spends global per-kind pages; conversations mostly inactive
  relative to other chats may need several scroll-ups to reach far back.
- Attachments render as descriptions; photos/stickers/GIFs load their preview
  images, videos/audio/files are placeholders.
- Message reactions, seen/delivery receipts and mentions are not rendered yet.
- No way to create new chats or groups from the app yet.
- Group member information, typing indicators and unread counters are not shown.
- The engine is driven by community reverse-engineering of the Zalo Web protocol
  and may stop working when Zalo changes it.
