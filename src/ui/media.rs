//! Image slots, thumbnails and media sizing for message rows.

use gtk4::prelude::*;
use gtk4::{Align, Overflow, Picture, Spinner};
use libadwaita as adw;

use crate::event::UiEvent;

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
    pub(crate) pic: Picture,
    pub(crate) spinner: Spinner,
    pub(crate) max_w: i32,
    pub(crate) min_h: i32,
    pub(crate) max_h: i32,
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
    tx: &futures_channel::mpsc::UnboundedSender<UiEvent>,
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

    let click = gtk4::GestureClick::new();
    let pic_click = pic.clone();
    let msg_id = msg_id.to_string();
    let url = url.to_string();
    let tx = tx.clone();
    click.connect_released(move |_, _, _, _| {
        if let Some(paintable) = pic_click.paintable() {
            if let Some(texture) = paintable.downcast_ref::<gtk4::gdk::Texture>() {
                super::message_rows::open_lightbox(texture);
                return;
            }
        }
        // No image yet (still loading or failed): retry the download.
        let _ = tx.unbounded_send(UiEvent::RetryImage {
            msg_id: msg_id.clone(),
            url: url.clone(),
        });
    });
    pic.add_controller(click);

    ImageSlot {
        pic,
        spinner,
        max_w,
        min_h,
        max_h,
    }
}
