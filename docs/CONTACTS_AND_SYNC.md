# Contacts, profile pictures, and local synchronization

The implementation retains the existing native GTK UI, Tokio event bridge,
SQLite connection, and global history paging API.

## Contact retrieval

`Client::friends()` requests `/api/social/friend/getfriends`. The vendored
`get_encrypted()` already decrypts the HTTP response into `{error_code, data}`.
`get()` now checks the code and extracts `data` without decrypting again.
The previous second decode rejected the friends array as “API response without
data.” Phone lookup still recognizes error code 216 in either envelope.

Friend parsing rejects malformed arrays, identifiers, and field types. Missing
names remain valid contacts; the app displays the UID as a fallback. Successful
friend and group responses are delivered independently, and errors remain
notices rather than successful empty contact updates. A reconnect retries
contact retrieval, with one contact task at a time and bounded request timeouts.

Sidebar search uses the same restored names as the conversation list. The group
picker refreshes after contact updates without dropping checked members.

The last successful names and avatar URLs are merged into `contacts.json` in
the account's cache directory. Writes use a temporary file and atomic rename.
The snapshot records the account UID; online restoration checks that UID.
This adds no contact tables to SQLite and does not treat an empty or failed
response as an instruction to delete saved contacts.

## Profile pictures

The existing zca-js `User` model defines `avatar` as a URL, and phone lookup's
`UserBasic` carries the same field. The vendored friend model now preserves it;
no URL format or extra profile endpoint is constructed.

Native `AdwAvatar` widgets display pictures in conversation rows, the chat
header, message sender identities, the group member picker, and phone lookup
results. Missing, failed, or invalid images fall back to initials. Widget
references are weak, requests are shared, and stale responses cannot update a
widget whose identity or URL has changed.

Images live under `avatars/<SHA-256-of-URL>/avatar.png`, with a `metadata.json`
record containing the URL and image filename. A changed URL selects a new cache
entry. Corrupt or missing entries fall back to a fresh download. Downloads have
a 30-second timeout per request, at most three redirects, a 512 KiB byte cap, and four
concurrent loads. Decoding is bounded to 1024×1024 pixels and a 16 MiB decoder
allocation budget; stored thumbnails are at most 96×96 pixels. Disk IO,
decoding, and resizing run on worker threads. GTK receives decoded RGBA pixels.
The shared texture cache is capped at 128 entries. Offline browsing reads local
avatar files without downloading missing images.

## SQLite and synchronization

Schema version 5 includes these history and recall tables:

| Table | Purpose |
| --- | --- |
| `history_state` | Per-thread-type older `lastId` cursor and timestamp of the last completed catch-up |
| `recalled_messages` | Recall identifiers that prevent replayed history from restoring deleted messages |

Each account uses `accounts/<SHA-256-of-account-UID>/messages.db` under the
application data directory. `last_account.json` records the account to restore
for offline browsing. The legacy database is copied with `VACUUM INTO` to the
account named in its saved contact metadata, including pending WAL data, while
retaining the original. Account changes clear messages, contacts, drafts,
attachments, and rendered rows; delayed cache results carry a generation so
they cannot repopulate another account's view.

Version 5 replaces the removed version 3 `sync_state` with `history_state`.
Without a completed checkpoint, an existing cache recovers conservatively to
its earliest saved message. A new account establishes its initial checkpoint
from the newest page. Newer database versions are not downgraded.

Live messages, history pages, receipts, reactions, and recalls use the existing
database abstraction. A history page commits all affected conversations and
its cursor together before the UI advances paging. Failed writes roll back and
retain the previous resume position. Message IDs and conversation-scoped client
IDs prevent duplicate inserts. Message timestamps are preserved, with SQLite
row order breaking equal-timestamp ties. A live message and its read cursor
commit together. Receipt updates are monotone; recall deletion and its retained
identifier commit together, including recalls received before the message.
Complete history frames can also repair incomplete send acknowledgements saved
by older builds, while retaining their receipts and reactions. Complete cached
messages are not rewritten as unsupported message edits.

The verified history API is **global by thread type and pages backward with
`lastId`**. It does not offer a per-conversation or “newer than” query. On each
connection, catch-up starts at the newest page and continues until it crosses
the last completed sync timestamp. Equal timestamps do not prematurely end the
run. The completed timestamp advances only after the gap is filled, so an
interrupted run can safely replay partially saved pages. Each automatic run is
bounded to 24 pages per thread type, independently of the scroll-up budget;
Retry continues a paused run. Scroll-up first loads older
local pages, then requests server history using the saved older cursor.

Database opening, migrations, reads, and writes run outside the GTK main
thread. Startup restores local conversations before login. **Browse saved
messages** in the login window opens offline history, including older local
pages; sending and online actions are disabled until login succeeds.

## Verification and limits

Tests exercise real encrypted HTTP response handling against local mock
servers, avatar download/cache/error paths, contact event/search integration,
picker refresh, SQLite rollback, interrupted catch-up, migration, duplicate
prevention, recalls, ordering, local sends, and offline restoration through the
GTK UI. The shared GUI test worker initializes GTK and libadwaita on the same
thread and propagates failures without poisoning subsequent tests.

Desktop testing also exposed an existing paste binding problem: GTK4's
`paste-clipboard` signal belongs to `GtkEntry`'s `GtkText` delegate. Both the
handler and its integration test now use that delegate.

Live account synchronization and real avatar servers have not been verified.
The listener exposes recall, receipt, and reaction events but no message-edit
event. Offline recalls cannot be reconciled unless the API subsequently exposes
them. Avatar refresh follows URL changes; there is no periodic validation of an
unchanged URL. Non-friends without fetched profile metadata use initials.
Contact caching is additive and does not process unfriend events.
History received beyond automatic paging limits requires
further scroll-up or Retry.

Recovery starts automatically on connection. A paused or failed recovery shows
a toast with **Retry**, which resumes both paused thread types from their
in-memory positions. Selecting a chat can also resume recovery for its type.

## Files changed

| Area | Files |
| --- | --- |
| GET decoding and friend metadata | `vendor/zca-rs/src/api.rs` |
| Avatar cache and native widgets | `src/avatars.rs`, `src/ui/avatars.rs` |
| Saved contact metadata | `src/contacts.rs` |
| SQLite and catch-up policy | `src/db.rs`, `src/history.rs`, `src/ui/history_io.rs` |
| Task/event/startup integration | `src/tasks.rs`, `src/event.rs`, `src/main.rs`, `src/ui/mod.rs` |
| Account isolation and legacy import | `src/account_cache.rs`, `src/store.rs`, `src/ui/cache_io.rs` |
| Identity and offline UI | `src/ui/sidebar.rs`, `src/ui/message_rows.rs`, `src/ui/new_chat.rs`, `src/ui/login.rs` |
| GTK verification and paste correction | `src/ui/test_support.rs`, `src/ui/clipboard.rs` |
| Dependencies and documentation | `Cargo.toml`, `Cargo.lock`, `README.md`, `docs/FEATURES.md`, this document |

Existing uncommitted work was retained. Sidebar model building, search
filtering, and sorting were checked against the starting working tree and are
unchanged by this implementation.
