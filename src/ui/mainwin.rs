//! The main window: an adaptive libadwaita layout.
//!
//! ```text
//! AdwApplicationWindow
//! └── AdwToastOverlay            (toasts for notices / errors)
//!     └── AdwNavigationSplitView (collapses via an AdwBreakpoint when narrow)
//!         ├── sidebar: AdwNavigationPage → AdwToolbarView
//!         │   ├── AdwHeaderBar ("Chats" + menu button)
//!         │   └── SearchEntry + conversation ListBox (.navigation-sidebar)
//!         └── content: AdwNavigationPage → AdwToolbarView
//!             ├── AdwHeaderBar (back button, avatar + title, info, menu)
//!             ├── Stack: AdwStatusPage (empty) | message Stack
//!             │   (chat status page | AdwClamp → ScrolledWindow → ListBox)
//!             └── bottom bar: reply banner, pending attachments, composer
//! ```

use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::{
    Align, Box, Button, Entry, Label, ListBox, MenuButton, Orientation, ScrolledWindow, Stack,
};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::ui::chat_status::ChatStatusWidget;

pub type DisplayNames = HashMap<String, String>;

/// Window width at or below which the sidebar collapses into the content page
/// (an AdwBreakpoint applies this; no hardcoded window sizes anywhere).
const NARROW_BREAKPOINT: &str = "max-width: 720px";

pub struct MainUi {
    pub window: adw::ApplicationWindow,
    pub split: adw::NavigationSplitView,
    pub back_btn: Button,
    pub header_avatar: adw::Avatar,
    pub header_title: adw::WindowTitle,
    pub info_btn: Button,
    pub toast_overlay: adw::ToastOverlay,
    pub conversations: ListBox,
    pub search: gtk4::SearchEntry,
    pub stack: Stack,
    pub message_stack: Stack,
    pub messages: ListBox,
    pub message_scroll: ScrolledWindow,
    pub entry: Entry,
    pub send: Button,
    pub attachment_btn: Button,
    pub sticker_btn: Button,
    pub sticker_popover: gtk4::Popover,
    pub sticker_search: gtk4::SearchEntry,
    pub sticker_grid: gtk4::FlowBox,
    pub reply_banner: Box,
    pub reply_label: Label,
    pub reply_close: Button,
    /// Horizontal strip of pending (clipboard) attachments above the composer.
    pub pending_box: Box,
    pub pending_scroll: ScrolledWindow,
    pub chat_status: ChatStatusWidget,
}

impl MainUi {
    pub fn new(app: &gtk4::Application) -> Self {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("ZaloGTK")
            .default_width(1080)
            .default_height(720)
            .build();
        window.set_icon_name(Some("io.github.zalogtk"));

        // ===================================================================
        // Sidebar page
        // ===================================================================
        let conversations = ListBox::new();
        conversations.add_css_class("navigation-sidebar");
        conversations.set_selection_mode(gtk4::SelectionMode::Single);

        let conv_scroll = scrolled(&conversations);

        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search conversations…"));
        search.set_hexpand(true);

        let sidebar_content = Box::new(Orientation::Vertical, 6);
        sidebar_content.set_margin_top(6);
        sidebar_content.set_margin_bottom(12);
        sidebar_content.set_margin_start(12);
        sidebar_content.set_margin_end(12);
        sidebar_content.append(&search);
        sidebar_content.append(&conv_scroll);

        let menu_btn = MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&super::dialogs::app_menu_model())
            .tooltip_text("Menu")
            .build();

        let sidebar_header = adw::HeaderBar::new();
        sidebar_header.set_title_widget(Some(&adw::WindowTitle::new("Chats", "")));
        sidebar_header.pack_end(&menu_btn);

        let sidebar_view = adw::ToolbarView::new();
        sidebar_view.add_top_bar(&sidebar_header);
        sidebar_view.set_content(Some(&sidebar_content));
        let sidebar_page = adw::NavigationPage::new(&sidebar_view, "Chats");

