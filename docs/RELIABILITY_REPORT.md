# ZaloGTK reliability hardening — implementation report

This report describes the reliability baseline before the 0.1.1 windowing and
search changes. See [0.1.1 validation](RELEASE_0.1.1.md) for the current tree.

Date: 2026-11-22. Status: implemented and validated on the working tree; no
commits or pushes were made. The existing SQLite schema (version 6) and its
migrations are unchanged.

## Goal

Close the isolation, safety and reliability gaps found in review: sessions and
conversations leaking into each other, unbounded media work, incorrect unread
tracking, and fragile login/history/playback/link paths.

## Phases

### 1. Session isolation

`src/session_scope.rs` owns the session lifecycle: a generation number, the
event sender that stamps every queued event with that generation, a
cancellation token shared by every task, and a blocking-write gate.

- Every event crosses the channel as `UiEvent::Session { generation, event }`;
  the UI drops anything that is not from the current, uncancelled session.
- Tokio tasks are cancelled through `Runtime::spawn`/`spawn_in`; GTK-side work
  uses `Sender::spawn_local`, both selecting on the scope's cancellation.
- Blocking writes run under `Scope::run_blocking`, which refuses to start after
  cancellation and lets `Scope::drain` wait for an already-running write.
- Logout retires the old scope and waits (`clear_before_login`) for retired
  writes to drain, then deletes credentials, and only then starts login.
- A successful login uses an `ActivateSession` acknowledgement
  (`oneshot`) before any account work starts, so the UI swaps state first.
  Offline → online transitions of the same account start a fresh load scope
  while preserving drafts; a different account resets all account state.
- Auxiliary windows (lightbox, player, dialogs) are tracked and closed when
  their session ends.
- Notification targets carry `(generation, account, thread)`; a click is only
  honoured for the current session and account.

### 2. Composer isolation

`src/composer_state.rs` gives each conversation its own draft, attachments,
previews, reply target and send state. Sends use snapshots with revisions:
late results are matched by conversation id and send id, duplicate text sends
are blocked, and a failed send restores the draft and reply only if the
composer has not been edited since. Attachment previews and pending items are
released when their conversation or session goes away.

### 3. Media safety

- `src/image_decode.rs`: decoding on a worker thread with dimension and
  allocation limits; separate bounds for message images, photos, avatars and
  previews.
- `src/media_http.rs`: bounded HTTP with DNS pinning, redirect validation,
  HTTPS-downgrade refusal and private-address rejection.
- `src/tasks.rs`: download caps (8 MiB images, 256 MiB attachments), a bounded
  image pipeline (network + decode under one permit) and streamed downloads.
- `src/texture_cache.rs`: 64 MiB / 128-entry LRU; eviction returns keys so the
  UI clears widget paintables as well as cache entries.
- Obsolete image results (view generation mismatch) are rejected; per-row
  requests are tracked so failures can be retried (`RetryImage`).
- Pending attachments have count and byte limits and share buffers rather than
  copying them.
- Lightbox fallback: if the full-size photo cannot be fetched (offline,
  expired URL), the viewer opens the conversation's cached thumbnail and the
  status line explains that the full photo was unavailable; with nothing
  cached the failure is reported without opening an empty window.

### 4. Unread tracking

Read cursors advance only when the conversation is selected, the window is
visible and active, and the chat content is actually showing. Focus and
visibility changes re-evaluate the cursor; hidden or inactive windows keep
messages unread, and the persisted cursor follows the same rule.

### 5. Additional reliability

- Functional QR retry button (`RetryLogin`) that clears the dead credential
  first; keyring deletion failure is reported as `LogoutFailed` with the error
  visible and retry re-armed.
- Terminal WebSocket stops are honoured and do not restart the listener.
- History requests are tracked; a timeout invalidates them, resets the
  connection, and preserves the cached cursor.
- Failed SQLite history writes leave messages visible without advancing the
  durable checkpoint.
- Playback files use hashed names and partial downloads are cleaned up.
- Link destinations are validated (HTTP/HTTPS only, no embedded credentials)
  and open through `UriLauncher`; invalid destinations disable the action.
- Incoming quotes render with sender and quoted text.
- Lightbox zoom controls work (in/out, 1:1, fit) with a live percentage.

### 6. CI

