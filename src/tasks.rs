//! Tokio-side work: login (QR or saved cookies), the realtime listener with
//! bounded reconnection, contacts loading and image downloads. All results go
//! to the GTK main loop as [`UiEvent`]s through the futures channel.

use std::time::Duration;

use zca_rust::{Client, Credentials, Event, ListenOptions, QrEvent, ReconnectPolicy};

use crate::event::UiEvent;
use crate::sessions;
use crate::store::data_dir;
use crate::store::downloads_dir;

/// How long the listener waits after its reconnect budget runs out before it
/// opens one fresh connection (which re-arms the bounded retry budget).
const LISTEN_RESTART_COOLDOWN: Duration = Duration::from_secs(30);

pub async fn login_after_clear(
    tx: crate::session_scope::Sender,
    retired: Vec<crate::session_scope::Scope>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let login_tx = tx.clone();
    let result = crate::session_scope::clear_before_login(
        &retired,
        async { tx.blocking(sessions::clear).await.and_then(|r| r) },
        || qr_login(login_tx, shutdown),
    )
    .await;
    if let Err(reason) = result {
        let _ = tx.unbounded_send(UiEvent::LogoutFailed { reason });
    }
}

/// Bounded exponential backoff per connection: 2 s, 4 s, … capped at 60 s,
/// giving up (with a [`UiEvent::ListenerStopped`]) after 8 tries.
fn reconnect_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        max_attempts: Some(8),
        initial_delay: Duration::from_secs(2),
        max_delay: Duration::from_secs(60),
    }
}

/// Log in however a stored session allows: from the OS keyring (Secret
/// Service / Windows Credential Manager / Apple Keychain), from the legacy
/// credentials file (migrated into the keyring when it is reachable), or with
/// a QR login when nothing is stored.
pub async fn login(tx: crate::session_scope::Sender, shutdown: tokio::sync::watch::Receiver<bool>) {
    let loaded = match tx.blocking(sessions::load).await {
        Ok(inner) => inner,
        Err(e) => Err(e),
    };
    match loaded {
        Ok(Some((json, source))) => {
            let _ = tx.unbounded_send(UiEvent::LoginStatus {
                text: "Signing in…".into(),
            });
            if source == sessions::Source::File {
                migrate_to_keyring(&json, &tx).await;
            }
            match sessions::from_json(&json) {
                Ok(creds) => start_session(creds, tx, shutdown).await,
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!(
                            "The stored session is unreadable ({e}); log in again by QR."
                        ),
                    });
                    qr_login(tx, shutdown).await;
                }
            }
        }
        Ok(None) => {
            let _ = tx.unbounded_send(UiEvent::LoginStatus {
                text: "Loading QR code…".into(),
            });
            qr_login(tx, shutdown).await;
        }
        Err(e) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not read the stored session ({e}); log in by QR."),
            });
            qr_login(tx, shutdown).await;
        }
    }
}

/// A session that lives only in the file moves into the keyring so it is
/// stored encrypted going forward. Purely an improvement: failure keeps the
/// file session working as it always has.
async fn migrate_to_keyring(json: &str, tx: &crate::session_scope::Sender) {
    let json = json.to_string();
    match tx
        .blocking(move || sessions::store(&json))
        .await
        .and_then(|r| r)
    {
        Ok(sessions::Source::Keyring) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: "Session moved into the system keyring.".into(),
            });
        }
        Ok(sessions::Source::File) => {}
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not migrate the saved session: {error}"),
            });
        }
    }
}

/// Persist credentials through the keyring-first store, reporting failures.
async fn persist_session(creds: &zca_rust::Credentials, tx: &crate::session_scope::Sender) {
    match sessions::to_json(creds) {
        Ok(json) => {
            if let Err(e) = tx
                .blocking(move || sessions::store(&json))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not finish saving the session: {e}"),
                });
            }
        }
        Err(e) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not serialize the session ({e})."),
            });
        }
    }
}

/// Run a QR login, then start a session with the fresh credentials.
pub async fn qr_login(
    tx: crate::session_scope::Sender,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let tx_qr = tx.clone();
    let result = Client::login_qr(move |ev| {
        let msg = match ev {
            QrEvent::Generated { png, .. } => UiEvent::QrGenerated { png },
            QrEvent::Scanned { display_name } => UiEvent::QrScanned { display_name },
            QrEvent::Expired => UiEvent::QrExpired,
            _ => return,
        };
        let _ = tx_qr.unbounded_send(msg);
    })
    .await;

    match result {
        Ok(creds) => start_session(creds, tx, shutdown).await,
        Err(e) => {
            let _ = tx.unbounded_send(UiEvent::QrFailed {
                reason: e.to_string(),
            });
        }
    }
}

