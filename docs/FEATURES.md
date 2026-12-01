# ZaloGTK — features and limitations

Implementation details and the current feature/limitation list. The
[README](../README.md) stays short; this file carries the details.

See [Contacts and synchronization](CONTACTS_AND_SYNC.md) for the contact GET
fix, profile-picture cache, history checkpoints, reconnect catch-up, and offline
browsing behavior and verification limits.

## Implemented today

### Login and session

- QR-code login: the code is shown in the app window; status updates as the phone
  scans and confirms. An expired code is regenerated automatically.
- Persistent login via the OS keyring: the session cookies are stored in the
  Secret Service (`org.freedesktop.secrets` — GNOME Keyring, KWallet) on Linux,
  the Windows Credential Manager on Windows and the Apple Keychain on macOS
  (via the `keyring` crate). All keyring work runs on blocking threads, never
  on the GTK main loop.
- No keyring daemon (minimal/headless installs)? The session falls back to the
  previous mode-0600 file (`$XDG_DATA_HOME/zalogtk/credentials.json`); a file
  session migrates into the keyring automatically at the next successful login,
  and the plain file is deleted once the keyring holds the secret.
- An expired saved session is removed from both stores and falls back to the QR
  flow with a clear message.

### Conversation sidebar

- Recent chats (from history), friends and groups; sorted by most recent activity.
- Single-click selection; double click and Enter also work.
- Rows are updated in place when a preview changes; only a reorder triggers a
  full list rebuild.
- Unread counters: incoming messages newer than the last-read cursor count up a
  pill on the row; selecting the conversation marks it read (both in memory and
  in the cache). Own messages never count.
- Sidebar search: the search field filters conversations by name as you type.

### Conversation view

- Delivery receipts on own messages (sent `✓`, delivered `✓✓`, seen `✓✓`),
  driven by the listener's `delivered`/`seen` events, kept monotone (never back
  to sent) and persisted.
- Reactions: right-click a message to react (the six Zalo panel icons plus
  "Remove"). The server echo updates the state, so nothing is applied
  optimistically. Reactions render as emoji pills with a per-icon count and are
  persisted per message.
- Attachments: photos, stickers and GIFs show their preview image; videos,
  voice messages and files get a "Save" button that downloads them to
  `~/Downloads` (or `$XDG_DOWNLOAD_DIR` / `./downloads`), with collision-safe
  file naming and button feedback while the download runs.

### Bounded conversation windows

- At most 200 message rows are rendered. Paging reuses rows shared by the old
  and new windows and anchors scrolling to a retained row.
- Up to 600 saved messages are retained for the active conversation, 20 per
  inactive conversation, with a 2,000-message aggregate budget. Only messages
  acknowledged by SQLite may be evicted; cache failures retain unsaved data.
- Sidebar previews, last activity and unread totals survive eviction. Selecting
  a previously trimmed conversation restores its recent window from disk.
- **Older**, **Newer** and **Latest** browse the saved history, and scrolling to
  the top moves through older windows before requesting server history.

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

- `$XDG_DATA_HOME/zalogtk/accounts/<SHA-256-of-account-UID>/messages.db`
  (system SQLite via rusqlite, WAL mode). Contact snapshots are stored beside
  each account's database. The legacy cache is copied with SQLite to the
  account named in its saved contact metadata; the original remains on disk.
- Schema version 7 adds a SQLite FTS5 index of displayed message content.
  Migration backfills old caches in bounded batches; inserts, repairs and recalls
  update the index within the same transaction.
- Schema version is tracked with `PRAGMA user_version`; migrations run in order
  on open, and a database from a newer build is never downgraded.
