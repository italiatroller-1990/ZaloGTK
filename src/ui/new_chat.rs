//! The New Chat / New Group dialog.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Box, Button, CheckButton, Entry, Label, ListBox, Orientation};
use libadwaita as adw;
use zca_rust::UserBasic;

use super::avatars::AvatarStore;
use crate::event::UiEvent;

/// A dialog that can look up a phone number and create direct or group chats.
pub struct NewChatDialog {
    dialog: gtk4::Window,
    lookup_status: Label,
    start_chat_btn: Button,
    request_btn: Button,
    group_status: Label,
    group_name: Entry,
    member_checks: Rc<RefCell<HashMap<String, CheckButton>>>,
    member_list: ListBox,
    avatars: Rc<RefCell<AvatarStore>>,
    lookup_avatar: adw::Avatar,
    create_btn: Button,
    found_user: Rc<RefCell<Option<UserBasic>>>,
    avatar_path: Rc<RefCell<Option<PathBuf>>>,
    tx: crate::session_scope::Sender,
}

impl NewChatDialog {
    /// Build and show the dialog. `friends` is the complete list returned by
    /// Zalo's `get_all_friends` endpoint.
    pub fn new(
        parent: &adw::ApplicationWindow,
        friends: &HashMap<String, String>,
        avatars: Rc<RefCell<AvatarStore>>,
        tx: crate::session_scope::Sender,
    ) -> Self {
        let dialog = gtk4::Window::builder()
            .title("New Chat / New Group")
            .transient_for(parent)
            .modal(true)
            .default_width(460)
            .default_height(520)
            .build();

        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&adw::WindowTitle::new("New Chat", "")));
        let close_btn = Button::from_icon_name("window-close-symbolic");
        close_btn.add_css_class("flat");
        header.pack_end(&close_btn);
        // The header is the client-side title bar; without this the window
        // would show both the WM decorations and the header bar.
        dialog.set_titlebar(Some(&header));

        let content = Box::new(Orientation::Vertical, 0);
        content.set_spacing(12);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        dialog.set_child(Some(&content));
        let dialog_close = dialog.clone();
        close_btn.connect_clicked(move |_| dialog_close.close());

        let notebook = gtk4::Notebook::new();
        notebook.set_vexpand(true);

        // ---- Direct chat / phone lookup ----
        let direct = Box::new(Orientation::Vertical, 10);
        direct.set_margin_top(12);
        direct.set_margin_bottom(12);
        direct.set_margin_start(12);
        direct.set_margin_end(12);

        let phone = Entry::new();
        phone.set_placeholder_text(Some("Phone number"));
        phone.set_input_purpose(gtk4::InputPurpose::Phone);
        let lookup_btn = Button::with_label("Find user");
        let lookup_status = Label::new(Some("Enter a phone number to find a Zalo user."));
        lookup_status.set_wrap(true);
        lookup_status.set_xalign(0.0);

        let phone_row = Box::new(Orientation::Horizontal, 8);
        phone_row.append(&phone);
        phone_row.append(&lookup_btn);

        let start_chat_btn = Button::with_label("Start chat");
        start_chat_btn.add_css_class("suggested-action");
        start_chat_btn.set_visible(false);
        let request_btn = Button::with_label("Send friend request");
        request_btn.set_visible(false);
        let request_message = Entry::new();
        request_message.set_placeholder_text(Some("Friend request message (optional)"));
        request_message.set_visible(false);

        direct.append(&phone_row);
        let lookup_avatar = adw::Avatar::new(40, None::<&str>, true);
        lookup_avatar.set_visible(false);
        direct.append(&lookup_avatar);
        direct.append(&lookup_status);
        direct.append(&start_chat_btn);
        direct.append(&request_message);
        direct.append(&request_btn);
        notebook.append_page(&direct, Some(&Label::new(Some("New Chat"))));

        // ---- Group creation ----
        let group = Box::new(Orientation::Vertical, 10);
        group.set_margin_top(12);
        group.set_margin_bottom(12);
        group.set_margin_start(12);
        group.set_margin_end(12);

        let group_name = Entry::new();
        group_name.set_placeholder_text(Some("Group name (optional)"));

        let member_list = ListBox::new();
        member_list.set_selection_mode(gtk4::SelectionMode::None);
        let member_scroll = gtk4::ScrolledWindow::builder()
            .child(&member_list)
            .vexpand(true)
            .build();

        let member_checks = Rc::new(RefCell::new(HashMap::new()));

        let avatar_path = Rc::new(RefCell::new(None));
        let avatar_btn = Button::with_label("Choose group avatar…");
        let create_btn = Button::with_label("Create group");
        create_btn.add_css_class("suggested-action");
        let group_status = Label::new(Some("Select at least one friend."));
        group_status.set_wrap(true);
        group_status.set_xalign(0.0);

        group.append(&group_name);
        group.append(&member_scroll);
        group.append(&avatar_btn);
        group.append(&create_btn);
        group.append(&group_status);
        notebook.append_page(&group, Some(&Label::new(Some("New Group"))));

        content.append(&notebook);

        let tx_lookup = tx.clone();
        let phone_entry = phone.clone();
        lookup_btn.connect_clicked(move |_| {
            let number = phone_entry.text().trim().to_string();
            if !number.is_empty() {
                let _ = tx_lookup.unbounded_send(UiEvent::FindUser { phone: number });
            }
        });
        phone.connect_activate(move |_| lookup_btn.emit_clicked());

        let found_user = Rc::new(RefCell::new(None));
        let this = Self {
            dialog,
            lookup_status,
            start_chat_btn,
            request_btn,
            group_status,
            group_name,
            member_checks,
            member_list,
            avatars,
            lookup_avatar,
            create_btn,
            found_user,
            avatar_path,
            tx,
        };

        this.refresh_friends(friends);

        // The lookup result fills these buttons when the event arrives.
        let tx_start = this.tx.clone();
        let found_user = this.found_user.clone();
        this.start_chat_btn.connect_clicked(move |_| {
            if let Some(user) = found_user.borrow().clone() {
                let name = user.name().unwrap_or("Zalo user").to_string();
                let _ = tx_start.unbounded_send(UiEvent::OpenDirect {
                    uid: user.uid,
                    name,
                });
            }
        });

        let tx_request = this.tx.clone();
        let found_user = this.found_user.clone();
        this.request_btn.connect_clicked(move |_| {
            if let Some(user) = found_user.borrow().clone() {
                let _ = tx_request.unbounded_send(UiEvent::SendFriendRequest {
                    uid: user.uid,
                    message: request_message.text().to_string(),
                });
            }
        });

        let tx_create = this.tx.clone();
        let member_checks = this.member_checks.clone();
        let group_name = this.group_name.clone();
        let group_status = this.group_status.clone();
        let avatar_path = this.avatar_path.clone();
        this.create_btn.connect_clicked(move |_| {
            let members: Vec<String> = member_checks
                .borrow()
                .iter()
                .filter(|(_, check)| check.is_active())
                .map(|(uid, _)| uid.clone())
                .collect();
            if members.is_empty() {
                group_status.set_text("Select at least one friend for the group.");
                return;
            }
            let name = group_name.text().trim().to_string();
            let _ = tx_create.unbounded_send(UiEvent::CreateGroup {
                name: if name.is_empty() { None } else { Some(name) },
                members,
                avatar_path: avatar_path.borrow().clone(),
            });
        });

        // Avatar selection is optional.
        let avatar_path = this.avatar_path.clone();
        avatar_btn.connect_clicked(move |_| {
            let picker = gtk4::FileDialog::builder()
                .title("Choose Group Avatar")
                .modal(true)
                .build();
            let avatar_path = avatar_path.clone();
            picker.open(
                None::<&gtk4::Window>,
                gtk4::gio::Cancellable::NONE,
                move |result| {
                    if let Ok(file) = result {
                        *avatar_path.borrow_mut() = file.path();
                    }
                },
            );
        });

        this.dialog.present();
        this
    }

    /// The underlying GTK dialog.
    pub fn dialog(&self) -> &gtk4::Window {
        &self.dialog
    }

    /// Show the result of a phone lookup.
    pub fn refresh_friends(&self, friends: &HashMap<String, String>) {
        let selected: std::collections::HashSet<String> = self
            .member_checks
            .borrow()
            .iter()
            .filter(|(_, check)| check.is_active())
            .map(|(uid, _)| uid.clone())
            .collect();
        self.member_list.remove_all();
        let mut checks = self.member_checks.borrow_mut();
        checks.clear();
        let mut entries: Vec<_> = friends.iter().collect();
        entries.sort_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(b.0)));
        for (uid, name) in entries {
            let check = CheckButton::with_label(name);
            check.set_hexpand(true);
            check.set_active(selected.contains(uid));
            let identity = Box::new(Orientation::Horizontal, 8);
            identity.append(&AvatarStore::widget(&self.avatars, uid, name, 32));
            identity.append(&check);
            let row = gtk4::ListBoxRow::builder()
                .child(&identity)
                .activatable(false)
                .build();
            row.set_widget_name(uid);
            self.member_list.append(&row);
            checks.insert(uid.clone(), check);
        }
    }

    pub fn set_lookup_result(&self, user: Option<UserBasic>) {
        *self.found_user.borrow_mut() = user.clone();
        self.start_chat_btn.set_visible(user.is_some());
        self.request_btn.set_visible(user.is_some());
        self.lookup_avatar.set_visible(user.is_some());
        match user {
            Some(user) => {
                self.lookup_avatar
                    .set_text(Some(user.name().unwrap_or("Zalo user")));
                AvatarStore::bind(&self.avatars, &self.lookup_avatar, &user.uid);
                self.lookup_status.set_text(&format!(
                    "Found {} (uid {})",
                    user.name().unwrap_or("Zalo user"),
                    user.uid
                ));
            }
            None => {
                self.lookup_status
                    .set_text("No Zalo account was found for that number.");
            }
        }
    }

    /// Show an error or progress message.
    pub fn set_status(&self, text: &str) {
        self.lookup_status.set_text(text);
        self.group_status.set_text(text);
    }

    /// Disable the dialog's action buttons while a request is running.
    pub fn set_busy(&self, busy: bool) {
        self.start_chat_btn.set_sensitive(!busy);
        self.request_btn.set_sensitive(!busy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_picker_refreshes_contacts_and_keeps_checked_members() {
        crate::ui::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let app = gtk4::Application::new(
                Some("io.github.zalogtk.tests.members"),
                gtk4::gio::ApplicationFlags::NON_UNIQUE,
            );
            app.register(None::<&gtk4::gio::Cancellable>).unwrap();
            let parent = adw::ApplicationWindow::builder().application(&app).build();
            let (tx, _rx) = futures_channel::mpsc::unbounded();
            let avatars = AvatarStore::new(rt.handle().clone());
            let dialog = NewChatDialog::new(&parent, &HashMap::new(), avatars, tx.into());
            let mut friends = HashMap::from([("1".into(), "Alice".into())]);
            dialog.refresh_friends(&friends);
            dialog.member_checks.borrow()["1"].set_active(true);
            friends.insert("2".into(), "Bob".into());
            dialog.refresh_friends(&friends);
            assert_eq!(dialog.member_checks.borrow().len(), 2);
            assert!(dialog.member_checks.borrow()["1"].is_active());
            assert!(!dialog.member_checks.borrow()["2"].is_active());
            dialog.dialog.close();
            parent.destroy();
        });
    }
}