        // ===================================================================
        // Content (chat) page
        // ===================================================================
        let back_btn = Button::from_icon_name("go-previous-symbolic");
        back_btn.add_css_class("flat");
        back_btn.set_tooltip_text(Some("Back to conversations"));
        back_btn.set_visible(false);

        let header_avatar = adw::Avatar::new(32, Some(""), true);
        let header_title = adw::WindowTitle::new("", "");
        let title_box = Box::new(Orientation::Horizontal, 10);
        title_box.set_valign(Align::Center);
        title_box.append(&header_avatar);
        title_box.append(&header_title);

        let info_btn = Button::from_icon_name("dialog-information-symbolic");
        info_btn.add_css_class("flat");
        info_btn.set_tooltip_text(Some("Conversation info"));

        let chat_menu_btn = MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&super::dialogs::app_menu_model())
            .tooltip_text("Menu")
            .build();

        let chat_header = adw::HeaderBar::new();
        chat_header.pack_start(&back_btn);
        chat_header.set_title_widget(Some(&title_box));
        chat_header.pack_end(&info_btn);
        chat_header.pack_end(&chat_menu_btn);

        // Messages
        let messages = ListBox::new();
        messages.set_selection_mode(gtk4::SelectionMode::None);
        let message_scroll = scrolled(&messages);
        // Keep long lines readable on wide windows.
        let clamp = adw::Clamp::builder()
            .maximum_size(760)
            .tightening_threshold(600)
            .child(&message_scroll)
            .build();

        let chat_status = ChatStatusWidget::new();

        let message_stack = Stack::new();
        message_stack.set_vexpand(true);
        message_stack.add_named(&chat_status.stack, Some("sync"));
        message_stack.add_named(&clamp, Some("messages"));

        // Empty state
        let empty = adw::StatusPage::builder()
            .icon_name("io.github.zalogtk-symbolic")
            .title("ZaloGTK")
            .description("Select a conversation to start chatting")
            .build();

        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&message_stack, Some("chat"));

        // ===================================================================
        // Composer (bottom bar of the chat page)
        // ===================================================================
        let entry = Entry::new();
        entry.set_placeholder_text(Some("Type a message…"));
        entry.set_hexpand(true);

        // Reply banner (hidden by default)
        let reply_banner = Box::new(Orientation::Horizontal, 8);
        reply_banner.add_css_class("reply-banner");
        reply_banner.set_visible(false);

        let reply_icon = Label::new(Some("⮩"));
        reply_icon.add_css_class("dim-label");

        let reply_label = Label::new(None);
        reply_label.set_hexpand(true);
        reply_label.set_halign(Align::Start);
        reply_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);

        let reply_close = Button::from_icon_name("window-close-symbolic");
        reply_close.add_css_class("flat");
        reply_close.add_css_class("circular");
        reply_close.set_tooltip_text(Some("Cancel reply"));

        reply_banner.append(&reply_icon);
        reply_banner.append(&reply_label);
        reply_banner.append(&reply_close);

        // Pending attachments (clipboard images)
        let pending_box = Box::new(Orientation::Horizontal, 8);
        let pending_scroll = ScrolledWindow::builder()
            .child(&pending_box)
            .hscrollbar_policy(gtk4::PolicyType::Automatic)
            .vscrollbar_policy(gtk4::PolicyType::Never)
            .visible(false)
            .build();

        // Attachment button
        let attachment_btn = Button::from_icon_name("attachment-symbolic");
        attachment_btn.add_css_class("flat");
        attachment_btn.set_tooltip_text(Some("Attach file or photo"));

        // Sticker button & popover
        let sticker_btn = Button::from_icon_name("face-smile-symbolic");
        sticker_btn.add_css_class("flat");
        sticker_btn.set_tooltip_text(Some("Stickers"));

        let sticker_popover = gtk4::Popover::new();
        sticker_popover.set_parent(&sticker_btn);
        sticker_popover.set_autohide(true);

        let popover_box = Box::new(Orientation::Vertical, 6);
        popover_box.set_size_request(280, 320);
        popover_box.set_margin_top(8);
        popover_box.set_margin_bottom(8);
        popover_box.set_margin_start(8);
        popover_box.set_margin_end(8);

        let sticker_search = gtk4::SearchEntry::new();
        sticker_search.set_placeholder_text(Some("Search stickers…"));

        let sticker_grid = gtk4::FlowBox::new();
        sticker_grid.set_selection_mode(gtk4::SelectionMode::None);
        sticker_grid.set_max_children_per_line(4);
        sticker_grid.set_min_children_per_line(4);

        let sticker_scroll = ScrolledWindow::builder()
            .child(&sticker_grid)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .build();

        popover_box.append(&sticker_search);
        popover_box.append(&sticker_scroll);
        sticker_popover.set_child(Some(&popover_box));

        // Send button
        let send = Button::from_icon_name("mail-send-symbolic");
        send.add_css_class("suggested-action");
        send.add_css_class("circular");
        send.set_tooltip_text(Some("Send"));

        let composer = Box::new(Orientation::Horizontal, 8);
        composer.append(&attachment_btn);
        composer.append(&sticker_btn);
        composer.append(&entry);
        composer.append(&send);

        let composer_bar = Box::new(Orientation::Vertical, 8);
        composer_bar.add_css_class("composer-bar");
        composer_bar.append(&reply_banner);
        composer_bar.append(&pending_scroll);
        composer_bar.append(&composer);

        // ===================================================================
        // Assemble the chat page
        // ===================================================================
        let chat_view = adw::ToolbarView::new();
        chat_view.add_top_bar(&chat_header);
        chat_view.set_content(Some(&stack));
        chat_view.add_bottom_bar(&composer_bar);
        let content_page = adw::NavigationPage::new(&chat_view, "Conversation");

        // ===================================================================
        // Split view + toast overlay + adaptive breakpoint
        // ===================================================================
        let split = adw::NavigationSplitView::builder()
            .sidebar(&sidebar_page)
            .content(&content_page)
            .min_sidebar_width(280.0)
            .max_sidebar_width(400.0)
            .sidebar_width_unit(adw::LengthUnit::Px)
            .build();

        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_child(Some(&split));
        window.set_content(Some(&toast_overlay));

        // Narrow windows collapse the sidebar; the back button in the chat
        // header returns to it.
        let bp_condition =
            adw::BreakpointCondition::parse(NARROW_BREAKPOINT).expect("valid breakpoint condition");
        let bp = adw::Breakpoint::new(bp_condition);
        {
            let split = split.clone();
            bp.connect_apply(move |_| split.set_collapsed(true));
        }
        {
            let split = split.clone();
            bp.connect_unapply(move |_| split.set_collapsed(false));
        }
        window.add_breakpoint(bp);

        {
            let back_btn = back_btn.clone();
            split.connect_collapsed_notify(move |s| {
                back_btn.set_visible(s.is_collapsed());
            });
        }
        back_btn.set_visible(split.is_collapsed());

        window.present();
        Self {
            window,
            split,
            back_btn,
            header_avatar,
            header_title,
            info_btn,
            toast_overlay,
            conversations,
            search,
            stack,
            message_stack,
            messages,
            message_scroll,
            entry,
            send,
            attachment_btn,
            sticker_btn,
            sticker_popover,
            sticker_search,
            sticker_grid,
            reply_banner,
            reply_label,
            reply_close,
            pending_box,
            pending_scroll,
            chat_status,
        }
    }

    /// Show a toast notification (replaces the old status bar).
    pub fn set_status(&self, text: Option<String>) {
        if let Some(t) = text {
            let toast = adw::Toast::new(&t);
            toast.set_timeout(5);
            self.toast_overlay.add_toast(toast);
        }
    }

    /// Show a conversation in the chat header (avatar initials + title).
    pub fn set_chat_header(&self, name: &str, subtitle: &str) {
        self.header_title.set_title(name);
        self.header_title.set_subtitle(subtitle);
        self.header_avatar.set_text(Some(name));
    }

    pub fn clear_rows(list: &ListBox) {
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
    }
}

fn scrolled<T: IsA<gtk4::Widget>>(child: &T) -> ScrolledWindow {
    ScrolledWindow::builder()
        .child(child)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build()
}
