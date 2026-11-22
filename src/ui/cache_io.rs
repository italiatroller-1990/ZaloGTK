//! Replace account-owned state before accepting messages for a new login.

use gtk4::prelude::*;
use std::sync::Arc;

use super::{avatars, AppState, HistoryStore};
use crate::{account_cache::AccountCache, db};

impl AppState {
    pub(super) fn reset_account(&mut self, uid: &str) {
        if self.cache_uid == uid {
            return;
        }
        self.cache_generation += 1;
        self.invalidate_history_requests();
        self.cache_uid = uid.to_string();
        self.own_uid = uid.to_string();
        self.client = None;
        self.connected = false;
        self.db = None;
        self.cached_contacts = None;
        self.friends.clear();
        self.groups.clear();
        self.avatars = avatars::AvatarStore::new(self.rt.clone());
        avatars::AvatarStore::set_online(&self.avatars, false);
        self.recalls.clear();
        self.threads.clear();
        self.convs.clear();
        self.cached_meta.clear();
        self.conv_flags.clear();
        self.cache_loading.clear();
        self.cache_exhausted.clear();
        self.selected = None;
        self.search_request += 1;
        self.search_scope.cancel();
        self.chat_search = None;
        self.window_request += 1;
        self.window_loading = false;
        self.view_start = 0;
        self.view_latest = true;
        self.jump_anchor = None;
        self.sticker_request += 1;
        self.sticker_keyword.clear();
        self.sticker_scope.cancel();
        self.sticker_scope = crate::session_scope::Scope::new();
        self.recent_stickers = crate::stickers::RecentStickers::default();
        self.recent_stickers_loaded = false;
        self.history = HistoryStore::default();
        self.history_cursor.clear();
        self.history_watermarks.clear();
        self.durable_history.clear();
        self.history_cache_failed.clear();
        self.catchups.clear();
        self.chat_selected = None;
        self.chat_rendered.clear();
        self.chat_sig = 0;
        self.image_requests.clear();
        self.image_scope.cancel();
        self.image_scope = crate::session_scope::Scope::new();
        self.image_generation += 1;
        self.image_cache.clear();
        self.image_rows.clear();
        self.save_buttons.clear();
        self.composers.clear();
        if let Some(dialog) = self.new_chat.take() {
            dialog.dialog().close();
        }
        if let Some(main) = &self.main {
            self.restoring_composer.set(true);
            main.entry.set_text("");
            self.restoring_composer.set(false);
            main.reply_banner.set_visible(false);
            main.header_title.set_title("");
            main.header_title.set_subtitle("");
            main.header_avatar
                .set_custom_image(None::<&gtk4::gdk::Texture>);
            super::MainUi::clear_rows(&main.messages);
            while let Some(child) = main.sticker_grid.first_child() {
                main.sticker_grid.remove(&child);
            }
            super::set_online_controls(main, false);
        }
    }

    pub(super) fn restore_account_cache(&mut self, cache: AccountCache) {
        self.reset_account(&cache.uid);
        self.db = cache
            .db
            .map(|db| Arc::new(db.with_scope(self.tx.scope.clone())));
        self.cached_contacts = Some(cache.contacts);
        self.recalls = cache.recalls;
        for state in cache.history {
            let tt = db::thread_type_from_code(state.thread_type);
            self.history_watermarks.insert(tt, state.newest_ts);
            self.durable_history.insert(tt, state.clone());
            if let Some(cursor) = state.older_cursor {
                self.history_cursor.insert(tt, cursor);
            }
        }
        super::restore_contact_snapshot(self);
        self.apply_cached_conversations(cache.conversations);
        self.refresh_chat();
    }
}
