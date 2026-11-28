//! ZaloGTK — an unofficial GTK4/libadwaita client for Zalo, built on zca-rs.

mod account_cache;
mod avatars;
#[cfg(test)]
mod compose;
mod composer_state;
mod contacts;
mod db;
mod event;
#[cfg(test)]
mod groups;
mod history;
mod image_decode;
mod media_http;
mod model;
mod notify;
mod pending;
mod playback;
mod search;
mod session_scope;
mod sessions;
mod stickers;
mod store;
mod tasks;
mod texture_cache;
mod ui;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;

use event::UiEvent;

const APP_ID: &str = "io.github.zalogtk";

fn main() -> glib::ExitCode {
    // Tokio runs on its own thread; GTK keeps the main loop.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let runtime_handle = rt.handle().clone();
    std::thread::Builder::new()
        .name("tokio-runtime".into())
        .spawn(move || rt.block_on(std::future::pending::<()>()))
        .expect("spawn tokio thread");

    // AdwApplication initializes libadwaita (style manager, accent colors,
    // dark/light scheme) before the first window is shown.
    let app = adw::Application::builder().application_id(APP_ID).build();

    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        ui::load_css();
        // In dev runs (cargo run from the repo root) the bundled icons are not
        // installed yet; point the icon theme at the source tree so the app
        // and action icons resolve anyway.
        if std::path::Path::new("data/icons/hicolor").is_dir() {
            if let Some(display) = gtk4::gdk::Display::default() {
                gtk4::IconTheme::for_display(&display).add_search_path("data/icons");
            }
        }
        setup_app_actions(app);

        // Bridge tokio tasks → GTK main loop. glib::Sender is gone in glib 0.21,
        // so an unbounded futures channel polled on the default main context.
        let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();

        // Background tasks stop when the application does.
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = Rc::new(RefCell::new(ui::AppState::new(
            app.clone().upcast(),
            session_scope::Sender::new(tx.clone(), 0),
            runtime_handle.clone(),
            None,
            shutdown_tx,
        )));
        // The login window shows up right away and the tokio task fills it
        // in as login events arrive (keyring lookup, QR, signing in). A
        // window must exist before the first event, or the run loop quits
        // early when activate returns.
        state.borrow_mut().open_login("Starting…");

        let tx_login = state.borrow().event_sender();
        let handle = state.borrow().task_runtime();
        handle.spawn(async move {
            tasks::initialize_cache(tx_login.clone()).await;
            tasks::login(tx_login, shutdown_rx).await;
        });

        let state_for_rx = state.clone();
        glib::MainContext::default().spawn_local(async move {
            use futures_util::StreamExt;
            while let Some(ev) = rx.next().await {
                ui::AppState::handle(&state_for_rx, ev);
            }
        });

        // Stop the listener and its reconnect loop on shutdown.
        app.connect_shutdown({
            let state = state.clone();
            move |_| {
                state.borrow().shutdown();
            }
        });

        // Clicking a message notification reopens its conversation (the
        // notification carries the thread id as the action target).
        let open_thread = gio::SimpleAction::new(
            "open-thread",
            Some(glib::VariantTy::new("(tss)").expect("notification target type")),
        );
        {
            let state = state.clone();
            open_thread.connect_activate(move |_, param| {
                let Some(tid) = param.and_then(|v| state.borrow().notification_thread(v)) else {
                    return;
                };
                let window = {
                    let mut st = state.borrow_mut();
                    st.select_thread(&tid);
                    st.main_window()
                };
                if let Some(window) = window {
                    window.present();
                }
            });
        }
        app.add_action(&open_thread);

        // Log out from the primary menu: forget the stored session and show
        // the login window again.
        let logout = gio::SimpleAction::new("logout", None);
        {
            let state_logout = state.clone();
            logout.connect_activate(move |_, _| ui::AppState::logout(&state_logout));
        }
        app.add_action(&logout);
    });

    app.run()
}

/// Application-wide actions and their keyboard shortcuts: about, preferences,
/// the shortcuts window and quit.
fn setup_app_actions(app: &adw::Application) {
    let about = gio::SimpleAction::new("about", None);
    {
        let app = app.clone();
        about.connect_activate(move |_, _| {
            let parent = app.active_window();
            ui::dialogs::show_about(parent.as_ref());
        });
    }
    app.add_action(&about);

    let preferences = gio::SimpleAction::new("preferences", None);
    {
        let app = app.clone();
        preferences.connect_activate(move |_, _| {
            let parent = app.active_window();
            ui::dialogs::show_preferences(parent.as_ref());
        });
    }
    app.add_action(&preferences);

    let shortcuts = gio::SimpleAction::new("shortcuts", None);
    {
        let app = app.clone();
        shortcuts.connect_activate(move |_, _| {
            let parent = app.active_window();
            ui::dialogs::show_shortcuts(parent.as_ref());
        });
    }
    app.add_action(&shortcuts);

    let quit = gio::SimpleAction::new("quit", None);
    {
        let app = app.clone();
        quit.connect_activate(move |_, _| app.quit());
    }
    app.add_action(&quit);

    app.set_accels_for_action("app.preferences", &["<Ctrl>comma"]);
    app.set_accels_for_action("app.shortcuts", &["<Ctrl>question", "F1"]);
    app.set_accels_for_action("app.quit", &["<Ctrl>q"]);
}
