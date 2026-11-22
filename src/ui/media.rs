//! Image slots, thumbnails and media sizing for message rows.

use gtk4::prelude::*;
use gtk4::{Align, Overflow, Overlay, Picture, ScrolledWindow, Spinner};
use libadwaita as adw;

use crate::event::UiEvent;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

/// All frames count toward the cache budget; widgets share the textures.
#[derive(Clone)]
pub(crate) struct CachedImage {
    frames: Rc<Vec<(gtk4::gdk::Texture, Duration)>>,
}

impl From<gtk4::gdk::Texture> for CachedImage {
    fn from(texture: gtk4::gdk::Texture) -> Self {
        Self {
            frames: Rc::new(vec![(texture, Duration::ZERO)]),
        }
    }
}

impl CachedImage {
    pub(crate) fn new(image: crate::image_decode::MessageImage) -> Self {
        match image {
            crate::image_decode::MessageImage::Still(pixels) => {
                crate::image_decode::texture(pixels).into()
            }
            crate::image_decode::MessageImage::Animated(frames) => Self {
                frames: Rc::new(
                    frames
                        .into_iter()
                        .map(|frame| (crate::image_decode::texture(frame.pixels), frame.delay))
                        .collect(),
                ),
            },
        }
    }

    pub(crate) fn first(&self) -> &gtk4::gdk::Texture {
        &self.frames[0].0
    }

    pub(crate) fn bytes(&self) -> usize {
        self.frames
            .iter()
            .map(|(texture, _)| texture.width() as usize * texture.height() as usize * 4)
            .sum()
    }
}

/// Set the picture's explicit size request from the texture's aspect ratio:
/// width capped at `max_w` (never upscaled), height proportional and clamped
/// to [min_h, max_h]. With `content-fit: contain` the paintable letterboxes
/// inside this box, so the image is never sliced. `queue_resize` makes the
/// list recalculate the row height once the async texture arrives.
pub(crate) fn fit_image_size(pic: &Picture, w: i32, h: i32, max_w: i32, min_h: i32, max_h: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let scale = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    let nw = ((w as f64) * scale).round().max(1.0) as i32;
    let nh = (((h as f64) * scale).round() as i32).clamp(min_h.max(1), max_h);
    pic.set_size_request(nw, nh);
    pic.queue_resize();
}

/// One image in a message row: the picture plus the spinner shown while the
/// download runs, and the bounds used to size the picture once loaded.
pub(crate) struct ImageSlot {
    pub(crate) key: String,
    pub(crate) pic: Picture,
    pub(crate) spinner: Spinner,
    pub(crate) overlay: Overlay,
    pub(crate) max_w: i32,
    pub(crate) min_h: i32,
    pub(crate) max_h: i32,
    pub(crate) tick: RefCell<Option<gtk4::TickCallbackId>>,
}

impl ImageSlot {
    pub(crate) fn clear(&self) {
        if let Some(tick) = self.tick.borrow_mut().take() {
            tick.remove();
        }
        self.pic.set_paintable(None::<&gtk4::gdk::Texture>);
    }

    pub(crate) fn show(&self, image: &CachedImage) {
        self.clear();
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.pic.set_paintable(Some(image.first()));
        self.pic.set_tooltip_text(Some(if image.frames.len() > 1 {
            "Animated sticker"
        } else if self.key.contains(zca_rust::STICKER_URL) {
            "Sticker"
        } else {
            "Open photo"
        }));
        fit_image_size(
            &self.pic,
            image.first().width(),
            image.first().height(),
            self.max_w,
            self.min_h,
            self.max_h,
        );
        if image.frames.len() > 1 {
            let frames = image.frames.clone();
            let period: u128 = frames.iter().map(|(_, delay)| delay.as_micros()).sum();
            let start = Cell::new(None);
            let current = Cell::new(0);
            // GTK ticks only mapped widgets. The callback owns frames, never the
            // picture, and is removed on eviction or when its row is dropped.
            *self.tick.borrow_mut() = Some(self.pic.add_tick_callback(move |pic, clock| {
                let now = clock.frame_time();
                let started = start.get().unwrap_or_else(|| {
                    start.set(Some(now));
                    now
                });
                let mut elapsed = (now - started).max(0) as u128 % period;
                let index = frames
                    .iter()
                    .position(|(_, delay)| {
                        if elapsed < delay.as_micros() {
                            true
                        } else {
                            elapsed -= delay.as_micros();
                            false
                        }
                    })
                    .unwrap_or(0);
                if current.replace(index) != index {
                    pic.set_paintable(Some(&frames[index].0));
                }
                gtk4::glib::ControlFlow::Continue
            }));
        }
    }
}

