//! Tokio-side work: login (QR or saved cookies), the realtime listener with
//! bounded reconnection, contacts loading and image downloads. All results go
//! to the GTK main loop as [`UiEvent`]s through the futures channel.

use std::time::Duration;

use zca_rust::{Client, Credentials, Event, ListenOptions, QrEvent, ReconnectPolicy};

use crate::event::UiEvent;
use crate::sessions;
use crate::store::downloads_dir;

/// How long the listener waits after its reconnect budget runs out before it
/// opens one fresh connection (which re-arms the bounded retry budget).
const LISTEN_RESTART_COOLDOWN: Duration = Duration::from_secs(30);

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
pub async fn login(
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let loaded = match tokio::task::spawn_blocking(sessions::load).await {
        Ok(inner) => inner,
        Err(e) => Err(format!("{e}")),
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
async fn migrate_to_keyring(json: &str, tx: &futures_channel::mpsc::UnboundedSender<UiEvent>) {
    let json = json.to_string();
    if let Ok(Ok(sessions::Source::Keyring)) =
        tokio::task::spawn_blocking(move || sessions::store(&json)).await
    {
        let _ = tx.unbounded_send(UiEvent::Notice {
            text: "Session moved into the system keyring.".into(),
        });
    }
}

/// Persist credentials through the keyring-first store, reporting failures.
async fn persist_session(
    creds: &zca_rust::Credentials,
    tx: &futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
    match sessions::to_json(creds) {
        Ok(json) => {
            if let Err(e) = tokio::task::spawn_blocking(move || sessions::store(&json))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            {
                let _ = tx.unbounded_send(UiEvent::Notice {
                    text: format!("Could not persist the session ({e}); it lasts this run only."),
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
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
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
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let client = match Client::from_credentials(creds).await {
        Ok(c) => c,
        Err(zca_rust::Error::Auth(_)) => {
            // The stored session is dead: throw it away so the next run QRs
            // immediately instead of trying the expired cookies first.
            if let Err(e) = tokio::task::spawn_blocking(sessions::clear)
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

    // Keep the cookies Zalo refreshed on login.
    if let Ok(fresh) = client.credentials() {
        persist_session(&fresh, &tx).await;
    }

    let _ = tx.unbounded_send(UiEvent::Ready {
        client: client.clone(),
        uid: client.uid().to_string(),
    });

    let contacts_busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    tokio::spawn(listener_supervisor(
        client.clone(),
        tx.clone(),
        shutdown,
        contacts_busy.clone(),
    ));
    tokio::spawn(async move {
        contacts_task(client, tx).await;
        contacts_busy.store(false, std::sync::atomic::Ordering::Relaxed);
    });
}

/// Owns the realtime listener for the whole session. One listener at a time:
/// every connection uses a bounded [`ReconnectPolicy`], and after it gives up
/// (Event::Stopped) a fresh connection opens after a cooldown, which re-arms
/// the budget. Exits only when the application shuts down.
async fn listener_supervisor(
    client: Client,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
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
                        tokio::spawn(async move {
                            contacts_task(client, tx).await;
                            busy.store(false, std::sync::atomic::Ordering::Relaxed);
                        });
                    }
                    UiEvent::Connected
                }
                Event::Message(m) | Event::GroupMessage(m) => UiEvent::Message(Box::new(m)),
                Event::History {
                    thread_type,
                    messages,
                } => UiEvent::History {
                    thread_type,
                    messages,
                },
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
                    let _ = tx.unbounded_send(UiEvent::ListenerStopped { reason });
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

async fn contacts_task(client: Client, tx: futures_channel::mpsc::UnboundedSender<UiEvent>) {
    let path = crate::store::data_dir().join("contacts.json");
    let read_path = path.clone();
    let mut snapshot =
        tokio::task::spawn_blocking(move || crate::contacts::Snapshot::load(&read_path))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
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
    tx: &futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
    let (snapshot, path) = (snapshot.clone(), path.to_path_buf());
    let result = tokio::task::spawn_blocking(move || snapshot.save(&path)).await;
    if let Err(error) = result.map_err(|e| e.to_string()).and_then(|result| result) {
        let _ = tx.unbounded_send(UiEvent::Notice {
            text: format!("Could not save contact metadata: {error}"),
        });
    }
}

/// Open and restore the local cache without blocking the GTK main thread.
pub async fn initialize_cache(tx: futures_channel::mpsc::UnboundedSender<UiEvent>) {
    let metadata_path = crate::store::data_dir().join("contacts.json");
    match tokio::task::spawn_blocking(move || crate::contacts::Snapshot::load(&metadata_path)).await
    {
        Ok(Ok(Some(snapshot))) => {
            let _ = tx.unbounded_send(UiEvent::CachedContacts(snapshot));
        }
        Ok(Ok(None)) => {}
        result => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Could not restore contacts: {result:?}"),
            });
        }
    }
    match tokio::task::spawn_blocking(|| crate::db::Db::open(&crate::store::db_path())).await {
        Ok(Ok(db)) => {
            let _ = tx.unbounded_send(UiEvent::CacheOpened(db.clone()));
            let restored = async {
                Ok::<_, String>((
                    db.load_sync_state().await?,
                    db.load_recalls().await?,
                    db.load_conversations().await?,
                ))
            }
            .await;
            match restored {
                Ok((states, recalls, convs)) => {
                    let _ = tx.unbounded_send(UiEvent::CacheSyncState { states, recalls });
                    let _ = tx.unbounded_send(UiEvent::CacheConversations { convs });
                }
                Err(error) => {
                    let _ = tx.unbounded_send(UiEvent::Notice {
                        text: format!("Could not restore message cache: {error}"),
                    });
                }
            }
        }
        Ok(Err(error)) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Message cache disabled: {error}"),
            });
        }
        Err(error) => {
            let _ = tx.unbounded_send(UiEvent::Notice {
                text: format!("Message cache task failed: {error}"),
            });
        }
    }
}

/// Look up a user by phone number for the New Chat dialog.
pub async fn find_user(
    client: Client,
    phone: String,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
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
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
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
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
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
    client: reqwest::Client,
    url: String,
    msg_id: String,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
    let result = async {
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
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
    .await;

    match result {
        Ok(bytes) => {
            let _ = tx.unbounded_send(UiEvent::ImageLoaded { msg_id, url, bytes });
        }
        Err(e) => {
            let _ = tx.unbounded_send(UiEvent::ImageFailed {
                msg_id,
                url,
                reason: e,
            });
        }
    }
}

/// Maximum attachment download size (256 MiB). Larger files are refused to
/// avoid filling memory / disk with a single huge response.
pub const MAX_ATTACHMENT_BYTES: u64 = 256 * 1024 * 1024;

/// Save an attachment (file / video / audio) into the user's download
/// folder. The database is not involved: zca-rs gives the direct URL.
/// Streams to disk with a size cap and uses exclusive file creation to
/// avoid filename collisions between concurrent downloads.
pub async fn save_attachment(
    client: reqwest::Client,
    url: String,
    msg_id: String,
    filename: String,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
    let result: Result<std::path::PathBuf, String> = async {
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

        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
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
            let file = match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
            {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            };
            // Stream to disk with a hard size cap.
            let mut writer = tokio::io::BufWriter::new(file);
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
                // Clean up the partial file.
                let _ = tokio::fs::remove_file(&path).await;
                return Err(e);
            }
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