/// Build the client from credentials, save the refreshed cookies and bring up
/// the realtime listener and contacts.
pub async fn start_session(
    creds: Credentials,
    tx: crate::session_scope::Sender,
    _shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let client = match Client::from_credentials(creds).await {
        Ok(c) => c,
        Err(zca_rust::Error::Auth(_)) => {
            // The stored session is dead: throw it away so the next run QRs
            // immediately instead of trying the expired cookies first.
            if let Err(e) = tx
                .blocking(sessions::clear)
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not remove the expired session ({e})."),
                });
            }
            let _ = tx.unbounded_send(UiEvent::SessionExpired);
            return;
        }
        Err(e) => {
            let _ = tx.unbounded_send(UiEvent::SessionFailed {
                reason: e.to_string(),
            });
            return;
        }
    };

    let authenticated = tx.next();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (activated, activation) = tokio::sync::oneshot::channel();
    if tx
        .unbounded_send(UiEvent::ActivateSession {
            uid: client.uid().to_string(),
            sender: authenticated.clone(),
            shutdown: shutdown_tx,
            activated,
        })
        .is_err()
    {
        authenticated.scope.cancel();
        return;
    }
    let rt = crate::session_scope::Runtime::new(
        tokio::runtime::Handle::current(),
        authenticated.scope.clone(),
    );
    rt.spawn(async move {
        let tx = authenticated;
        let retired = match activation.await {
            Ok(retired) => retired,
            Err(_) => {
                tx.scope.cancel();
                return;
            }
        };
        for scope in retired {
            if let Err(reason) = scope.drain().await {
                let _ = tx.unbounded_send(UiEvent::SessionFailed { reason });
                return;
            }
        }
        // Keep the cookies Zalo refreshed on login.
        match client.credentials() {
            Ok(fresh) => persist_session(&fresh, &tx).await,
            Err(error) => {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not export refreshed credentials: {error}"),
                });
            }
        }

        // Choose the account's cache before any listener events can be ingested.
        restore_account_cache(
            client.uid().to_string(),
            false,
            client.my_cloud_id().map(str::to_owned),
            &tx,
        )
        .await;

        let _ = tx.unbounded_send(UiEvent::Ready {
            client: client.clone(),
            uid: client.uid().to_string(),
        });

        let contacts_busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let rt =
            crate::session_scope::Runtime::new(tokio::runtime::Handle::current(), tx.scope.clone());
        rt.spawn(listener_supervisor(
            client.clone(),
            tx.clone(),
            shutdown_rx,
            contacts_busy.clone(),
        ));
        rt.spawn(async move {
            contacts_task(client, tx).await;
            contacts_busy.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    });
}

