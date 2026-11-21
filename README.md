# ZaloGTK

A lightweight, native Zalo client built with GTK4 and Rust.

> [!WARNING]
> ZaloGTK is an unofficial client and is not affiliated with Zalo or VNG. Using unofficial clients may get your account locked or banned. Use it at your own risk, and test with a throwaway account.

> [!NOTE]
> ZaloGTK is in early development and doesn't do much yet.

## About

ZaloGTK is a Zalo client written in Rust with GTK4 with the help of AI and existing community research and libraries (see [Acknowledgements](#acknowledgements)).

## Aim

ZaloGTK is aimed at older and weaker machines. It should run smoothly without eating up RAM and CPU.

Zalo's official desktop client is built on Electron, which is heavy on resources. The existing [Linux port of the Mac client](https://github.com/VN-Linux-Family/zalo-for-linux) is also Electron-based and was too sluggish for me to use daily, which is why this project exists.

## Inspirations

- [Discord's Project Phoenix](https://youtu.be/y1PDr15raAA?si=t8ejbOCfQM0mOAsh): a work-in-progress rewrite of the Discord client in Rust, made by Discord themselves.
- [Zalo for Linux](https://github.com/VN-Linux-Family/zalo-for-linux): a port of the Mac Zalo client to Linux. It still uses Electron.
- [Dissent](https://github.com/diamondburned/dissent/): A third-party Discord client built with GTK4 and LibAdwaita/

## Acknowledgements

- [zca-js](https://github.com/RFS-ADRENO/zca-js): an unofficial Zalo API for JavaScript, used as a reference for the Zalo Web protocol.
- [ZaloDataExtractor](https://github.com/JustKemForFun/ZaloDataExtractor) and [Zalo-F12](https://github.com/ElectroHeavenVN/Zalo-F12): community tools that helped with understanding how the client works.
- [zca-rs](https://github.com/huydangg/zca-rs): rewrite of zca-js, main dependecy of this project to make most server-side Zalo's logic work.

## Status

Early development. Working today:

- QR-code login shown in-app, and persistent sessions in the OS keyring
  (Secret Service on Linux, Windows Credential Manager, Apple Keychain), with
  a plaintext fallback file at `~/.local/share/zalogtk/credentials.json`
  protected by filesystem permissions (mode 0600) when no keyring daemon runs;
  file sessions migrate into the keyring automatically
- Conversation sidebar (recent chats, friends and groups) with single-click selection
- Per-conversation history state (own cursor, quiet-page and failure tracking, global
  type budget) with independent paging, deduplication and overlapping-page merging
- Older messages load automatically when you scroll to the top of a chat, without
  losing your scroll position
- Local SQLite message cache: conversations and messages persist between runs and
  reappear instantly on startup; the server stays the source of truth
- Realtime messages over the zca-rs websocket listener with bounded exponential
  reconnection (2 s … 60 s, 8 tries per connection, cooldown restart), deduplicated
  against history pages and the cache
- Unread counters and a sidebar search filter
- Contact profile pictures with asynchronous loading, local thumbnail caching,
  and initials when pictures are missing or unavailable
- Offline browsing from the login window, including older saved history;
  reconnect catch-up and history resume positions persist in SQLite
- New Chat / New Group from the sidebar: look up a user by phone number, start
  a direct chat or send a friend request, and create groups from the friend
  list with an optional name and avatar
- Delivery/read receipts on sent messages, message reactions (right-click picker),
  saved with the cache
- Attachment downloads for videos, voice messages and files to `~/Downloads`
- Loading / empty / failure states, incremental row reuse, sending text messages
- Clipboard images: focus the composer and press `Ctrl+V` to attach an image
  copied in any app (Firefox, Chromium, GNOME Screenshot, an image editor…);
  plain text `Ctrl+V` keeps working when the clipboard has no image. Pending
  images show a thumbnail strip above the composer and upload from memory
  with the same pipeline as picked files
- Copied files and drag-and-drop attachments: files copied in a file manager
  can be pasted into the composer, and files or screenshot textures can be
  dropped anywhere on the window. Attachments are read asynchronously with
  strict size limits; images receive a thumbnail while other file types use
  a MIME-type icon
- A native GNOME/libadwaita interface: adaptive `AdwNavigationSplitView`
  layout (sidebar collapses on narrow windows), `AdwHeaderBar`, `AdwAvatar`,
  `AdwToastOverlay` notifications, `AdwStatusPage` empty/error states, and
  About / Preferences / Keyboard Shortcuts dialogs
- GNOME desktop integration: application ID `io.github.zalogtk`, desktop entry,
  AppStream metainfo and icons (see `data/`)
- Keyboard shortcuts: `Ctrl+F` search conversations, `Ctrl+V` paste image or
  text, `Ctrl+W` close window, `Ctrl+,` preferences, `Ctrl+?` shortcuts,
  `Ctrl+Q` quit

See [docs/FEATURES.md](docs/FEATURES.md) for details and current limitations.

## Building and installing

Requires Rust (stable) and the GTK4 / libadwaita development packages
(`libgtk-4-dev`, `libadwaita-1-dev`, plus `libsqlite3-dev` and a Secret
Service daemon for session storage).

```sh
cargo build --release
```

Install system-wide (or adjust the paths for a per-user install under
`~/.local`):

```sh
install -Dm755 target/release/zalogtk /usr/bin/zalogtk
install -Dm644 data/io.github.zalogtk.desktop /usr/share/applications/io.github.zalogtk.desktop
install -Dm644 data/io.github.zalogtk.metainfo.xml /usr/share/metainfo/io.github.zalogtk.metainfo.xml
install -Dm644 data/icons/io.github.zalogtk.svg /usr/share/icons/hicolor/scalable/apps/io.github.zalogtk.svg
install -Dm644 data/icons/io.github.zalogtk-symbolic.svg /usr/share/icons/hicolor/symbolic/apps/io.github.zalogtk-symbolic.svg
```

For a per-user install, replace `/usr/bin` with `~/.local/bin`,
`/usr/share/applications` with `~/.local/share/applications`,
`/usr/share/metainfo` with `~/.local/share/metainfo` and
`/usr/share/icons/hicolor` with `~/.local/share/icons/hicolor`, then run
`update-desktop-database ~/.local/share/applications` and
`gtk4-update-icon-cache ~/.local/share/icons/hicolor` (if available).

## License

Apache 2.0. Built on [zca-rs](https://github.com/huydangg/zca-rs) (MIT), a rewrite
of [zca-js](https://github.com/RFS-ADRENO/zca-js) (MIT); see their notices.
