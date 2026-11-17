//! ZaloGTK — an unofficial GTK4 client for Zalo, built on zca-rs.

mod db;
mod event;
mod history;
mod model;
mod store;
mod tasks;
mod ui;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{glib, Application};

use event::UiEvent;
use store::{credentials_path, db_path};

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

    let app = Application::builder().application_id(APP_ID).build();

    app.connect_activate(move |app| {
        ui::load_css();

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
            app.clone(),
            tx.clone(),
            runtime_handle.clone(),
            db,
            shutdown_tx,
        )));
        if let Some(err) = db_error {
            let _ = tx.unbounded_send(UiEvent::Notice { text: format!("Message cache disabled: {err}") });
        }

        // The login window shows up right away ("Loading QR…"/"Signing in…")
        // and the tokio task fills it in as login events arrive. A window must
        // exist before the first event, or the run loop quits early when
        // activate returns.
        let has_saved = credentials_path().exists();
        let status = if has_saved { "Signing in…" } else { "Loading QR code…" };
        state.borrow_mut().open_login(status);

        let tx_login = tx;
        let handle = runtime_handle.clone();
        handle.spawn(async move {
            if has_saved {
                tasks::login_with_saved(tx_login, shutdown_rx).await;
            } else {
                tasks::qr_login(tx_login, shutdown_rx).await;
            }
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
