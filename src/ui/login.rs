//! The QR login window.

use gtk4::prelude::*;
use gtk4::{glib, Align, ApplicationWindow, Label, Orientation, Picture, Window};

pub struct LoginUi {
    pub window: Window,
    qr: Picture,
    status: Label,
    error: Label,
}

impl LoginUi {
    pub fn new(app: &gtk4::Application) -> Self {
        let window = ApplicationWindow::builder()
            .application(app)
            .title("Log in to ZaloGTK")
            .resizable(false)
            .default_width(360)
            .default_height(480)
            .build();

        let qr = Picture::new();
        qr.set_size_request(240, 240);

        let status = Label::new(Some("Loading QR code…"));
        status.set_wrap(true);
        status.set_halign(Align::Center);

        let error = Label::new(None);
        error.set_wrap(true);
        error.set_halign(Align::Center);
        error.add_css_class("error");
        error.set_visible(false);

        let root = gtk4::Box::new(Orientation::Vertical, 12);
        root.set_margin_top(24);
        root.set_margin_bottom(24);
        root.set_margin_start(24);
        root.set_margin_end(24);
        root.set_valign(Align::Center);
        root.set_halign(Align::Center);
        root.append(&title_label());
        root.append(&qr);
        root.append(&status);
        root.append(&error);
        window.set_child(Some(&root));

        window.present();
        Self {
            window: window.into(),
            qr,
            status,
            error,
        }
    }

    pub fn set_qr_png(&self, png: &[u8]) {
        let bytes = glib::Bytes::from(png);
        match gtk4::gdk::Texture::from_bytes(&bytes) {
            Ok(texture) => self.qr.set_paintable(Some(&texture)),
            Err(e) => self.set_error(format!("Could not render the QR code: {e}")),
        }
    }

    pub fn set_status(&self, text: &str) {
        self.status.set_text(text);
    }

    pub fn set_error(&self, text: String) {
        self.error.set_text(&text);
        self.error.set_visible(true);
    }
}

fn title_label() -> Label {
    let label = Label::new(Some("Log in to ZaloGTK"));
    label.add_css_class("title-1");
    label
}