impl Drop for ImageSlot {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Size constraints for an image placeholder in a message row.
pub(crate) struct ImageSlotSpec {
    pub(crate) max_w: i32,
    pub(crate) min_h: i32,
    pub(crate) max_h: i32,
}

/// Add an image slot to a message row: a rounded picture with a spinner
/// overlay while the download runs. Clicking a loaded image opens the
/// lightbox; clicking a failed one retries the download.
pub(crate) fn add_image_slot(
    container: &gtk4::Box,
    msg_id: &str,
    url: &str,
    tx: &crate::session_scope::Sender,
    is_self: bool,
    spec: ImageSlotSpec,
) -> ImageSlot {
    let ImageSlotSpec {
        max_w,
        min_h,
        max_h,
    } = spec;
    let pic = Picture::new();
    pic.set_content_fit(gtk4::ContentFit::Contain);
    pic.set_can_shrink(true);
    // Placeholder box while the download runs: full max width, minimum
    // height, so the row reserves a stable vertical height before the
    // texture arrives (size_request sets the widget's minimum size, which
    // the overlay/clamp/row all report upward).
    pic.set_size_request(max_w, min_h.max(96));
    pic.add_css_class("image-frame");
    pic.set_overflow(Overflow::Hidden);

    let spinner = Spinner::new();
    spinner.set_halign(Align::Center);
    spinner.set_valign(Align::Center);
    spinner.start();

    // The picture is the overlay's MAIN child so the overlay measures and
    // reserves exactly the picture's height; the spinner floats on top.
    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&pic));
    overlay.add_overlay(&spinner);

    // Clamp the photo container to the max width. halign follows the message
    // direction (END for outgoing, START for incoming); the row root's own
    // halign positions the whole bubble in the list.
    let clamp = adw::Clamp::builder()
        .maximum_size(max_w)
        .tightening_threshold(max_w)
        .child(&overlay)
        .build();
    clamp.set_halign(if is_self { Align::End } else { Align::Start });
    container.append(&clamp);

    let key = format!("{msg_id}:{url}");
    let sticker = zca_rust::sprite_url(url).is_some();
    let click = gtk4::GestureClick::new();
    let pic_click = pic.clone();
    let msg_id = msg_id.to_string();
    let url = url.to_string();
    let tx = tx.clone();
    click.connect_released(move |_, _, _, _| {
        if pic_click.paintable().is_some() {
            if sticker {
                return;
            }
            let _ = tx.unbounded_send(UiEvent::OpenPhoto {
                msg_id: msg_id.clone(),
                url: url.clone(),
            });
            return;
        }
        // No image yet (still loading or failed): retry the download.
        let _ = tx.unbounded_send(UiEvent::RetryImage {
            msg_id: msg_id.clone(),
            url: url.clone(),
        });
    });
    pic.add_controller(click);

    ImageSlot {
        key,
        pic,
        spinner,
        overlay,
        max_w,
        min_h,
        max_h,
        tick: RefCell::new(None),
    }
}

