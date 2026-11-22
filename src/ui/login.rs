//! The QR login window: an AdwApplicationWindow with a header bar, the QR
//! code in a card and status/error lines.

use gtk4::prelude::*;
use gtk4::{glib, Align, Box, Label, Orientation, Picture};
use libadwaita as adw;
use libadwaita::prelude::*;

pub struct LoginUi {
    pub window: adw::ApplicationWindow,
    pub offline: gtk4::Button,
    pub retry: gtk4::Button,
    qr: Picture,
    status: Label,
    error: Label,
}

impl LoginUi {
    pub fn new(app: &gtk4::Application) -> Self {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Log in to ZaloGTK")
            .resizable(false)
            .default_width(380)
            .default_height(520)
            .build();
        window.set_icon_name(Some("io.github.zalogtk"));

        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&adw::WindowTitle::new("Log in to ZaloGTK", "")));

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);

        let qr = Picture::new();
        qr.set_size_request(240, 240);
        qr.set_content_fit(gtk4::ContentFit::Contain);

        let qr_card = Box::new(Orientation::Vertical, 0);
        qr_card.add_css_class("card");
        qr_card.set_halign(Align::Center);
        qr_card.set_valign(Align::Center);
        qr_card.set_margin_top(12);
        qr_card.set_margin_bottom(12);
        qr_card.set_margin_start(12);
        qr_card.set_margin_end(12);
        qr_card.append(&qr);

        let status = Label::new(Some("Loading QR code…"));
        status.set_wrap(true);
        status.set_halign(Align::Center);
        status.add_css_class("dim-label");

        let error = Label::new(None);
        error.set_wrap(true);
        error.set_halign(Align::Center);
        error.add_css_class("error");
        error.set_visible(false);

        let title = Label::new(Some("Scan with the Zalo app on your phone"));
        title.add_css_class("heading");
        title.set_halign(Align::Center);
        title.set_wrap(true);

        let root = Box::new(Orientation::Vertical, 12);
        root.set_margin_top(24);
        root.set_margin_bottom(24);
        root.set_margin_start(24);
        root.set_margin_end(24);
        root.set_valign(Align::Center);
        root.set_halign(Align::Center);
        root.set_vexpand(true);
        root.append(&title);
        root.append(&qr_card);
        root.append(&status);
        root.append(&error);
        let offline = gtk4::Button::with_label("Browse saved messages");
        root.append(&offline);
        let retry = gtk4::Button::with_label("Retry login");
        retry.set_visible(false);
        root.append(&retry);
        view.set_content(Some(&root));

        window.set_content(Some(&view));
        window.present();
        Self {
            window,
            offline,
            retry,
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
        self.retry.set_visible(true);
    }
}