/// Owns the realtime listener for the whole session. One listener at a time:
/// every connection uses a bounded [`ReconnectPolicy`], and after it gives up
/// (Event::Stopped) a fresh connection opens after a cooldown, which re-arms
/// the budget. Exits only when the application shuts down.
async fn listener_supervisor(
    client: Client,
    tx: crate::session_scope::Sender,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    contacts_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        let opts = ListenOptions {
            reconnect: reconnect_policy(),
        };
        let mut listener = match client.listen_with(opts) {
            Ok(l) => l,
            Err(e) => {
                let _ = tx.unbounded_send(UiEvent::ListenerStopped {
                    terminal: false,
                    reason: e.to_string(),
                });
                if cooldown(&mut shutdown).await {
                    return;
                }
                continue;
            }
        };

        loop {
            let event = tokio::select! {
                ev = listener.recv() => match ev {
                    Some(ev) => ev,
                    None => break, // connection finished without a Stopped event
                },
                _ = shutdown.changed() => return, // application shutting down
            };

            let msg = match event {
                Event::Connected => {
                    if !contacts_busy.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        let (client, tx, busy) =
                            (client.clone(), tx.clone(), contacts_busy.clone());
                        let rt = crate::session_scope::Runtime::new(
                            tokio::runtime::Handle::current(),
                            tx.scope.clone(),
                        );
                        rt.spawn(async move {
                            contacts_task(client, tx).await;
                            busy.store(false, std::sync::atomic::Ordering::Relaxed);
                        });
                    }
                    UiEvent::Connected
                }
                Event::Message(m) | Event::GroupMessage(m) => UiEvent::Message(Box::new(m)),
                Event::HistoryPage {
                    thread_type,
                    request_id,
                    messages,
                } => UiEvent::History {
                    thread_type,
                    request_id,
                    messages,
                },
                Event::TerminalStopped { reason } => {
                    let _ = tx.unbounded_send(UiEvent::ListenerStopped {
                        reason,
                        terminal: true,
                    });
                    return;
                }
                Event::Undo(u) => UiEvent::Undo {
                    thread_id: u.thread_id,
                    msg_id: u.msg_id,
                    cli_msg_id: u.cli_msg_id,
                },
                Event::Delivered(d) => UiEvent::Delivered {
                    thread_id: d.thread_id,
                    msg_id: d.msg_id,
                },
                Event::Seen(s) => UiEvent::Seen {
                    thread_id: s.thread_id,
                    msg_ids: s.msg_ids,
                },
                Event::Reaction(r) => UiEvent::Reaction {
                    thread_id: r.thread_id,
                    msg_id: r.msg_id,
                    user_id: r.user_id,
                    // None (taken back) arrives as ReactionIcon::None.
                    icon_code: match r.icon {
                        zca_rust::ReactionIcon::None => None,
                        other => Some(other.code().to_string()),
                    },
                },
                Event::Disconnected { reason } => UiEvent::Disconnected { reason },
                Event::Reconnecting { attempt, .. } => UiEvent::Reconnecting { attempt },
                Event::Stopped { reason } => {
                    let _ = tx.unbounded_send(UiEvent::ListenerStopped {
                        reason,
                        terminal: false,
                    });
                    break;
                }
                _ => continue,
            };
            if tx.unbounded_send(msg).is_err() {
                return; // UI is gone: stop the listener too
            }
        }

        // The connection ended: cooldown, then one fresh listener.
        if cooldown(&mut shutdown).await {
            return;
        }
    }
}

/// Wait out the reconnect cooldown; true when the app shut down meanwhile.
async fn cooldown(shutdown: &mut tokio::sync::watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(LISTEN_RESTART_COOLDOWN) => false,
        _ = shutdown.changed() => true,
    }
}

fn contact_names(friends: Vec<zca_rust::Friend>) -> Vec<(String, String)> {
    friends
        .into_iter()
        .map(|friend| {
            let name = friend
                .name()
                .filter(|name| !name.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| friend.uid.clone());
            (friend.uid, name)
        })
        .collect()
}

async fn contacts_task(client: Client, tx: crate::session_scope::Sender) {
    let path =
        crate::store::account_dir(&crate::store::data_dir(), client.uid()).join("contacts.json");
    let read_path = path.clone();
    let cached = match tx
        .blocking(move || crate::contacts::Snapshot::load(&read_path))
        .await
        .and_then(|r| r)
    {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not read contact metadata: {error}"),
            });
            None
        }
    };
    let mut snapshot = cached
        .filter(|snapshot| snapshot.own_uid == client.uid())
        .unwrap_or_else(|| crate::contacts::Snapshot {
            own_uid: client.uid().to_string(),
            ..Default::default()
        });
    let friends = tokio::time::timeout(Duration::from_secs(30), client.friends())
        .await
        .map_err(|_| "friends request timed out".to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
    match friends {
        Ok(friends) => {
            let avatars: Vec<_> = friends
                .iter()
                .map(|friend| {
                    (
                        friend.uid.clone(),
                        Some(friend.avatar.clone()).filter(|url| !url.trim().is_empty()),
                    )
                })
                .collect();
            let friends = contact_names(friends);
            snapshot.friends.extend(friends.iter().cloned());
            snapshot.avatars.extend(avatars.iter().cloned());
            save_contacts(&snapshot, &path, &tx).await;
            let _ = tx.unbounded_send(UiEvent::Contacts {
                friends,
                groups: Vec::new(),
                avatars,
            });
        }
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not load friends: {error}"),
            });
        }
    }
    let groups = tokio::time::timeout(Duration::from_secs(30), async {
        let ids = client.group_ids().await?;
        client.group_names(&ids).await
    })
    .await
    .map_err(|_| "groups request timed out".to_string())
    .and_then(|result| result.map_err(|error| error.to_string()));
    match groups {
        Ok(groups) => {
            snapshot.groups.extend(groups.clone());
            save_contacts(&snapshot, &path, &tx).await;
            let _ = tx.unbounded_send(UiEvent::Contacts {
                friends: Vec::new(),
                groups: groups.into_iter().collect(),
                avatars: Vec::new(),
            });
        }
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not load groups: {error}"),
            });
        }
    }
}