/// Open an in-app media player window for a downloaded voice message or
/// video. GTK's GStreamer backend (GtkMediaFile) handles the codecs; the
/// window lives independently until the user closes it.
pub(crate) fn open_player(
    parent: &impl IsA<gtk4::Window>,
    path: &str,
    is_video: bool,
) -> gtk4::Window {
    let title = if is_video { "Video" } else { "Voice message" };
    let win = gtk4::Window::builder()
        .title(title)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(if is_video { 640 } else { 380 })
        .default_height(if is_video { 480 } else { 160 })
        .build();

    let media_file = gtk4::MediaFile::for_filename(path);
    if is_video {
        let video = gtk4::Video::builder().build();
        video.set_media_stream(Some(&media_file));
        video.set_autoplay(true);
        let scroll = ScrolledWindow::builder().child(&video).build();
        win.set_child(Some(&scroll));
    } else {
        // Audio-only: a play/pause button with a title (no video surface).
        let controls = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
        controls.set_valign(Align::Center);
        controls.set_halign(Align::Center);
        let title_label = gtk4::Label::new(Some(title));
        title_label.add_css_class("title-2");
        let play = gtk4::Button::from_icon_name("media-playback-start-symbolic");
        play.add_css_class("circular");
        play.add_css_class("suggested-action");
        play.set_halign(Align::Center);
        {
            let stream = media_file.clone();
            let btn = play.clone();
            stream.connect_ended_notify(move |s| {
                btn.set_icon_name(if s.is_ended() {
                    "media-playback-start-symbolic"
                } else {
                    "media-playback-pause-symbolic"
                });
            });
        }
        {
            let stream = media_file.clone();
            let btn = play.clone();
            play.connect_clicked(move |_| {
                if stream.is_ended() {
                    stream.seek(0);
                    stream.play();
                } else if stream.is_playing() {
                    stream.pause();
                } else {
                    stream.play();
                }
                let playing = stream.is_playing();
                btn.set_icon_name(if playing {
                    "media-playback-pause-symbolic"
                } else {
                    "media-playback-start-symbolic"
                });
            });
        }
        controls.append(&title_label);
        controls.append(&play);
        win.set_child(Some(&controls));
    }
    let stream = media_file.clone();
    win.connect_close_request(move |_| {
        stream.pause();
        gtk4::glib::Propagation::Proceed
    });
    let stream = media_file.clone();
    win.connect_destroy(move |_| stream.pause());
    let stream = media_file.clone();
    win.connect_unrealize(move |_| stream.pause());
    media_file.connect_error_notify(move |stream| {
        if let Some(error) = stream.error() {
            eprintln!("Media playback failed: {error}");
        }
    });
    win.present();
    win
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stickers_advance_loop_reuse_cached_frames_and_release_playback() {
        crate::ui::test_support::run_gtk_test(|| {
            let (sender, _receiver) = futures_channel::mpsc::unbounded();
            let tx: crate::session_scope::Sender = sender.into();
            let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            let slot = add_image_slot(
                &content,
                "sticker",
                "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=1&size=130",
                &tx,
                false,
                ImageSlotSpec {
                    max_w: 128,
                    min_h: 0,
                    max_h: 128,
                },
            );
            let image = CachedImage::new(crate::image_decode::MessageImage::Animated(
                [40, 170]
                    .into_iter()
                    .map(|delay| crate::image_decode::AnimationFrame {
                        pixels: crate::image_decode::Pixels {
                            width: 2,
                            height: 2,
                            rgba: vec![delay as u8; 16],
                        },
                        delay: Duration::from_millis(delay),
                    })
                    .collect(),
            ));
            assert_eq!(image.bytes(), 32, "cache accounts for every frame");
            let weak_frames = Rc::downgrade(&image.frames);
            let first = image.first().clone().upcast::<gtk4::gdk::Paintable>();
            let second = image.frames[1].0.clone().upcast::<gtk4::gdk::Paintable>();
            slot.show(&image);
            let window = gtk4::Window::builder().child(&content).build();
            window.present();
            crate::ui::test_support::pump_until(|| slot.pic.paintable().as_ref() == Some(&second));
            crate::ui::test_support::pump_until(|| slot.pic.paintable().as_ref() == Some(&first));
            assert_eq!(
                (slot.pic.width_request(), slot.pic.height_request()),
                (2, 2)
            );
            slot.show(&image);
            assert_eq!(
                slot.pic.paintable().as_ref(),
                Some(&first),
                "returning to a row reuses its cached frames"
            );
            drop(image);
            assert!(
                weak_frames.upgrade().is_some(),
                "playback retains cached frames"
            );
            slot.clear();
            assert!(slot.tick.borrow().is_none());
            assert!(slot.pic.paintable().is_none());
            assert!(
                weak_frames.upgrade().is_none(),
                "eviction releases playback frames"
            );
            window.destroy();
        });
    }
}
