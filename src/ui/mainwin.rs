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

/// The emoji picker: a fixed, small set that needs no network or font magic.
const EMOJIS: &[&str] = &[
    "😀", "😄", "😅", "🤣", "🙂", "😉", "😍", "🥰", "😘", "😗", "😜", "🤪", "🤗", "🤔", "🤨", "😐",
    "😴", "😭", "😤", "😠", "🥺", "😱", "🤯", "🥳", "👍", "👎", "👌", "✌️", "🤝", "🙏", "💪", "👏",
    "❤️", "💔", "✨", "🎉", "🔥", "💯", "⭐", "🌈", "☕", "🍚", "🍜", "🍻", "🎂", "🌸", "🌻", "🌍",
];

pub struct MainUi {
    pub window: adw::ApplicationWindow,
    pub split: adw::NavigationSplitView,
    pub back_btn: Button,
    pub header_avatar: adw::Avatar,
    pub header_title: adw::WindowTitle,
    pub info_btn: Button,
    pub toast_overlay: adw::ToastOverlay,
    pub conversations: ListBox,
    pub new_chat_btn: Button,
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
    pub sticker_status: Label,
    pub sticker_spinner: gtk4::Spinner,
    pub sticker_retry: Button,
    pub reply_banner: Box,
    pub reply_label: Label,
    pub reply_close: Button,
    /// In-conversation message search (hidden until the header button or
    /// Ctrl+Shift+F opens it).
    pub chat_search_btn: Button,
    pub chat_search_revealer: gtk4::Revealer,
    pub chat_search: gtk4::SearchEntry,
    pub search_status: Label,
    pub search_results: ListBox,
    pub search_scroll: ScrolledWindow,
    pub older_btn: Button,
    pub newer_btn: Button,
    pub latest_btn: Button,
    pub history_label: Label,
    /// The history paging row (label + Older/Newer/Latest); hidden entirely
    /// while the user reads the newest messages.
    pub history_controls: Box,
    /// Emoji picker button (small static grid next to the stickers).
    pub emoji_btn: Button,
    pub emoji_popover: gtk4::Popover,
    pub emoji_grid: gtk4::FlowBox,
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

        let new_chat_btn = Button::from_icon_name("list-add-symbolic");
        new_chat_btn.set_tooltip_text(Some("New chat or group"));

        let sidebar_header = adw::HeaderBar::new();
        sidebar_header.set_title_widget(Some(&adw::WindowTitle::new("Chats", "")));
        sidebar_header.pack_start(&new_chat_btn);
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

        let chat_search_btn = Button::from_icon_name("loupe-symbolic");
        chat_search_btn.add_css_class("flat");
        chat_search_btn.set_tooltip_text(Some("Search in conversation"));

        let chat_search = gtk4::SearchEntry::new();
        chat_search.set_placeholder_text(Some("Search saved messages…"));
        chat_search.set_search_delay(300);
        let search_status = Label::new(None);
        search_status.set_xalign(0.0);
        let search_results = ListBox::new();
        search_results.set_selection_mode(gtk4::SelectionMode::None);
        let search_scroll = ScrolledWindow::builder()
            .child(&search_results)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .max_content_height(240)
            .propagate_natural_height(true)
            .visible(false)
            .build();
        let search_box = Box::new(Orientation::Vertical, 6);
        search_box.append(&chat_search);
        search_box.append(&search_status);
        search_box.append(&search_scroll);
        let chat_search_revealer = gtk4::Revealer::builder()
            .child(&search_box)
            .transition_type(gtk4::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .build();

        let chat_menu_btn = MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&super::dialogs::app_menu_model())
            .tooltip_text("Menu")
            .build();

