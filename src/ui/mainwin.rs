//! The main window: conversation sidebar, chat view, composer.

use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Button, Entry, HeaderBar, Label, ListBox, Orientation,
    ScrolledWindow, Stack,
};
use zca_rust::ThreadType;

use crate::ui::chat_status::ChatStatusWidget;

pub struct MainUi {
    pub conversations: ListBox,
    pub search: gtk4::SearchEntry,
    pub stack: Stack,
    pub message_stack: Stack,
    pub chat_title: Label,
    pub chat_subtitle: Label,
    pub messages: ListBox,
    pub message_scroll: ScrolledWindow,
    pub entry: Entry,
    pub send: Button,
    pub attachment_btn: Button,
    pub status: Label,
    pub spinner: gtk4::Spinner,
    pub chat_status: ChatStatusWidget,
}

impl MainUi {
    pub fn new(app: &gtk4::Application) -> Self {
        let window = ApplicationWindow::builder()
            .application(app)
            .title("ZaloGTK")
            .default_width(1080)
            .default_height(720)
            .build();

        // Use a custom header bar for better integration
        let header_bar = HeaderBar::new();
        header_bar.set_title_widget(Some(&Label::new(Some("ZaloGTK"))));
        header_bar.set_show_title_buttons(true);
        window.set_titlebar(Some(&header_bar));

        // ===================================================================
        // Global status bar (top-level notices)
        // ===================================================================
        let status = Label::new(None);
        status.set_halign(Align::Start);
        status.add_css_class("dim-label");
        status.set_margin_start(8);
        status.set_margin_end(8);
        status.set_margin_top(4);
        status.set_margin_bottom(4);
        status.set_visible(false);

        // Global spinner for the status bar
        let spinner = gtk4::Spinner::new();
        spinner.set_size_request(16, 16);
        spinner.set_margin_end(8);
        spinner.set_visible(false);

        // Status bar container
        let status_bar = gtk4::Box::new(Orientation::Horizontal, 8);
        status_bar.set_margin_start(8);
        status_bar.set_margin_end(8);
        status_bar.set_margin_top(4);
        status_bar.set_margin_bottom(4);
        status_bar.append(&spinner);
        status_bar.append(&status);

        // ===================================================================
        // Sidebar
        // ===================================================================
        let conversations = ListBox::new();
        conversations.add_css_class("navigation-sidebar");
        conversations.add_css_class("sidebar-list");
        conversations.set_selection_mode(gtk4::SelectionMode::Single);

        let conv_scroll = scrolled(&conversations);
        conv_scroll.set_hexpand(false);
        conv_scroll.set_size_request(280, -1);

        let sidebar_label = Label::new(Some("Chats"));
        sidebar_label.add_css_class("heading");
        sidebar_label.add_css_class("title-4");
        sidebar_label.set_halign(Align::Start);
        sidebar_label.set_margin_top(8);
        sidebar_label.set_margin_bottom(4);
        sidebar_label.set_margin_start(12);
        sidebar_label.set_margin_end(12);

        // Search
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search chats…"));
        search.set_margin_start(12);
        search.set_margin_end(12);
        search.set_margin_bottom(8);

        let sidebar = gtk4::Box::new(Orientation::Vertical, 0);
        sidebar.append(&sidebar_label);
        sidebar.append(&search);
        sidebar.append(&conv_scroll);

        // ===================================================================
        // Chat Area
        // ===================================================================

        // Header with conversation info
        let chat_title = Label::new(None);
        chat_title.add_css_class("title-3");
        chat_title.set_halign(Align::Start);
        chat_title.set_ellipsize(gtk4::pango::EllipsizeMode::End);

        let chat_subtitle = Label::new(None);
        chat_subtitle.add_css_class("dim-label");
        chat_subtitle.set_halign(Align::Start);
        chat_subtitle.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        chat_subtitle.set_visible(false);

        let header_box = gtk4::Box::new(Orientation::Vertical, 2);
        header_box.set_margin_top(8);
        header_box.set_margin_bottom(8);
        header_box.set_margin_start(16);
        header_box.set_margin_end(16);
        header_box.append(&chat_title);
        header_box.append(&chat_subtitle);

        // Messages
        let messages = ListBox::new();
        messages.add_css_class("messages");
        messages.add_css_class("chat-messages");
        messages.set_selection_mode(gtk4::SelectionMode::None);
        let message_scroll = scrolled(&messages);
        message_scroll.add_css_class("message-scroll");

        // Chat Status Widget
        let chat_status = ChatStatusWidget::new();

        // Message area stack
        let message_stack = Stack::new();
        message_stack.set_vexpand(true);
        message_stack.add_named(&chat_status.stack, Some("sync"));
        message_stack.add_named(&message_scroll, Some("messages"));

        // Composer
        let entry = Entry::new();
        entry.set_placeholder_text(Some("Type a message…"));
        entry.set_hexpand(true);
        entry.add_css_class("composer-entry");

        // Attachment button
        let attachment_btn = Button::from_icon_name("attachment-symbolic");
        attachment_btn.add_css_class("flat");
        attachment_btn.add_css_class("composer-action");
        attachment_btn.set_tooltip_text(Some("Attach file"));

        // Send button
        let send = Button::with_label("Send");
        send.add_css_class("suggested-action");
        send.add_css_class("composer-send");

        let composer = gtk4::Box::new(Orientation::Horizontal, 8);
        composer.add_css_class("composer");
        composer.set_margin_top(8);
        composer.set_margin_bottom(8);
        composer.set_margin_start(16);
        composer.set_margin_end(16);
        composer.append(&attachment_btn);
        composer.append(&entry);
        composer.append(&send);

        // Chat container: header + messages + composer
        let chat_area = gtk4::Box::new(Orientation::Vertical, 0);
        chat_area.append(&header_box);
        chat_area.append(&message_stack);
        chat_area.append(&composer);

        // Empty state
        let empty = gtk4::Box::new(Orientation::Vertical, 0);
        empty.set_halign(Align::Center);
        empty.set_valign(Align::Center);
        empty.set_hexpand(true);
        empty.set_vexpand(true);

        let empty_icon = Label::new(Some("💬"));
        empty_icon.add_css_class("empty-icon");
        empty_icon.add_css_class("heading");
        empty_icon.set_margin_bottom(8);

        let empty_label = Label::new(Some("Select a conversation to start chatting"));
        empty_label.add_css_class("dim-label");
        empty_label.add_css_class("empty-label");

        empty.append(&empty_icon);
        empty.append(&empty_label);

        // Main stack: empty or chat_area
        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&chat_area, Some("chat"));