async fn save_contacts(
    snapshot: &crate::contacts::Snapshot,
    path: &std::path::Path,
    tx: &crate::session_scope::Sender,
) {
    let (snapshot, path) = (snapshot.clone(), path.to_path_buf());
    let result = tx.blocking(move || snapshot.save(&path)).await;
    if let Err(error) = result.map_err(|e| e.to_string()).and_then(|result| result) {
        let _ = tx.unbounded_send(UiEvent::Notice {
            text: format!("Could not save contact metadata: {error}"),
        });
    }
}

/// Open and restore the local cache without blocking the GTK main thread.
pub async fn initialize_cache(tx: crate::session_scope::Sender) {
    let root = crate::store::data_dir();
    match tx
        .blocking(move || crate::account_cache::last_account(&root))
        .await
    {
        Ok(Ok(Some((uid, legacy)))) => restore_account_cache(uid, legacy, None, &tx).await,
        Ok(Ok(None)) => {}
        result => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not restore the last account: {result:?}"),
            });
        }
    }
}

async fn restore_account_cache(
    uid: String,
    import_legacy: bool,
    my_cloud_id: Option<String>,
    tx: &crate::session_scope::Sender,
) {
    let cache = match crate::account_cache::load_scoped(
        crate::store::data_dir(),
        uid.clone(),
        import_legacy,
        my_cloud_id,
        tx.scope.clone(),
    )
    .await
    {
        Ok(cache) => cache,
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Message cache disabled: {error}"),
            });
            crate::account_cache::AccountCache::empty(uid)
        }
    };
    let _ = tx.unbounded_send(UiEvent::CacheRestored(Box::new(cache)));
}

/// Look up a user by phone number for the New Chat dialog.
pub async fn find_user(client: Client, phone: String, tx: crate::session_scope::Sender) {
    match client.find_user(&phone).await {
        Ok(user) => {
            let _ = tx.unbounded_send(UiEvent::UserFound { user });
        }
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::UserLookupFailed {
                reason: error.to_string(),
            });
        }
    }
}

/// Send a friend request to a user found by phone number.
pub async fn send_friend_request(
    client: Client,
    uid: String,
    message: String,
    tx: crate::session_scope::Sender,
) {
    match client.send_friend_request(&uid, &message).await {
        Ok(()) => {
            let _ = tx.unbounded_send(UiEvent::FriendRequestFinished {
                reason: "Friend request sent.".into(),
            });
        }
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::FriendRequestFinished {
                reason: format!("Friend request failed: {error}"),
            });
        }
    }
}

/// Create a group and report its id to the UI.
pub async fn create_group(
    client: Client,
    name: Option<String>,
    members: Vec<String>,
    avatar_path: Option<std::path::PathBuf>,
    tx: crate::session_scope::Sender,
) {
    let avatar = avatar_path.map(zca_rust::Upload::path);
    match client.create_group(&members, name.as_deref(), avatar).await {
        Ok(group) => {
            let _ = tx.unbounded_send(UiEvent::GroupCreated {
                group_id: group.group_id,
                name: name.unwrap_or_else(|| "New group".into()),
                avatar_error: group.avatar_error,
            });
        }
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::GroupCreationFailed {
                reason: error.to_string(),
            });
        }
    }
}

/// Maximum image download size (8 MiB). Images larger than this are refused
/// to avoid buffering huge responses in memory.
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// Download an image / sticker / GIF thumb for a message bubble. The result
/// is shown in the row that asked for it (dropped if the view moved on).
/// Failures are reported so the request can be untracked and retried.
pub async fn fetch_image(
    url: String,
    msg_id: String,
    view_generation: u64,
    tx: crate::session_scope::Sender,
) {
    let result = if let Some(animated_url) = zca_rust::sprite_url(&url) {
        match download_message_image(
            &animated_url,
            crate::image_decode::MESSAGE,
            tx.scope.clone(),
            true,
        )
        .await
        {
            Ok(image) => Ok(image),
            Err(_) => {
                download_message_image(&url, crate::image_decode::MESSAGE, tx.scope.clone(), false)
                    .await
            }
        }
    } else {
        download_message_image(&url, crate::image_decode::MESSAGE, tx.scope.clone(), false).await
    };

    match result {
        Ok(image) => {
            let _ = tx.unbounded_send(UiEvent::ImageLoaded {
                view_generation,
                msg_id,
                url,
                image,
            });
        }
        Err(e) => {
            let _ = tx.unbounded_send(UiEvent::ImageFailed {
                view_generation,
                msg_id,
                url,
                reason: e,
            });
        }
    }
}