        let chat_header = adw::HeaderBar::new();
        chat_header.pack_start(&back_btn);
        chat_header.set_title_widget(Some(&title_box));
        chat_header.pack_end(&chat_menu_btn);
        chat_header.pack_end(&info_btn);
        chat_header.pack_end(&chat_search_btn);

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
        message_stack.add_named(&chat_status.stack, Some("status"));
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
        let sticker_btn = Button::from_icon_name("sticker-symbolic");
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
        sticker_search.set_search_delay(300);
        let sticker_spinner = gtk4::Spinner::new();
        sticker_spinner.set_visible(false);
        let sticker_status = Label::new(Some("Search for stickers to get started"));
        sticker_status.set_wrap(true);
        let sticker_retry = Button::with_label("Retry");
        sticker_retry.set_visible(false);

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
        popover_box.append(&sticker_spinner);
        popover_box.append(&sticker_status);
        popover_box.append(&sticker_retry);
        popover_box.append(&sticker_scroll);
        sticker_popover.set_child(Some(&popover_box));

        // Emoji button: a small static grid of common emoji, inserted at the
        // composer cursor.
        let emoji_btn = Button::from_icon_name("face-smile-symbolic");
        emoji_btn.add_css_class("flat");
        emoji_btn.set_tooltip_text(Some("Emoji"));

        let emoji_popover = gtk4::Popover::new();
        emoji_popover.set_parent(&emoji_btn);
        emoji_popover.set_autohide(true);
        let emoji_grid = gtk4::FlowBox::new();
        emoji_grid.set_selection_mode(gtk4::SelectionMode::None);
        emoji_grid.set_max_children_per_line(8);
        emoji_grid.set_min_children_per_line(8);
        emoji_grid.set_margin_top(8);
        emoji_grid.set_margin_bottom(8);
        emoji_grid.set_margin_start(8);
        emoji_grid.set_margin_end(8);
        for emoji in EMOJIS {
            let btn = Button::new();
            btn.set_label(emoji);
            btn.add_css_class("flat");
            btn.set_tooltip_text(Some(*emoji));
            emoji_grid.append(&btn);
        }
        let emoji_scroll = ScrolledWindow::builder()
            .child(&emoji_grid)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .max_content_height(240)
            .propagate_natural_height(true)
            .build();
        emoji_popover.set_child(Some(&emoji_scroll));

        // Send button
        let send = Button::from_icon_name("mail-send-symbolic");
        send.add_css_class("suggested-action");
        send.add_css_class("circular");
        send.set_tooltip_text(Some("Send"));

        let composer = Box::new(Orientation::Horizontal, 8);
        composer.append(&attachment_btn);
        composer.append(&sticker_btn);
        composer.append(&emoji_btn);
        composer.append(&entry);
        composer.append(&send);

        let composer_bar = Box::new(Orientation::Vertical, 8);
        composer_bar.add_css_class("composer-bar");
        composer_bar.append(&reply_banner);
        composer_bar.append(&pending_scroll);
        composer_bar.append(&composer);
        let older_btn = Button::with_label("Older");
        let newer_btn = Button::with_label("Newer");
        let latest_btn = Button::with_label("Latest");
        for button in [&older_btn, &newer_btn, &latest_btn] {
            button.add_css_class("flat");
            button.add_css_class("pill");
        }
        older_btn.set_tooltip_text(Some("Load older messages"));
        newer_btn.set_tooltip_text(Some("Load newer saved messages"));
        let history_label = Label::new(None);
        history_label.set_hexpand(true);
        history_label.set_xalign(0.0);
        history_label.add_css_class("dim-label");
        let history_controls = Box::new(Orientation::Horizontal, 6);
        history_controls.append(&history_label);
        history_controls.append(&older_btn);
        history_controls.append(&newer_btn);
        history_controls.append(&latest_btn);
        composer_bar.prepend(&history_controls);

        // ===================================================================
        // Assemble the chat page
        // ===================================================================
        let chat_view = adw::ToolbarView::new();
        chat_view.add_top_bar(&chat_header);
        chat_view.add_top_bar(&chat_search_revealer);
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
            new_chat_btn,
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
            sticker_status,
            sticker_spinner,
            sticker_retry,
            reply_banner,
            reply_label,
            reply_close,
            chat_search_btn,
            chat_search_revealer,
            chat_search,
            search_status,
            search_results,
            search_scroll,
            older_btn,
            newer_btn,
            latest_btn,
            history_label,
            history_controls,
            emoji_btn,
            emoji_popover,
            emoji_grid,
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
