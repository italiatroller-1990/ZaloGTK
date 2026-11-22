# ZaloGTK 0.1.1 implementation and validation

This checkout targets 0.1.1 following the released 0.1.0. The earlier
[reliability report](RELIABILITY_REPORT.md) describes the starting baseline;
[the changelog](../CHANGELOG.md) describes the release changes.

## Implemented

- **Sticker animation:** sent and received stickers share a CDN source;
  animated WebP/APNG files preserve frame timing, and PNG sprite strips are
  split before resizing and played at 10 frames per second. Decoding and
  caching are bounded, playback is released when rows are removed or evicted,
  and failed animation loads fall back to a still image.
- **Sticker search:** the shared GET decoder extracts the already-decrypted
  payload once. Suggestion/detail failures surface as errors, and the picker
  adds cancellation, debounce, retry, static previews and account-scoped recent
  stickers. Blank searches use the recent list instead of an invalid API query.
- **Message windows:** 200 rendered rows; up to 600 saved messages in the active
  conversation, 20 per inactive conversation, and a 2,000-message aggregate
  budget. Overlapping rows are reused. Only SQLite-acknowledged messages may
  leave memory, so failed writes retain unsaved data.
- **Saved-history navigation/search:** Older/Newer/Latest controls and indexed
  FTS5 search across the full saved conversation. Results include sender/time/
  excerpt and restore surrounding context on activation. Vietnamese accents
  are folded and the last query word supports prefix matching.
- **SQLite schema 7:** bounded migration/backfill preserves history and
  decorations. Triggers keep inserts, acknowledgement repairs and recalls in
  sync with the search index. Receipt/reaction events update saved messages
  even after eviction. Durable duplicate checks suppress replay notifications.
- **Packaging:** GNOME 50 Flatpak runtime, generated checksum-pinned Cargo
  sources, offline Cargo compilation, audio playback access, and a CI job
  producing a test bundle.

## Validation

| Check | Result |
| --- | --- |
| Application tests, including required GTK tests | 144 passed |
| Vendored client tests | 102 passed, 1 existing ignored test |
| Vendored doctests | 4 passed |
| Clippy over all targets with warnings denied | passed |
| Rust formatting and diff whitespace | passed |
| Flatpak sources checked against Cargo.lock | passed |
| AppStream validation | passed, one informational developer-info notice |
| Flatpak release build and export | passed with the final duplicate-notification fix |
| Generated bundle imported into a fresh temporary repository | passed |

The generated bundle is [target/ZaloGTK-0.1.1.flatpak](../target/ZaloGTK-0.1.1.flatpak)
(about 4.5 MB). That bundle predates the sticker animation update. The native
debug executable was rebuilt with the animation fix; restarting the app loads
the updated code.

Animation validation also decoded public assets for recently used stickers:
IDs 1111 and 34840 produced 2 and 8 distinct 130×130 frames, respectively;
ID 21456 remained a static 130×130 image. Fixtures cover animated WebP/APNG/GIF,
horizontal and vertical PNG strips, frame timing, memory limits, cancellation,
GTK playback/looping, cached frame reuse and eviction.

Live checks authenticated with the saved session, restored the native window
and account cache, and exercised the sticker API without starting a diagnostic
listener or sending messages. Results:

| Keyword | Sendable stickers returned |
| --- | --- |
| `haha` | 24 |
| `vui` | 24 |
| `xin chào` | 4 |
| `ok` | 24 |
| `buồn` | 24 |
| `😊` | 21 |

The first static sticker preview returned HTTP 200 and decoded to 130×130
pixels. The live account cache migrated to schema 7 and held completed history
checkpoints for both thread types.

## Limits

- Live sending, logout/keyring deletion, and deliberate transport interruption
  were not exercised. Their failure and recovery behavior has fixture coverage.
- The memory budgets describe saved message counts. Unwritten messages remain
  available if SQLite fails; library/widget overhead is additional. No benchmark
  on an older physical machine was performed.
- Search covers saved history, with up to 100 newest results. It cannot search
  messages the server has not provided to the cache.
- The GitHub Actions workflows have not run remotely. The Flatpak build is
  verified locally; publication and installation are separate steps.
