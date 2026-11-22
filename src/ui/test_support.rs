//! Run GUI tests on one thread, including GTK initialization. A mutex alone
//! cannot enforce GTK's thread affinity. Missing displays skip GUI tests;
//! assertion failures propagate to the caller without poisoning later tests.

use std::panic;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

pub(crate) fn run_gtk_test<F>(test: F)
where
    F: FnOnce() + Send + panic::UnwindSafe + 'static,
{
    static WORKER: OnceLock<gtk4::glib::ThreadPool> = OnceLock::new();
    let worker = WORKER.get_or_init(|| gtk4::glib::ThreadPool::exclusive(1).unwrap());
    let (tx, rx) = mpsc::sync_channel(1);
    worker
        .push(move || {
            let result = panic::catch_unwind(move || {
                // This initializer is only called on the exclusive worker.
                static AVAILABLE: OnceLock<bool> = OnceLock::new();
                if *AVAILABLE.get_or_init(|| gtk4::init().and_then(|_| libadwaita::init()).is_ok())
                {
                    test();
                } else {
                    assert_ne!(
                        std::env::var("ZALOGTK_REQUIRE_GUI_TESTS").as_deref(),
                        Ok("1"),
                        "GUI tests were required but no display is available"
                    );
                    eprintln!("skipping GTK test: no display available");
                }
            });
            tx.send(result).expect("return GTK test result");
        })
        .expect("schedule GTK test");
    if let Err(error) = rx.recv().expect("receive GTK test result") {
        panic::resume_unwind(error);
    }
}

/// Poll async work without blocking forever when the expected event fails to
/// arrive. Yield to IO worker threads when the main context has nothing ready.
pub(crate) fn pump_until(mut condition: impl FnMut() -> bool) {
    let context = gtk4::glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for GTK event");
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}