`.github/workflows/ci.yml` adds a Fedora container job with GTK/libadwaita/
SQLite/libsecret dependencies, `cargo fmt --all -- --check`, clippy with
`-D warnings`, the full test suite under `dbus-run-session` + `xvfb-run` with
`ZALOGTK_REQUIRE_GUI_TESTS=1`, the vendored client tests, and a locked release
build. The workflow YAML parses; the remote workflow itself was not run.

## Validation (this tree)

| Check | Command | Result |
|---|---|---|
| Formatting | `cargo fmt --all -- --check` | passed |
| Clippy | `cargo clippy --all-targets -- -D warnings` | passed |
| Application tests + GUI | `dbus-run-session -- env ZALOGTK_REQUIRE_GUI_TESTS=1 cargo test --offline` | 130 passed, 0 failed |
| Strict UI suite | same prefix, filter `ui::` | 42 passed, 0 failed (88 filtered) |
| Vendor tests | `cargo test --manifest-path vendor/zca-rs/Cargo.toml` | 100 passed, 1 pre-existing ignored |
| Vendor doctests | `cargo test --manifest-path vendor/zca-rs/Cargo.toml --doc` | 4 passed |

GUI tests ran on the local X display (no Xvfb here); the CI job uses
`xvfb-run`. Live Zalo traffic and real keyring deletion were not exercised.

## Architecture notes

- `src/session_scope.rs`: generations, event stamping, cancellation,
  blocking-write draining, `ActivateSession` handshake.
- `src/composer_state.rs`: per-conversation composer state and send snapshots.
- `src/image_decode.rs`, `src/texture_cache.rs`, `src/media_http.rs`,
  `src/playback.rs`: media pipeline, cache and playback.
- `src/notify.rs`: notification identity, target validation and read gating.
- `src/ui/cache_io.rs`, `src/ui/history_io.rs`: account cache reset/restore and
  tracked history paging (replacing `src/sync.rs` and
  `src/ui/synchronization.rs`).
- Vendor: `vendor/zca-rs/src/client.rs` and `ws.rs` carry the functional
  additions (`history_tracked`, `reset_history_connection`, terminal-stop
  events); legacy history behaviour remains available.

## File inventory

New modules: `src/account_cache.rs`, `src/composer_state.rs`,
`src/image_decode.rs`, `src/media_http.rs`, `src/notify.rs`, `src/playback.rs`,
`src/session_scope.rs`, `src/texture_cache.rs`, `src/ui/cache_io.rs`,
`src/ui/history_io.rs`.

New project files: `.github/workflows/ci.yml`, `flatpak/io.github.zalogtk.json`,
`flatpak/generate-cargo-sources.sh`, `docs/RELIABILITY_REPORT.md`.

Removed: `src/sync.rs`, `src/ui/synchronization.rs` (superseded by the cache and
history modules).

Modified application files: `Cargo.toml`, `README.md`, `data/ui.css`,
`docs/CONTACTS_AND_SYNC.md`, `docs/FEATURES.md`, `src/avatars.rs`, `src/db.rs`,
`src/event.rs`, `src/history.rs`, `src/main.rs`, `src/pending.rs`,
`src/sessions.rs`, `src/store.rs`, `src/tasks.rs`, and `src/ui/avatars.rs`,
`chat_status.rs`, `clipboard.rs`, `composer.rs`, `dialogs.rs`, `ingest.rs`,
`login.rs`, `mainwin.rs`, `media.rs`, `message_rows.rs`, `mod.rs`,
`new_chat.rs`, `pending_ui.rs`, `sidebar.rs`, `test_support.rs`.

Vendor: functional changes in `vendor/zca-rs/src/client.rs` and
`vendor/zca-rs/src/ws.rs`; the rest of the vendor diff is `cargo fmt --all`
reformatting (sources and examples), not behaviour.

## Regression coverage

Tests cover cancellation/deletion ordering, stale-event rejection, session
transitions, composer isolation and failed sends, decoding/cache limits and
eviction, unread persistence across hidden windows, history failures and
correlation, playback cleanup, link validation, quotes, zoom, notification
routing, the cached lightbox fallback, and notification read gating.

## Remaining limitations

- Message collections still grow for the lifetime of a long session; there is
  no windowing/virtualisation yet.
- Completed playback files are retained for the session rather than deleted.
- An inaccessible keyring blocks QR retry until credential deletion succeeds;
  the error is surfaced and retry stays available.
- `flatpak/generated-sources.json` is not generated yet (the helper script is
  present), so the Flatpak manifest cannot build offline as-is.
- Live Zalo behaviour, real URL expiry, and actual keyring deletion remain
  untested outside unit/GUI fixtures.
