# Changelog

## 0.1.1 — in development

- Sent and received stickers animate in chats. PNG sprite strips play as
  individual frames, animated WebP/APNG files preserve their frame timing,
  and unavailable animations fall back to a still image.
- Sticker search reports loading, empty results and failures, supports retry,
  cancels obsolete requests, uses static thumbnails, and shows recent stickers
  from the current account when the query is blank. Encrypted GET handling is
  covered through suggestion and detail requests; failed detail lookups are
  no longer reported as successful empty searches.
- Conversations render at most 200 rows and reuse overlapping rows while
  paging. Saved messages are retained within bounded active, inactive, and
  aggregate windows; unsaved messages remain available after cache failures.
- Older/newer/latest controls browse saved history. Indexed search covers
  text, media labels, file names, links and quotes across the conversation's
  full cache, supports Vietnamese accent folding, and jumps to matching context.
- SQLite schema 7 backfills the search index without dropping existing
  history, receipts, reactions, read cursors, pin or mute flags.
- Receipts and reactions continue to update saved messages after those
  messages leave the in-memory window. Sidebar previews and unread totals
  survive message eviction. SQLite duplicate checks prevent replay notifications.
- Flatpak uses GNOME 50, pinned Cargo sources, audio playback access, and a
  build workflow that produces a test bundle.

The existing reliability work in this checkout also adds session and composer
isolation, bounded media decoding/downloading, correct notification read gating,
and reconnect/history recovery safeguards; see `docs/RELIABILITY_REPORT.md`.

## 0.1.0 — released

Initial release.