- Conversations and messages are stored with stable ids, sender, thread,
  timestamps, direction, delivery receipt, reaction set and the raw Zalo JSON
  (so messages restore losslessly through zca-rs's own decoder), indexed by
  `(thread_id, ts)`. The read cursor and the last activity time are stored per
  conversation.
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
- Each connection recovers recent history from the newest page to its last
  completed checkpoint. Recovery preserves the older-history cursor and has
  its own 24-page budget per thread type. A paused or failed recovery offers
  Retry; incomplete recovery never advances the saved checkpoint.
- Recalled (undone) messages disappear from the thread and from the cache.
- Sent messages appear immediately when the server accepts them (echo dedupes);
  without a server-assigned id they appear when the echo arrives.
- The listener and its reconnect loop stop cleanly on application shutdown
  (watch channel), including during logout of an expired session.

### Interactive features & message actions

- **Right-click message menu**:
  - Reaction picker (6 panel icons ❤️, 👍, 😆, 😮, 😭, 😡).
  - **Reply ("Trả lời")**: Quotes the selected message with an in-composer preview banner; sending uses `client.send_quote()`.
  - **Recall ("Thu hồi")**: On own messages, instantly sends an undo request (`client.undo()`) and recalls the message.
  - **Copy text ("Sao chép")**: Copies text directly to the system clipboard.
- **Attachment sending**: File chooser dialog attached to the composer paperclip button, uploading photos or files via `client.send_attachment()`.
- **Sticker drawer & search**: Smiley button opens a picker with debounced keyword
  search (`client.search_stickers()`), cancellation and stale-result rejection,
  loading / empty / error states and Retry. Blank queries show up to 24 recently
  sent stickers from the current account; they do not call the API with an empty
  keyword. Static previews avoid showing whole sprite sheets. Sending uses
  `client.send_sticker()` and only accepted sends enter the recent list.
- **Animated stickers in chats**: Sent and received stickers play animated
  WebP/APNG files and PNG sprite strips as individual frames. Frame timing is
  preserved for animated files; older sprite strips play at 10 frames per
  second. Animation decoding and caching are bounded, and failed animation
  downloads fall back to the sticker's still image.
- **My Cloud (Cloud của tôi)**: Zalo's personal chat for notes and cross-device
  file storage appears as `My Cloud` among the account's existing conversations
  or contacts.
- **New Chat / New Group**: The sidebar `+` button opens a dialog with two pages:
  - *New Chat* looks up a Zalo user by phone number (`client.find_user()`), then can open a direct chat immediately or send a friend request (`client.send_friend_request()`).
  - *New Group* uses the friend list loaded with `get_all_friends` (`client.friends()`), lets the user select members and an optional name/avatar, and creates the group with `client.create_group()`.
  - Newly created direct chats and groups are persisted as empty conversation rows in SQLite and opened immediately.
- **Image Lightbox**: Clicking any photo in a conversation opens a focused viewer window with full zoom and inspection. If the full-size photo cannot be fetched (offline, expired URL), the viewer opens the conversation's cached preview instead of failing.

### Desktop notifications, mute and pin

- Incoming messages surface in the desktop notification center (`gio::Notification`),
  with the conversation name and a preview as body. A notification for the same
  conversation replaces the previous one, so a busy chat does not flood the list.
- Clicking a notification opens that conversation (`app.open-thread` carries the
  thread id); its pending notification is withdrawn once read.
- Notifications are skipped when the conversation is open and the window is
  focused, and never fire for own messages or muted conversations.
- Realtime notifications use SQLite's duplicate check, so replayed messages
  remain quiet after their in-memory rows have been evicted. Cache write failures
  keep incoming notifications available alongside unsaved messages.
- Closing the window keeps ZaloGTK running in the background (notifications keep
  arriving); the menu's *Quit* or `Ctrl+Q` exits completely.
- Right-click a conversation row to **Pin** (kept at the top of the sidebar) or
  **Mute** (no notifications). Both are local-only flags persisted in the SQLite
  cache (schema v6) and shown as small icons on the row.

## Message actions

- **Forward…**: the right-click menu forwards text messages into any other
  conversation (a searchable picker lists them). The Zalo Web forward endpoint
  carries text only; other message types report that they cannot be forwarded.
- **Mentions**: incoming `@mentions` (including `@All`) render bold; messages
  that mention the current user get a highlighted border. Out-of-range or
  overlapping mention spans stay plain text.
- **In-app playback**: voice messages and videos have a *Play* button next to
  *Save*. The media downloads once into a per-message temp file (reused across
  plays) and opens in a GStreamer player window — no external player.
- **Emoji picker**: a small static grid inserts emoji into the composer at the
  cursor.

## In-conversation search

- The loupe button or `Ctrl+Shift+F` searches the entire saved conversation,
  including messages outside the loaded window. FTS5 indexes displayed text,
  media labels, file names, links and quotes. Searches are case-insensitive,
  fold Vietnamese accents, and match a prefix on the last word.
- Up to 100 newest matches appear with sender, timestamp and excerpt. Selecting
  a result closes search and restores a bounded surrounding message window,
  highlighting the selected message. `Esc` clears and closes the results.
- Search runs outside the GTK thread. Changing queries, accounts or conversations
  invalidates prior results. Unsaved messages enter the index after SQLite commits.

## Group info and logout

- The info button on a group conversation opens a member list dialog with names
  resolved through the group info / member endpoints.
- *Log out* in the primary menu stops the listener, clears the stored session
  (keyring and file) and returns to the QR login window.

## GNOME / libadwaita interface

- `AdwApplication` (`io.github.zalogtk`) with `AdwApplicationWindow`,
  `AdwHeaderBar` and `AdwToolbarView` on both the login and the main window.
- Adaptive layout: an `AdwNavigationSplitView` holds the conversation sidebar
  and the chat; an `AdwBreakpoint` (`max-width: 720px`) collapses the sidebar
  on narrow windows, with a back button to return to the list. No web-style
  media queries — adaptation is native.
- `AdwAvatar` for contacts/groups, `AdwWindowTitle` in the chat header,
  `AdwToastOverlay` for notices and errors, `AdwStatusPage` for the empty
  conversation state, `AdwClamp` keeps the message column readable on wide
  monitors.
- About (`AdwAboutDialog`), Preferences (`AdwPreferencesDialog`: light/dark
  override via `AdwStyleManager`, cache/attachment locations) and Keyboard
  Shortcuts (`AdwShortcutsDialog`) dialogs, plus a header-bar menu.
- The stylesheet (`data/ui.css`, embedded at compile time) uses only
  GTK4-supported CSS: colors, borders, radii, padding, margins, font weight.
  Sizing, ellipsization and alignment are set through widget APIs
  (`set_size_request`, Pango `EllipsizeMode`, `halign`/`valign`,
  `Overflow::Hidden` for rounded image corners). A unit test parses the
  stylesheet with a `CssProvider` and fails on any parser warning.
- Light/dark follow the GNOME setting (`AdwStyleManager`); accent colors come
  from the `@accent_*` semantic tokens, so the system accent is respected.

### Clipboard and drag-and-drop attachments

- `Ctrl+V` in the composer is handled by a global-scope `ShortcutController`.
  The entry's `paste-clipboard` signal also covers Paste from the context
  menu. When the clipboard advertises an image mime type (PNG/JPEG/WebP), the
  image is read asynchronously via `gdk::Clipboard::read_future` in 1 MiB
  chunks with a 32 MiB cap — the GTK main thread never blocks and no
  temporary files are written.
- Files copied in a file manager are detected through GDK's `FileList` type
  and passed through the same pending-attachment pipeline. A copied browser
  link (`text/uri-list`) remains ordinary text and is never attached.
- Files and screenshot textures can be dropped anywhere on the main window.
  File metadata is queried before reading, so a file over the 256 MiB local
  cap is rejected without buffering it; the stream is also capped while it
  is read in case the file grows after the metadata check.
- The raw bytes go to the UI event loop, are decoded once into a
  `gdk::Texture` for the preview, and are kept in a `PendingList` (max 10
  items) until sent or removed.
- Pending attachments render as a thumbnail strip above the composer: images
  use a 72×72 cover-fit preview, while generic files use a MIME-type icon.
  Each item has a remove button, a spinner while uploading and a red frame
  with the error on failure. Failed items stay pending and are retried on the
  next Send.
- Sending uploads each pending image from memory via
  `zca_rust::Upload::bytes` + `client.send_attachment()` — the same pipeline
  as picked files, honoring the server's share limits.
- Text compatibility: when the clipboard has no image or file-list payload
  (or the composer is not focused), the shortcut returns
  `Propagation::Proceed` and the entry's normal text paste runs; binary data
  never reaches the text entry.
- Multiple sequential pastes accumulate up to the cap; each can be removed
  individually before sending.

### Keyboard shortcuts

- `Ctrl+F` — focus the conversation search; `Ctrl+Shift+F` — search inside the
  open conversation; `Ctrl+V` — paste text, or attach a clipboard image when the
  composer is focused; `Enter` — send;
  `Ctrl+W` — close the window (stays in the background); `Ctrl+,` — preferences;
  `Ctrl+?` / `F1` — shortcuts window; `Ctrl+Q` — quit.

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
receipt monotonicity, reaction add/replace/remove and removal no-ops, unread
counting and mark-read, session JSON round-trips and rejection of corrupted
stored sessions, SQLite round trips (including receipts, reactions and
the read cursor), idempotent writes, batch overlap, limits, thread isolation,
cache deletion, migration reruns and never downgrading a newer database, and
the mute/pin flag persistence plus v5→v6 migration, pinned-first sidebar
ordering, mention markup (UTF-16 spans, escaping, out-of-range spans) and the
in-conversation search matcher.

## Known limitations

- The keyring is used when a Secret Service daemon (or platform equivalent) is
  reachable; otherwise the session lives in the mode-0600 file. Keyring read
  and write paths are exercised only against real systems, so specific
  keyring daemons (KWallet's `org.freedesktop.secrets` implementation, locked
  collections) may behave differently and are not covered by tests.

- zca-rs has no per-conversation history API, so "load older messages of this
  conversation" spends global per-kind pages; conversations mostly inactive
  relative to other chats may need several scroll-ups to reach far back.
- Typing indicators cannot be supported: zca-rs does not decode the typing
  frames of the listener connection.
- Saved conversations use unread totals from SQLite, including unloaded messages.
- Read receipts require the listener to be connected; a reconnect gap can delay
  them.
- The engine is driven by community reverse-engineering of the Zalo Web protocol
  and may stop working when Zalo changes it.
