//! Application dialogs: about, preferences and the keyboard shortcuts window.
//! All are native libadwaita dialogs presented on the active window.

use gtk4::gio;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use zca_rust::ThreadType;

/// The AdwAboutDialog for ZaloGTK.
pub fn show_about(parent: Option<&impl IsA<gtk4::Widget>>) {
    let dialog = adw::AboutDialog::builder()
        .application_name("ZaloGTK")
        .application_icon("io.github.zalogtk")
        .developer_name("ZaloGTK contributors")
        .version(env!("CARGO_PKG_VERSION"))
        .comments("An unofficial, native GTK4/libadwaita client for Zalo. Not affiliated with Zalo Group.")
        .license_type(gtk4::License::Apache20)
        .website("https://github.com/italiatroller/ZaloGTK")
        .issue_url("https://github.com/italiatroller/ZaloGTK/issues")
        .build();
    dialog.present(parent);
}

/// The preferences dialog: appearance (light/dark follows the system unless
/// overridden) and where the local message cache lives.
pub fn show_preferences(parent: Option<&impl IsA<gtk4::Widget>>) {
    let dialog = adw::PreferencesDialog::new();

    let page = adw::PreferencesPage::builder().title("General").build();

    // Appearance: libadwaita's StyleManager already follows GNOME's light/dark
    // setting; the switch forces dark when on.
    let appearance = adw::PreferencesGroup::builder()
        .title("Appearance")
        .description("ZaloGTK follows the GNOME light/dark setting by default.")
        .build();
    let dark_row = adw::SwitchRow::builder().title("Dark style").build();
    let style_manager = adw::StyleManager::default();
    dark_row.set_active(matches!(
        style_manager.color_scheme(),
        adw::ColorScheme::ForceDark
    ));
    dark_row.connect_active_notify(move |row| {
        adw::StyleManager::default().set_color_scheme(if row.is_active() {
            adw::ColorScheme::ForceDark
        } else {
            adw::ColorScheme::Default
        });
    });
    appearance.add(&dark_row);
    page.add(&appearance);

    // Data: the SQLite message cache location (read-only information).
    let data = adw::PreferencesGroup::builder().title("Data").build();
    let cache_row = adw::ActionRow::builder()
        .title("Message cache")
        .subtitle(
            crate::store::data_dir()
                .join("accounts")
                .display()
                .to_string(),
        )
        .build();
    data.add(&cache_row);
    let downloads_row = adw::ActionRow::builder()
        .title("Saved attachments")
        .subtitle(crate::store::downloads_dir().display().to_string())
        .build();
    data.add(&downloads_row);
    page.add(&data);

    dialog.add(&page);
    dialog.present(parent);
}

/// The keyboard shortcuts window.
pub fn show_shortcuts(parent: Option<&impl IsA<gtk4::Widget>>) {
    let dialog = adw::ShortcutsDialog::new();

    let general = adw::ShortcutsSection::new(Some("General"));
    general.add(adw::ShortcutsItem::new("Preferences", "<Ctrl>,"));
    general.add(adw::ShortcutsItem::new("Keyboard shortcuts", "<Ctrl>?"));
    general.add(adw::ShortcutsItem::new("Close window", "<Ctrl>W"));
    general.add(adw::ShortcutsItem::new("Quit", "<Ctrl>Q"));
    dialog.add(general);

    let chat = adw::ShortcutsSection::new(Some("Conversation"));
    chat.add(adw::ShortcutsItem::new("Search conversations", "<Ctrl>F"));
    chat.add(adw::ShortcutsItem::new(
        "Search in conversation",
        "<Ctrl><Shift>F",
    ));
    dialog.add(chat);

    let composer = adw::ShortcutsSection::new(Some("Composer"));
    composer.add(adw::ShortcutsItem::new("Send message", "Enter"));
    composer.add(adw::ShortcutsItem::new("Attach clipboard image", "<Ctrl>V"));
    dialog.add(composer);

    dialog.present(parent);
}

/// The primary menu shared by both main-window menu buttons.
pub fn app_menu_model() -> gio::MenuModel {
    let menu = gio::Menu::new();
    let section = gio::Menu::new();
    section.append(Some("About ZaloGTK"), Some("app.about"));
    section.append(Some("Preferences"), Some("app.preferences"));
    section.append(Some("Keyboard Shortcuts"), Some("app.shortcuts"));
    menu.append_section(Some("Application"), &section);
    let session_section = gio::Menu::new();
    session_section.append(Some("Log out"), Some("app.logout"));
    menu.append_section(Some("Session"), &session_section);
    let quit_section = gio::Menu::new();
    quit_section.append(Some("Quit"), Some("app.quit"));
    menu.append_section(None, &quit_section);
    menu.upcast()
}

