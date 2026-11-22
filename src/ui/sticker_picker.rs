//! Sticker requests and previews belong to the account and the current query.
use gtk4::{prelude::*, Button, Picture};

use super::AppState;
use crate::{event::UiEvent, stickers::RecentStickers, tasks};

impl AppState {
    pub(super) fn open_stickers(&mut self) {
        let Some(main) = &self.main else { return };
        main.sticker_popover.popup();
        let keyword = main.sticker_search.text().to_string();
        if !self.recent_stickers_loaded {
            self.recent_stickers_loaded = true;
            let path = self.recent_sticker_path();
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                if let Ok(recent) =
                    tokio::task::spawn_blocking(move || RecentStickers::load(&path)).await
                {
                    let _ =
                        tx.unbounded_send(UiEvent::RecentStickersLoaded(recent.list().to_vec()));
                }
            });
        }
        self.search_stickers(&keyword);
    }

    pub(super) fn search_stickers(&mut self, keyword: &str) {
        self.sticker_request += 1;
        self.sticker_scope.cancel();
        self.sticker_scope = crate::session_scope::Scope::new();
        let keyword = keyword.trim().to_string();
        self.sticker_keyword = keyword.clone();
        self.render_stickers(&[]);
        let Some(main) = &self.main else { return };
        main.sticker_retry.set_visible(false);
        main.sticker_spinner.stop();
        main.sticker_spinner.set_visible(false);
        if keyword.is_empty() {
            self.show_recent_stickers();
            return;
        }
        let Some(client) = self.client.clone() else {
            main.sticker_status
                .set_text("Connect to search for stickers");
            return;
        };
        main.sticker_status.set_text("Searching…");
        main.sticker_spinner.set_visible(true);
        main.sticker_spinner.start();
        let request_id = self.sticker_request;
        let tx = self.tx.clone();
        self.rt.spawn_in(self.sticker_scope.clone(), async move {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(45),
                client.search_stickers(&keyword),
            )
            .await
            .map_err(|_| "Sticker search timed out".to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tx.unbounded_send(UiEvent::StickerSearchResults { request_id, result });
        });
    }

    pub(super) fn sticker_results(
        &mut self,
        request_id: u64,
        result: Result<Vec<zca_rust::Sticker>, String>,
    ) {
        if request_id != self.sticker_request {
            return;
        }
        let Some(main) = &self.main else { return };
        main.sticker_spinner.stop();
        main.sticker_spinner.set_visible(false);
        match result {
            Ok(stickers) => {
                main.sticker_status.set_text(if stickers.is_empty() {
                    "No stickers found. Try another word."
                } else {
                    ""
                });
                self.render_stickers(&stickers);
            }
            Err(reason) => {
                main.sticker_status
                    .set_text(&format!("Could not load stickers: {reason}"));
                main.sticker_retry.set_visible(true);
            }
        }
    }

    pub(super) fn show_recent_stickers(&mut self) {
        if let Some(main) = &self.main {
            main.sticker_status
                .set_text(if self.recent_stickers.is_empty() {
                    "Search for stickers to get started"
                } else {
                    "Recently sent"
                });
        }
        let stickers = self.recent_stickers.list().to_vec();
        self.render_stickers(&stickers);
    }

    pub(super) fn record_sticker(&mut self, sticker: zca_rust::Sticker) {
        self.recent_stickers.add(sticker.clone());
        let path = self.recent_sticker_path();
        let scope = self.tx.scope.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                scope.run_blocking(|| {
                    let mut recent = RecentStickers::load(&path);
                    recent.add(sticker);
                    recent.save(&path)
                })
            })
            .await;
            if !matches!(result, Ok(Ok(Ok(())))) {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: "Could not save recent stickers".into(),
                });
            }
        });
        if self.sticker_keyword.is_empty() {
            self.show_recent_stickers();
        }
    }

    fn recent_sticker_path(&self) -> std::path::PathBuf {
        crate::stickers::recent_path(&crate::store::account_dir(
            &crate::store::data_dir(),
            &self.cache_uid,
        ))
    }

    fn render_stickers(&mut self, stickers: &[zca_rust::Sticker]) {
        let Some(main) = &self.main else { return };
        while let Some(child) = main.sticker_grid.first_child() {
            main.sticker_grid.remove(&child);
        }
        for sticker in stickers.iter().take(zca_rust::SEARCH_MAX) {
            let btn = Button::new();
            btn.add_css_class("flat");
            btn.set_tooltip_text(Some(if sticker.text.is_empty() {
                "Send sticker"
            } else {
                &sticker.text
            }));
            let pic = Picture::new();
            pic.set_size_request(56, 56);
            btn.set_child(Some(&pic));
            // Sprite sheets are unsuitable for picker thumbnails. Use the still.
            let url = if sticker.static_url.is_empty() {
                &sticker.url
            } else {
                &sticker.static_url
            }
            .clone();
            let (sender, receiver) = futures_channel::oneshot::channel();
            let scope = self.sticker_scope.clone();
            self.rt.spawn_in(scope.clone(), async move {
                let _ = sender
                    .send(tasks::download_pixels(&url, crate::image_decode::PREVIEW, scope).await);
            });
            let weak_pic = pic.downgrade();
            self.tx.spawn_local(async move {
                if let Some(pic) = weak_pic.upgrade() {
                    if let Ok(Ok(pixels)) = receiver.await {
                        if pic.parent().is_some() {
                            pic.set_paintable(Some(&crate::image_decode::texture(pixels)));
                        }
                    } else {
                        pic.set_tooltip_text(Some("Preview unavailable"));
                    }
                }
            });
            let tx = self.composer_sender();
            let pop = main.sticker_popover.clone();
            let sticker = sticker.clone();
            btn.connect_clicked(move |_| {
                if let Some(tx) = &tx {
                    let _ = tx.unbounded_send(UiEvent::SendSticker(Box::new(sticker.clone())));
                }
                pop.popdown();
            });
            main.sticker_grid.append(&btn);
        }
    }
}
