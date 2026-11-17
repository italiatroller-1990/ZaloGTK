//! The main window: conversation sidebar, chat view, composer.

use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Button, Entry, Label, ListBox, Orientation, ScrolledWindow, Stack,
};
use zca_rust::ThreadType;

use crate::ui::chat_status::ChatStatusWidget;

pub struct MainUi {
    pub conversations: ListBox,
    pub search: gtk4::SearchEntry,
    pub stack: Stack,
    pub message_stack: Stack,
    pub chat_title: Label,
    pub messages: ListBox,
    pub message_scroll: ScrolledWindow,
    pub entry: Entry,
    pub send: Button,
    pub status: Label,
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

        let status = Label::new(None);
        status.set_halign(Align::Start);
        status.add_css_class("dim-label");
        status.set_margin_start(8);
        status.set_visible(false);

        let conversations = ListBox::new();
        conversations.add_css_class("navigation-sidebar");
        let conv_scroll = scrolled(&conversations);
        conv_scroll.set_hexpand(false);
        conv_scroll.set_size_request(240, -1); // Slightly narrower for tiling WMs

        let sidebar_label = Label::new(Some("Chats"));
        sidebar_label.add_css_class("heading");
        sidebar_label.set_halign(Align::Start);
        sidebar_label.set_margin_top(8);
        sidebar_label.set_margin_bottom(4);
        sidebar_label.set_margin_start(8);
        sidebar_label.set_margin_end(8);

        // Search narrows the list; also the way to find a friend to start a
        // brand-new chat with (sending them a message creates the thread).
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search chats…"));
        search.set_margin_start(8);
        search.set_margin_end(8);
        search.set_margin_bottom(6);

        let sidebar = gtk4::Box::new(Orientation::Vertical, 0);
        sidebar.append(&sidebar_label);
        sidebar.append(&search);
        sidebar.append(&conv_scroll);

        // ---- chat area ----
        let chat_title = Label::new(None);
        chat_title.add_css_class("title-3");
        chat_title.set_halign(Align::Start);
        chat_title.set_margin_top(8);
        chat_title.set_margin_bottom(8);
        chat_title.set_margin_start(12);

        let messages = ListBox::new();
        messages.add_css_class("messages");
        messages.set_selection_mode(gtk4::SelectionMode::None);
        let message_scroll = scrolled(&messages);

        let entry = Entry::new();
        entry.set_placeholder_text(Some("Message…"));
        entry.set_hexpand(true);

        let send = Button::with_label("Send");
        send.add_css_class("suggested-action");

        let entry2 = entry.clone();
        let header = gtk4::Box::new(Orientation::Horizontal, 8);
        header.append(&chat_title);

        let composer = gtk4::Box::new(Orientation::Horizontal, 6);
        composer.set_margin_top(8);
        composer.set_margin_bottom(8);
        composer.set_margin_start(8);
        composer.set_margin_end(8);
        composer.append(&entry2);
        composer.append(&send);

        // Chat status widget for sync prompts
        let chat_status = ChatStatusWidget::new();

        // Message area stack: shows sync status or messages
        let message_stack = Stack::new();
        message_stack.set_vexpand(true);
        message_stack.add_named(&chat_status.stack, Some("sync"));
        message_stack.add_named(&message_scroll, Some("messages"));

        // Chat container: header + message area + composer (always shown together)
        let chat_area = gtk4::Box::new(Orientation::Vertical, 0);
        chat_area.append(&header);
        chat_area.append(&message_stack);
        chat_area.append(&composer);

        let empty = Label::new(Some("Select a conversation"));
        empty.add_css_class("dim-label");

        // Main stack: shows empty or chat_area
        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&chat_area, Some("chat"));

        let paned = gtk4::Paned::new(Orientation::Horizontal);
        paned.set_start_child(Some(&sidebar));
        paned.set_end_child(Some(&stack));
        paned.set_position(260); // Match sidebar width for consistent layout
        paned.set_wide_handle(true);
        paned.set_vexpand(true);

        let root = gtk4::Box::new(Orientation::Vertical, 0);
        root.append(&status);
        root.append(&paned);
        window.set_child(Some(&root));

        window.present();
        Self {
            conversations,
            search,
            stack,
            message_stack,
            chat_title,
            messages,
            message_scroll,
            entry,
            send,
            status,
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