/// Pick a conversation to forward text into. `targets` carries the current
/// conversation list as (thread id, display name, thread type); `on_pick`
/// fires once when the user activates a row.
pub fn show_forward_dialog(
    parent: &impl IsA<gtk4::Window>,
    targets: Vec<(String, String, ThreadType)>,
    on_pick: impl FnOnce(String, ThreadType) + 'static,
) {
    let win = gtk4::Window::builder()
        .title("Forward to…")
        .modal(true)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(360)
        .default_height(480)
        .build();
    // Client-side chrome like the rest of the app's dialogs.
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&adw::WindowTitle::new("Forward to…", "")));
    win.set_titlebar(Some(&header));

    let search = gtk4::SearchEntry::new();
    search.set_placeholder_text(Some("Search conversations…"));

    let list = gtk4::ListBox::new();
    list.add_css_class("navigation-sidebar");
    for (tid, name, ttype) in targets {
        // The widget name carries both the thread id and its type
        // ("g:<gid>" / "u:<uid>") so the activation handler can forward on.
        let row = gtk4::ListBoxRow::new();
        row.set_activatable(true);
        row.set_widget_name(&format!(
            "{}:{tid}",
            if ttype == ThreadType::Group { "g" } else { "u" }
        ));
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let icon = gtk4::Image::from_icon_name(if ttype == ThreadType::Group {
            "system-users-symbolic"
        } else {
            "avatar-default-symbolic"
        });
        let label = gtk4::Label::new(Some(&name));
        label.set_halign(gtk4::Align::Start);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        line.append(&icon);
        line.append(&label);
        row.set_child(Some(&line));
        list.append(&row);
    }

    let scroll = gtk4::ScrolledWindow::builder()
        .child(&list)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();

    // Type-to-filter, like the sidebar search.
    let rows: Vec<(gtk4::ListBoxRow, String)> = {
        let mut rows = Vec::new();
        let mut child = list.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            let row = widget.downcast::<gtk4::ListBoxRow>().unwrap();
            let name = row
                .child()
                .and_then(|c| c.first_child())
                .and_then(|c| c.next_sibling())
                .and_then(|l| l.downcast::<gtk4::Label>().ok())
                .map(|l| l.text().to_lowercase())
                .unwrap_or_default();
            rows.push((row, name));
        }
        rows
    };
    search.connect_search_changed(move |entry| {
        let query = entry.text().to_lowercase();
        for (row, name) in &rows {
            row.set_visible(query.is_empty() || name.contains(&query));
        }
    });

    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    vbox.set_margin_top(6);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.append(&search);
    vbox.append(&scroll);
    win.set_child(Some(&vbox));

    let on_pick = std::cell::RefCell::new(Some(on_pick));
    let win_activate = win.clone();
    list.connect_row_activated(move |_, row| {
        let name = row.widget_name().to_string();
        let Some((kind, tid)) = name.split_once(':') else {
            return;
        };
        if tid.is_empty() {
            return;
        }
        win_activate.close();
        if let Some(on_pick) = on_pick.borrow_mut().take() {
            on_pick(
                tid.to_string(),
                if kind == "g" {
                    ThreadType::Group
                } else {
                    ThreadType::User
                },
            );
        }
    });

    win.present();
}

/// Group details: one row per member, with names resolved by the server.
pub fn show_group_info(
    parent: &impl IsA<gtk4::Window>,
    group_name: &str,
    members: &[zca_rust::Member],
) {
    let dialog = adw::PreferencesDialog::new();
    let page = adw::PreferencesPage::builder().title("Group").build();
    let info = adw::PreferencesGroup::builder()
        .title(group_name)
        .description(format!("{} members", members.len()).as_str())
        .build();
    for member in members {
        let row = adw::ActionRow::builder().title(&member.name).build();
        let avatar = adw::Avatar::new(32, Some(&member.name), true);
        row.add_prefix(&avatar);
        info.add(&row);
    }
    page.add(&info);
    dialog.add(&page);
    dialog.present(Some(parent.upcast_ref()));
}