pub async fn download_pixels(
    url: &str,
    bounds: crate::image_decode::Bounds,
    scope: crate::session_scope::Scope,
) -> Result<crate::image_decode::Pixels, String> {
    match download_message_image(url, bounds, scope, false).await? {
        crate::image_decode::MessageImage::Still(pixels) => Ok(pixels),
        crate::image_decode::MessageImage::Animated(_) => unreachable!("still decoder"),
    }
}

async fn download_message_image(
    url: &str,
    bounds: crate::image_decode::Bounds,
    scope: crate::session_scope::Scope,
    sticker: bool,
) -> Result<crate::image_decode::MessageImage, String> {
    // Bound the entire pipeline, including encoded buffers waiting for a decoder.
    // A network-only semaphore would release its slot before decoding starts.
    static PIPELINES: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    let _pipeline = PIPELINES
        .get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "image downloader stopped".to_string())?;
    let bytes = download_image(url).await?;
    crate::image_decode::on_message_worker(bytes.into(), bounds, scope, sticker).await
}

pub async fn open_photo(msg_id: String, url: String, tx: crate::session_scope::Sender) {
    match download_pixels(&url, crate::image_decode::PHOTO, tx.scope.clone()).await {
        Ok(pixels) => {
            let _ = tx.unbounded_send(UiEvent::PhotoLoaded { pixels });
        }
        Err(reason) => {
            let _ = tx.unbounded_send(UiEvent::PhotoFailed {
                msg_id,
                url,
                reason,
            });
        }
    }
}

/// Shared bounded downloader for message images and sticker search thumbnails.
pub async fn download_image(url: &str) -> Result<Vec<u8>, String> {
    let _permit = crate::media_http::acquire().await?;
    let resp = crate::media_http::get(url).await?;
    // Enforce a size cap: check Content-Length first, then stream with a
    // hard limit so chunked responses cannot bypass it.
    if let Some(len) = resp.content_length() {
        if len > MAX_IMAGE_BYTES {
            return Err(format!("image too large: {len} bytes"));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        buf.extend_from_slice(&chunk);
        if buf.len() as u64 > MAX_IMAGE_BYTES {
            return Err(format!("image exceeds {MAX_IMAGE_BYTES} bytes"));
        }
    }
    Ok::<Vec<u8>, String>(buf)
}

/// Maximum attachment download size (256 MiB). Larger files are refused to
/// avoid filling memory / disk with a single huge response.
pub const MAX_ATTACHMENT_BYTES: u64 = 256 * 1024 * 1024;

/// Save an attachment (file / video / audio) into the user's download
/// folder. The database is not involved: zca-rs gives the direct URL.
/// Streams to disk with a size cap and uses exclusive file creation to
/// avoid filename collisions between concurrent downloads.
pub async fn save_attachment(
    url: String,
    msg_id: String,
    filename: String,
    tx: crate::session_scope::Sender,
) {
    let result: Result<std::path::PathBuf, String> = async {
        let _permit = crate::media_http::acquire().await?;
        let dir = downloads_dir();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        // Keep the filename recognisable; only replace path-hostile parts.
        let safe: String = filename
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | '\0' | ':') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let base = if safe.is_empty() {
            "attachment".to_string()
        } else {
            safe
        };
        let stem = std::path::Path::new(&base)
            .file_stem()
            .map(|s| s.to_os_string())
            .unwrap_or_else(|| "attachment".into());
        let ext = std::path::Path::new(&base)
            .extension()
            .map(|s| s.to_os_string());

        let resp = crate::media_http::get(&url).await?;
        // Check Content-Length first for an early refusal.
        if let Some(len) = resp.content_length() {
            if len > MAX_ATTACHMENT_BYTES {
                return Err(format!(
                    "attachment too large: {len} bytes (limit {MAX_ATTACHMENT_BYTES})"
                ));
            }
        }

        // Try exclusive creation with numbered fallbacks to avoid races.
        use futures_util::StreamExt;
        let mut stream = resp.bytes_stream();
        for n in 0..100u32 {
            let mut name = stem.clone();
            if n > 0 {
                name.push(format!(" ({n})"));
            }
            if let Some(ext) = &ext {
                name.push(".");
                name.push(ext);
            }
            let path = dir.join(&name);
            let create_path = path.clone();
            let (mut partial, file) = match tx
                .blocking(move || {
                    let mut options = std::fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    let file = options.open(&create_path)?;
                    Ok::<_, std::io::Error>((crate::playback::Partial::track(create_path), file))
                })
                .await?
            {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            };
            // Stream to disk with a hard size cap.
            let mut writer = tokio::io::BufWriter::new(tokio::fs::File::from_std(file));
            let mut total: u64 = 0;
            let mut stream_err: Option<String> = None;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        total += bytes.len() as u64;
                        if total > MAX_ATTACHMENT_BYTES {
                            stream_err =
                                Some(format!("attachment exceeds {MAX_ATTACHMENT_BYTES} bytes"));
                            break;
                        }
                        if let Err(e) =
                            tokio::io::AsyncWriteExt::write_all(&mut writer, &bytes).await
                        {
                            stream_err = Some(e.to_string());
                            break;
                        }
                    }
                    Err(e) => {
                        stream_err = Some(e.to_string());
                        break;
                    }
                }
            }
            let flush_res = tokio::io::AsyncWriteExt::flush(&mut writer)
                .await
                .map_err(|e| e.to_string());
            if let Some(e) = stream_err.or(flush_res.err()) {
                return Err(e);
            }
            partial.keep();
            return Ok(path);
        }
        Err("could not find a free filename".to_string())
    }
    .await;

    match result {
        Ok(path) => {
            let _ = tx.unbounded_send(UiEvent::FileSaved {
                msg_id,
                path: path.to_string_lossy().into_owned(),
            });
        }
        Err(reason) => {
            let _ = tx.unbounded_send(UiEvent::FileSaveFailed { msg_id, reason });
        }
    }
}