        // ===================================================================
        // Window Layout
        // ===================================================================
        let paned = gtk4::Paned::new(Orientation::Horizontal);
        paned.set_start_child(Some(&sidebar));
        paned.set_end_child(Some(&stack));
        paned.set_position(280);
        paned.set_wide_handle(true);
        paned.set_vexpand(true);

        let root = gtk4::Box::new(Orientation::Vertical, 0);
        root.append(&status_bar);
        root.append(&paned);
        window.set_child(Some(&root));

        window.present();
        Self {
            conversations,
            search,
            stack,
            message_stack,
            chat_title,
            chat_subtitle,
            messages,
            message_scroll,
            entry,
            send,
            attachment_btn,
            status,
            spinner,
            chat_status,
        }
    }

    pub fn set_status(&self, text: Option<String>) {
        match text {
            Some(t) => {
                self.status.set_text(&t);
                self.status.set_visible(true);
            }
            None => self.status.set_visible(false),
        }
    }

    pub fn set_chat_info(&self, title: Option<&str>, subtitle: Option<&str>) {
        self.chat_title.set_text(title.unwrap_or(""));
        if let Some(sub) = subtitle {
            self.chat_subtitle.set_text(sub);
            self.chat_subtitle.set_visible(true);
        } else {
            self.chat_subtitle.set_visible(false);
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

/// One conversation in the sidebar / one thread in state.
#[derive(Clone, Debug, PartialEq)]
pub struct Conversation {
    pub thread_id: String,
    pub thread_type: ThreadType,
    pub name: String,
    /// Last activity, unix ms (0 = no messages yet).
    pub last_ts: i64,
    pub preview: String,
    pub is_self: bool,
    /// Messages not read yet (client-side counter).
    pub unread: usize,
}

pub type DisplayNames = HashMap<String, String>;
