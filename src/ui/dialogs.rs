//! Application dialogs: about, preferences and the keyboard shortcuts window.
//! All are native libadwaita dialogs presented on the active window.

use gtk4::gio;
use libadwaita as adw;
use libadwaita::prelude::*;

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
        .subtitle(crate::store::db_path().display().to_string())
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
    let messages = gio::Menu::new();
    messages.append(Some("Sync messages"), Some("app.sync-messages"));
    menu.append_section(Some("Messages"), &messages);
    let section = gio::Menu::new();
    section.append(Some("About ZaloGTK"), Some("app.about"));
    section.append(Some("Preferences"), Some("app.preferences"));
    section.append(Some("Keyboard Shortcuts"), Some("app.shortcuts"));
    menu.append_section(Some("Application"), &section);
    let quit_section = gio::Menu::new();
    quit_section.append(Some("Quit"), Some("app.quit"));
    menu.append_section(None, &quit_section);
    menu.upcast()
}
