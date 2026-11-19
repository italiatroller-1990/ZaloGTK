//! ZaloGTK — an unofficial GTK4/libadwaita client for Zalo, built on zca-rs.

mod compose;
mod db;
mod event;
mod groups;
mod history;
mod model;
mod pending;
mod sessions;
mod stickers;
mod store;
mod tasks;
mod ui;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;

use event::UiEvent;
use store::db_path;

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
        ui::load_css();
        setup_app_actions(app);

        // Bridge tokio tasks → GTK main loop. glib::Sender is gone in glib 0.21,
        // so an unbounded futures channel polled on the default main context.
        let (tx, mut rx) = futures_channel::mpsc::unbounded::<UiEvent>();

        // The local SQLite message cache; opening it can fail (permissions,
        // corrupt file) and then the app simply runs without a cache.
        let (db, db_error) = match db::Db::open(&db_path()) {
            Ok(db) => (Some(db), None),
            Err(e) => (None, Some(e.to_string())),
        };

        // Background tasks stop when the application does.
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = Rc::new(RefCell::new(ui::AppState::new(
            app.clone().upcast(),
            tx.clone(),
            runtime_handle.clone(),
            db,
            shutdown_tx,
        )));
        if let Some(err) = db_error {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Message cache disabled: {err}"),
            });
        }

        // The login window shows up right away and the tokio task fills it
        // in as login events arrive (keyring lookup, QR, signing in). A
        // window must exist before the first event, or the run loop quits
        // early when activate returns.
        state.borrow_mut().open_login("Starting…");

        let tx_login = tx;
        let handle = runtime_handle.clone();
        handle.spawn(async move {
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
        app.connect_shutdown(move |_| {
            state.borrow().shutdown();
        });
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