/// Download a voice message or video to a temporary file for in-app playback
/// (GTK's GStreamer `GtkMediaFile` plays it in a window). The file lives under
/// `tmp/` in the app data directory with a stable per-message name, so a
/// repeated play reuses the previous download instead of fetching it again.
pub async fn play_attachment(
    url: String,
    msg_id: String,
    is_video: bool,
    tx: crate::session_scope::Sender,
) {
    let result: Result<String, String> = async {
        let _permit = crate::media_http::acquire().await?;
        let path = crate::playback::path_for(&data_dir().join("tmp"), tx.generation, &msg_id, &url);
        crate::playback::download(&url, path, &tx).await
    }
    .await;

    match result {
        Ok(path) => {
            let _ = tx.unbounded_send(UiEvent::MediaReady {
                msg_id,
                path,
                is_video,
            });
        }
        Err(reason) => {
            let _ = tx.unbounded_send(UiEvent::MediaFailed { msg_id, reason });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_mapping_preserves_missing_and_blank_names() {
        let friends = vec![
            zca_rust::Friend {
                uid: "1".into(),
                display_name: "Alice".into(),
                ..Default::default()
            },
            zca_rust::Friend {
                uid: "2".into(),
                ..Default::default()
            },
            zca_rust::Friend {
                uid: "3".into(),
                display_name: "  ".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            contact_names(friends),
            vec![
                ("1".into(), "Alice".into()),
                ("2".into(), "2".into()),
                ("3".into(), "3".into())
            ]
        );
    }

    /// The reconnect policy must be bounded and exponential: a retry budget
    /// that gives up, doubles its delay and never waits beyond the cap
    /// (zca-rs computes delays privately; the settings are ours).
    #[test]
    fn reconnect_policy_is_bounded_and_exponential() {
        let policy = reconnect_policy();
        assert_eq!(policy.max_attempts, Some(8));
        assert_eq!(policy.initial_delay, Duration::from_secs(2));
        assert_eq!(policy.max_delay, Duration::from_secs(60));
        assert!(policy.initial_delay < policy.max_delay);
        assert!(
            LISTEN_RESTART_COOLDOWN >= Duration::from_secs(5),
            "restarts are not instant"
        );
    }
}
