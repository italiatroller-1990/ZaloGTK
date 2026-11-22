//! Native avatar widgets share URL metadata, decoded textures and in-flight
//! requests. Weak widget references prevent caches from retaining closed rows.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gdk, glib};
use libadwaita as adw;

use crate::avatars::{AvatarCache, AvatarPixels};

pub struct AvatarStore {
    urls: HashMap<String, String>,
    textures: HashMap<String, gdk::Texture>,
    loading: HashSet<String>,
    failed: HashMap<String, Instant>,
    widgets: Vec<(String, glib::WeakRef<adw::Avatar>)>,
    cache: AvatarCache,
    rt: crate::session_scope::Runtime,
    online: bool,
    generation: u64,
}

impl AvatarStore {
    pub fn new(rt: impl Into<crate::session_scope::Runtime>) -> Rc<RefCell<Self>> {
        let rt = rt.into();
        Rc::new(RefCell::new(Self {
            urls: HashMap::new(),
            textures: HashMap::new(),
            loading: HashSet::new(),
            failed: HashMap::new(),
            widgets: Vec::new(),
            cache: AvatarCache::new(crate::store::data_dir().join("avatars"))
                .with_scope(rt.scope()),
            rt,
            online: true,
            generation: 0,
        }))
    }

    pub fn set_runtime(me: &Rc<RefCell<Self>>, rt: crate::session_scope::Runtime) {
        let mut store = me.borrow_mut();
        store.generation += 1;
        store.loading.clear();
        store.failed.clear();
        store.cache = store.cache.clone().with_scope(rt.scope());
        store.rt = rt;
    }

    pub fn set_online(me: &Rc<RefCell<Self>>, online: bool) {
        {
            let mut store = me.borrow_mut();
            store.online = online;
            store.failed.clear();
        }
        Self::load_bound(me);
    }

    pub fn update(
        me: &Rc<RefCell<Self>>,
        urls: impl IntoIterator<Item = (String, Option<String>)>,
    ) {
        {
            let mut store = me.borrow_mut();
            for (uid, url) in urls {
                if let Some(url) = url.filter(|url| !url.trim().is_empty()) {
                    store.urls.insert(uid, url);
                } else {
                    store.urls.remove(&uid);
                }
            }
            store.widgets.retain(|(_, weak)| weak.upgrade().is_some());
            for (uid, weak) in &store.widgets {
                if let Some(widget) = weak.upgrade() {
                    let texture = store.urls.get(uid).and_then(|url| store.textures.get(url));
                    widget.set_custom_image(texture);
                }
            }
        }
        Self::load_bound(me);
    }

    pub fn widget(me: &Rc<RefCell<Self>>, uid: &str, name: &str, size: i32) -> adw::Avatar {
        let widget = adw::Avatar::new(size, Some(name), true);
        Self::bind(me, &widget, uid);
        widget
    }

    pub fn bind(me: &Rc<RefCell<Self>>, widget: &adw::Avatar, uid: &str) {
        {
            let mut store = me.borrow_mut();
            store
                .widgets
                .retain(|(_, weak)| weak.upgrade().is_some_and(|existing| existing != *widget));
            store.widgets.push((uid.to_string(), widget.downgrade()));
            let texture = store.urls.get(uid).and_then(|url| store.textures.get(url));
            widget.set_custom_image(texture);
        }
        Self::load_bound(me);
    }

    fn load_bound(me: &Rc<RefCell<Self>>) {
        let requests = {
            let mut store = me.borrow_mut();
            let urls: HashSet<String> = store
                .widgets
                .iter()
                .filter(|(_, weak)| {
                    weak.upgrade()
                        .is_some_and(|widget| widget.custom_image().is_none())
                })
                .filter_map(|(uid, _)| store.urls.get(uid).cloned())
                .collect();
            urls.into_iter()
                .filter(|url| {
                    !store.textures.contains_key(url)
                        && !store
                            .failed
                            .get(url)
                            .is_some_and(|time| time.elapsed() < Duration::from_secs(60))
                        && store.loading.insert(url.clone())
                })
                .collect::<Vec<_>>()
        };
        for url in requests {
            let (sender, receiver) = futures_channel::oneshot::channel();
            let (rt, cache, online, generation) = {
                let store = me.borrow();
                (
                    store.rt.clone(),
                    store.cache.clone(),
                    store.online,
                    store.generation,
                )
            };
            let fetch_url = url.clone();
            rt.spawn(async move {
                let result = if online {
                    cache.load(&fetch_url).await
                } else {
                    cache.load_local(&fetch_url).await
                };
                let _ = sender.send(result);
            });
            let weak = Rc::downgrade(me);
            let scope = me.borrow().rt.scope();
            glib::MainContext::default().spawn_local(async move {
                let result = receiver.await;
                let Some(me) = weak.upgrade() else { return };
                let mut store = me.borrow_mut();
                if generation != store.generation || scope.is_cancelled() {
                    return;
                }
                store.loading.remove(&url);
                let texture = match result {
                    Ok(Ok(pixels)) => {
                        let texture = texture(pixels);
                        if store.textures.len() >= 128 {
                            if let Some(key) = store.textures.keys().next().cloned() {
                                store.textures.remove(&key);
                            }
                        }
                        store.textures.insert(url.clone(), texture.clone());
                        store.failed.remove(&url);
                        Some(texture)
                    }
                    _ => {
                        store.failed.insert(url.clone(), Instant::now());
                        None
                    }
                };
                store.widgets.retain(|(_, weak)| weak.upgrade().is_some());
                for (uid, weak) in &store.widgets {
                    if store.urls.get(uid) == Some(&url) {
                        if let Some(widget) = weak.upgrade() {
                            widget.set_custom_image(texture.as_ref());
                        }
                    }
                }
            });
        }
    }
}

fn texture(pixels: AvatarPixels) -> gdk::Texture {
    let stride = pixels.width as usize * 4;
    gdk::MemoryTexture::new(
        pixels.width as i32,
        pixels.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(pixels.rgba),
        stride,
    )
    .upcast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_avatar_request_keeps_initials_and_clears_stale_picture() {
        crate::ui::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let store = AvatarStore::new(rt.handle().clone());
            let widget = AvatarStore::widget(&store, "1", "Alice", 36);
            store.borrow_mut().textures.insert(
                "cached".into(),
                texture(AvatarPixels {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                }),
            );
            AvatarStore::update(&store, [("1".into(), Some("cached".into()))]);
            assert!(widget.custom_image().is_some());
            AvatarStore::update(
                &store,
                [("1".into(), Some("file:///invalid-avatar".into()))],
            );
            crate::ui::test_support::pump_until(|| store.borrow().loading.is_empty());
            assert!(widget.custom_image().is_none());
            assert!(widget.shows_initials());
            assert!(store.borrow().failed.contains_key("file:///invalid-avatar"));
        });
    }

    #[test]
    fn missing_image_and_changed_identity_use_native_fallback() {
        crate::ui::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let store = AvatarStore::new(rt.handle().clone());
            let widget = AvatarStore::widget(&store, "1", "Alice", 36);
            assert!(widget.custom_image().is_none());
            assert!(widget.shows_initials());
            let pixels = AvatarPixels {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            };
            store
                .borrow_mut()
                .textures
                .insert("cached".into(), texture(pixels));
            AvatarStore::update(&store, [("1".into(), Some("cached".into()))]);
            assert!(widget.custom_image().is_some());
            AvatarStore::bind(&store, &widget, "2");
            assert!(widget.custom_image().is_none());
            AvatarStore::update(&store, [("1".into(), None)]);
            assert!(widget.custom_image().is_none());
        });
    }
}
