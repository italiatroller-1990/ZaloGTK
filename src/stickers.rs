//! Recently sent stickers, kept locally so the sticker picker can show them
//! when the search box is empty (zca-rs has no "recent stickers" API, and an
//! empty keyword is refused by the search endpoint). Pure data + a small
//! JSON file in the data directory; unit-testable.

use std::path::{Path, PathBuf};

use zca_rust::Sticker;

/// How many recent stickers are kept.
pub const RECENT_MAX: usize = 24;

/// Use the same CDN source for local sends and server echoes. Search results
/// may carry a sprite sheet, while incoming messages carry the static URL.
pub fn message_url(sticker: &zca_rust::StickerContent) -> Option<String> {
    sticker
        .id
        .filter(|id| *id != 0)
        .map(|id| format!("{}eid={id}&size=130", zca_rust::STICKER_URL))
        .or_else(|| sticker.url.clone().filter(|url| !url.is_empty()))
}

/// The recent-stickers list: most recent first, no duplicates.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecentStickers {
    items: Vec<Sticker>,
}

impl RecentStickers {
    /// Load from `path`; a missing or unreadable file is an empty list.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let items = serde_json::from_str::<Vec<Sticker>>(&text).unwrap_or_default();
        let mut recent = Self::default();
        for sticker in items.into_iter().rev() {
            if sticker.id != 0 && sticker.kind != 0 {
                recent.add(sticker);
            }
        }
        recent
    }

    /// Persist to `path` (best effort; the containing directory is created).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let text = serde_json::to_string_pretty(&self.items).map_err(|e| e.to_string())?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, text).map_err(|e| e.to_string())?;
        std::fs::rename(&temporary, path).map_err(|e| e.to_string())
    }

    /// The recent stickers, most recent first.
    pub fn list(&self) -> &[Sticker] {
        &self.items
    }

    /// Record a sent sticker: moved to the front, deduplicated, capped.
    pub fn add(&mut self, sticker: Sticker) {
        self.items
            .retain(|s| s.id != sticker.id || s.cate_id != sticker.cate_id);
        self.items.insert(0, sticker);
        self.items.truncate(RECENT_MAX);
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Where the recent-stickers file lives.
pub fn recent_path(data_dir: &Path) -> PathBuf {
    data_dir.join("recent_stickers.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_and_received_stickers_use_the_same_animation_source() {
        let message = zca_rust::ZaloMessage::from_json(
            &serde_json::json!({
                "msgId": "sticker", "msgType": "chat.sticker", "uidFrom": "friend", "idTo": "me",
                "content": {"id": 34840, "catId": 11190, "type": 7}
            }),
            zca_rust::ThreadType::User,
            "me",
        )
        .unwrap();
        let zca_rust::Content::Sticker(mut sticker) = message.content else {
            panic!("sticker content");
        };
        let received = message_url(&sticker).unwrap();
        sticker.url = zca_rust::sprite_url(&received);
        assert_eq!(message_url(&sticker).as_deref(), Some(received.as_str()));
        sticker.url = None;
        assert_eq!(message_url(&sticker).as_deref(), Some(received.as_str()));
    }

    fn sticker(id: u64) -> Sticker {
        Sticker {
            id,
            cate_id: 7,
            kind: 1,
            text: format!("s{id}"),
            url: format!("https://example.com/{id}.webp"),
            static_url: format!("https://example.com/{id}.png"),
        }
    }

    #[test]
    fn add_moves_to_front_dedupes_and_caps() {
        let mut r = RecentStickers::default();
        r.add(sticker(1));
        r.add(sticker(2));
        r.add(sticker(1)); // again: moves to front, no duplicate
        let ids: Vec<u64> = r.list().iter().map(|s| s.id).collect();
        assert_eq!(ids, [1, 2]);
        for i in 3..=(RECENT_MAX as u64 + 5) {
            r.add(sticker(i));
        }
        assert_eq!(r.list().len(), RECENT_MAX);
        assert_eq!(r.list()[0].id, RECENT_MAX as u64 + 5);
        assert!(
            !r.list().iter().any(|s| s.id == 1),
            "oldest fell off the cap"
        );
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("zalogtk-stickers-{}", std::process::id()));
        let path = recent_path(&dir);
        let mut r = RecentStickers::default();
        r.add(sticker(9));
        r.add(sticker(4));
        r.save(&path).unwrap();
        let loaded = RecentStickers::load(&path);
        assert_eq!(loaded, r);
        // Missing file: empty, not an error.
        assert!(RecentStickers::load(&dir.join("nope.json")).is_empty());
        // Corrupt file: empty, not an error.
        std::fs::write(dir.join("bad.json"), "{not json").unwrap();
        assert!(RecentStickers::load(&dir.join("bad.json")).is_empty());
    }
}
