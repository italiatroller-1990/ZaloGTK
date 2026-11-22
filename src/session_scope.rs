//! A session owns its event sender and task lifetime. Cancellation also gates
//! blocking writes: logout drains an already-running write before deleting cookies.

use std::{
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

use crate::event::UiEvent;

#[derive(Clone)]
pub struct Scope {
    cancelled: watch::Sender<bool>,
    blocking: Arc<Mutex<()>>,
}

impl Scope {
    pub fn new() -> Self {
        Self {
            cancelled: watch::channel(false).0,
            blocking: Arc::new(Mutex::new(())),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.cancelled.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        let _ = rx.changed().await;
    }

    pub fn run_blocking<T>(&self, work: impl FnOnce() -> T) -> Result<T, String> {
        let _guard = self
            .blocking
            .lock()
            .map_err(|_| "session write lock poisoned".to_string())?;
        if self.is_cancelled() {
            return Err("session cancelled".into());
        }
        Ok(work())
    }

    pub async fn drain(&self) -> Result<(), String> {
        let gate = self.blocking.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = gate
                .lock()
                .map_err(|_| "session write lock poisoned".to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

#[derive(Clone)]
pub struct Sender {
    raw: futures_channel::mpsc::UnboundedSender<UiEvent>,
    pub generation: u64,
    pub scope: Scope,
    thread_id: Option<String>,
    #[cfg(test)]
    unscoped: bool,
}

impl Sender {
    pub fn new(raw: futures_channel::mpsc::UnboundedSender<UiEvent>, generation: u64) -> Self {
        Self {
            raw,
            generation,
            scope: Scope::new(),
            thread_id: None,
            #[cfg(test)]
            unscoped: false,
        }
    }

    pub fn next(&self) -> Self {
        Self::new(
            self.raw.clone(),
            self.generation
                .checked_add(1)
                .expect("session generation overflow"),
        )
    }

    pub fn for_thread(&self, thread_id: &str) -> Self {
        Self {
            thread_id: Some(thread_id.into()),
            ..self.clone()
        }
    }

    pub fn unbounded_send(&self, event: UiEvent) -> Result<(), String> {
        if self.scope.is_cancelled() {
            return Err("session cancelled".into());
        }
        #[cfg(test)]
        if self.unscoped {
            return self
                .raw
                .unbounded_send(event)
                .map_err(|_| "UI closed".into());
        }
        let event = if let Some(thread_id) = &self.thread_id {
            UiEvent::Conversation {
                thread_id: thread_id.clone(),
                event: Box::new(event),
            }
        } else {
            event
        };
        self.raw
            .unbounded_send(UiEvent::Session {
                generation: self.generation,
                event: Box::new(event),
            })
            .map_err(|_| "UI closed".into())
    }

    pub async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        let scope = self.scope.clone();
        tokio::task::spawn_blocking(move || scope.run_blocking(work))
            .await
            .map_err(|e| e.to_string())?
    }

    pub fn spawn_local(&self, future: impl Future<Output = ()> + 'static) {
        let scope = self.scope.clone();
        gtk4::glib::MainContext::default().spawn_local(async move {
            tokio::select! { biased;
                _ = scope.cancelled() => {},
                () = future => {},
            }
        });
    }
}

// Existing standalone UI fixtures intentionally inspect the raw payload.
#[cfg(test)]
impl From<futures_channel::mpsc::UnboundedSender<UiEvent>> for Sender {
    fn from(raw: futures_channel::mpsc::UnboundedSender<UiEvent>) -> Self {
        Self {
            unscoped: true,
            ..Self::new(raw, 0)
        }
    }
}

#[derive(Clone)]
pub struct Runtime {
    handle: tokio::runtime::Handle,
    scope: Scope,
}

/// The login callback is never invoked until retired writes and deletion finish.
pub async fn clear_before_login<F, L, LF>(
    retired: &[Scope],
    clear: F,
    login: L,
) -> Result<(), String>
where
    F: Future<Output = Result<(), String>>,
    L: FnOnce() -> LF,
    LF: Future<Output = ()>,
{
    for scope in retired {
        scope.drain().await?;
    }
    clear.await?;
    login().await;
    Ok(())
}

impl Runtime {
    pub fn scope(&self) -> Scope {
        self.scope.clone()
    }
    pub fn new(handle: tokio::runtime::Handle, scope: Scope) -> Self {
        Self { handle, scope }
    }
    pub fn with_scope(&self, scope: Scope) -> Self {
        Self::new(self.handle.clone(), scope)
    }

    pub fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<Option<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let scope = self.scope.clone();
        self.handle.spawn(async move {
            tokio::select! { biased;
                _ = scope.cancelled() => None,
                result = future => Some(result),
            }
        })
    }

    pub fn spawn_in<F>(&self, child: Scope, future: F) -> tokio::task::JoinHandle<Option<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let parent = self.scope.clone();
        self.handle.spawn(async move {
            tokio::select! { biased;
                _ = parent.cancelled() => None,
                _ = child.cancelled() => None,
                result = future => Some(result),
            }
        })
    }
}

#[cfg(test)]
impl From<tokio::runtime::Handle> for Runtime {
    fn from(handle: tokio::runtime::Handle) -> Self {
        Self::new(handle, Scope::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn cancellation_drops_contacts_send_and_media_futures() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let scope = Scope::new();
        let rt = Runtime::new(tokio::runtime::Handle::current(), scope.clone());
        let mut jobs = Vec::new();
        for _ in ["contacts", "send", "media"] {
            let dropped = Arc::new(AtomicBool::new(false));
            let guard = Dropped(dropped.clone());
            let (started, waiting) = tokio::sync::oneshot::channel();
            let job = rt.spawn(async move {
                let _guard = guard;
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            waiting.await.unwrap();
            jobs.push((job, dropped));
        }
        scope.cancel();
        for (job, dropped) in jobs {
            assert!(job.await.unwrap().is_none());
            assert!(dropped.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn deletion_finishes_before_login_and_failure_prevents_login() {
        let deleted = Arc::new(AtomicBool::new(false));
        let logged_in = Arc::new(AtomicBool::new(false));
        let mark = deleted.clone();
        let observed = deleted.clone();
        let login = logged_in.clone();
        clear_before_login(
            &[],
            async move {
                tokio::task::yield_now().await;
                mark.store(true, Ordering::SeqCst);
                Ok(())
            },
            || async move {
                assert!(observed.load(Ordering::SeqCst));
                login.store(true, Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
        assert!(logged_in.load(Ordering::SeqCst));
        logged_in.store(false, Ordering::SeqCst);
        assert!(
            clear_before_login(&[], async { Err("locked keyring".into()) }, || async {
                logged_in.store(true, Ordering::SeqCst);
            })
            .await
            .is_err()
        );
        assert!(!logged_in.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancelled_blocking_writes_cannot_run_and_running_write_drains() {
        let scope = Scope::new();
        let running = scope.clone();
        let (started, wait) = tokio::sync::oneshot::channel();
        let (finish, finished) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            running.run_blocking(|| {
                started.send(()).unwrap();
                finished.recv().unwrap();
            })
        });
        wait.await.unwrap();
        scope.cancel();
        let (done, mut waited) = tokio::sync::oneshot::channel();
        let draining = scope.clone();
        tokio::spawn(async move {
            draining.drain().await.unwrap();
            done.send(()).unwrap();
        });
        assert!(waited.try_recv().is_err());
        finish.send(()).unwrap();
        worker.await.unwrap().unwrap();
        waited.await.unwrap();
        assert!(scope
            .run_blocking(|| panic!("stale write executed"))
            .is_err());
    }

    #[test]
    fn sender_stamps_queued_events_and_rejects_cancelled_sends() {
        let (raw, mut rx) = futures_channel::mpsc::unbounded();
        let old = Sender::new(raw, 9);
        old.unbounded_send(UiEvent::Connected).unwrap();
        old.scope.cancel();
        let next = old.next();
        assert_eq!(next.generation, 10);
        assert!(old.unbounded_send(UiEvent::Connected).is_err());
        assert!(matches!(
            rx.try_recv().unwrap(),
            UiEvent::Session { generation: 9, .. }
        ));
        next.unbounded_send(UiEvent::Connected).unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            UiEvent::Session { generation: 10, .. }
        ));
    }
}
