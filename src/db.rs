//! The local SQLite message cache.
//!
//! A cache, deliberately not a second source of truth: Zalo's server owns the
//! data, this only makes restarts fast and offline browsing possible. Writes
//! are idempotent (primary keys + INSERT OR IGNORE), batches run in
//! transactions, and every call is CPU-cheap SQL moved onto blocking threads
//! so the GTK main loop never waits for the disk.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use zca_rust::{ThreadType, ZaloMessage};

/// Current schema version (`PRAGMA user_version`). Bump and add a migration
/// step in [`migrate`] whenever the schema changes.
const SCHEMA_VERSION: i64 = 7;

/// A message as stored on disk (and handed back on restore).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    pub msg_id: String,
    pub cli_msg_id: String,
    pub thread_id: String,
    pub sender_id: String,
    /// Unix milliseconds.
    pub ts: i64,
    pub is_self: bool,
    pub msg_type: String,
    /// The raw Zalo JSON; restores into a full [`ZaloMessage`].
    pub raw: String,
    /// 0 = DM / user thread, 1 = group.
    pub thread_type: u8,
    /// Receipt state of our own messages (see `model::Receipt`): 0 sent,
    /// 1 delivered, 2 seen.
    pub receipt: u8,
    /// Reactions as `[{"u": user_id, "i": rIcon code}, …]`.
    pub reactions: String,
}

impl StoredMessage {
    pub fn from_message(m: &ZaloMessage) -> Self {
        let mut raw = if m.raw.is_object() {
            m.raw.clone()
        } else {
            serde_json::json!({})
        };
        // Local send acknowledgements are not complete listener frames. Store
        // the displayed text and stable metadata so they restore before an echo.
        raw["msgId"] = serde_json::json!(m.msg_id);
        raw["cliMsgId"] = serde_json::json!(m.cli_msg_id);
        raw["uidFrom"] = serde_json::json!(m.uid_from);
        raw["idTo"] = serde_json::json!(m.id_to);
        raw["ts"] = serde_json::json!(m.ts);
        raw["msgType"] = serde_json::json!(m.msg_type);
        raw["dName"] = serde_json::json!(m.d_name);
        if let zca_rust::Content::Text(text) = &m.content {
            raw["content"] = serde_json::json!(text);
        }
        if let zca_rust::Content::Sticker(sticker) = &m.content {
            if raw.get("content").is_none() {
                raw["content"] = serde_json::json!({"id": sticker.id, "catId": sticker.cat_id, "type": sticker.kind});
            }
        }
        if let Some(quote) = &m.quote {
            raw["quote"] = serde_json::json!({ "ownerId": quote.owner_id, "fromD": quote.from_name,
                "msg": quote.text, "globalMsgId": quote.msg_id, "cliMsgId": quote.cli_msg_id });
        }
        Self {
            msg_id: m.msg_id.clone(),
            cli_msg_id: m.cli_msg_id.clone(),
            thread_id: m.thread_id.clone(),
            sender_id: m.uid_from.clone(),
            ts: m.ts,
            is_self: m.is_self,
            msg_type: m.msg_type.clone(),
            raw: raw.to_string(),
            thread_type: thread_type_code(m.thread_type),
            receipt: 0,
            reactions: "[]".into(),
        }
    }

    /// Rebuild the full message from its raw JSON. `None` for frames that
    /// zca-rs does not decode (it owns the format).
    pub fn into_message(self, own_uid: &str) -> Option<ZaloMessage> {
        let tt = thread_type_from_code(self.thread_type);
        let raw: serde_json::Value = serde_json::from_str(&self.raw).ok()?;
        let mut message = ZaloMessage::from_json(&raw, tt, own_uid)?;
        // Stored identity and direction remain valid without a logged-in session.
        message.thread_id = self.thread_id;
        message.uid_from = self.sender_id;
        message.is_self = self.is_self;
        message.ts = self.ts;
        Some(message)
    }
}

/// A conversation's cache metadata (see [`Db::load_conversations`]).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredConversation {
    pub thread_id: String,
    pub thread_type: u8,
    pub last_ts: i64,
    /// Everything up to this time was read.
    pub last_read_ts: i64,
    /// Local-only flag: no notifications for this conversation.
    pub muted: bool,
    /// Local-only flag: kept at the top of the sidebar.
    pub pinned: bool,
    pub unread: usize,
    pub preview: String,
    pub is_self: bool,
}

impl StoredConversation {
    /// Local (mute, pin) flags of one conversation.
    pub fn flags(&self) -> (bool, bool) {
        (self.muted, self.pinned)
    }
}

#[derive(Debug, Clone)]
pub struct Recall {
    pub thread_id: String,
    pub msg_id: String,
    pub cli_msg_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryState {
    pub thread_type: u8,
    pub older_cursor: Option<String>,
    /// Only a completed catch-up advances this timestamp.
    pub newest_ts: i64,
}

#[derive(Debug, Clone)]
pub enum WindowRequest {
    Latest,
    Older(String),
    Newer(String),
    Around(String),
}

/// The local-only conversation flag columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvFlag {
    Muted,
    Pinned,
}

impl ConvFlag {
    fn sql_name(self) -> &'static str {
        match self {
            ConvFlag::Muted => "muted",
            ConvFlag::Pinned => "pinned",
        }
    }
}

pub fn thread_type_code(tt: ThreadType) -> u8 {
    match tt {
        ThreadType::Group => 1,
        ThreadType::User => 0,
    }
}

pub fn thread_type_from_code(code: u8) -> ThreadType {
    match code {
        1 => ThreadType::Group,
        _ => ThreadType::User,
    }
}

/// The database handle. Cheap to clone.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    scope: Option<crate::session_scope::Scope>,
}

impl Db {
    /// Open (or create) the cache and run pending migrations. Creates the
    /// containing directory when missing.
    pub fn open(path: &Path) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|_| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(14), // SQLITE_CANTOPEN
                    Some("could not create the cache directory".into()),
                )
            })?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                        .map_err(|_| {
                            rusqlite::Error::SqliteFailure(
                                rusqlite::ffi::Error::new(14),
                                Some("could not secure the message cache".into()),
                            )
                        })?;
                }
                Err(_) => {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(14),
                        Some("could not create the message cache".into()),
                    ));
                }
            }
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            scope: None,
        })
    }

    pub fn with_scope(mut self, scope: crate::session_scope::Scope) -> Self {
        self.scope = Some(scope);
        self
    }

    fn spawn_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> tokio::task::JoinHandle<Result<T, String>> {
        let scope = self.scope.clone();
        tokio::task::spawn_blocking(move || match scope {
            Some(scope) => scope.run_blocking(work)?,
            None => work(),
        })
    }

    /// Store one message and touch its conversation, in one transaction.
    /// Idempotent: a duplicate id updates nothing.
    #[cfg(test)]
    pub async fn put_message(&self, m: &StoredMessage) -> Result<(), String> {
        self.put_message_with_read(m, None).await.map(|_| ())
    }

    pub async fn put_message_with_read(
        &self,
        m: &StoredMessage,
        read_up_to: Option<i64>,
    ) -> Result<bool, String> {
        let m = m.clone();
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            let existed: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = ?1)", [&m.msg_id], |r| r.get(0)).map_err(|e| e.to_string())?;
            write_message(&tx, &m).map_err(|e| e.to_string())?;
            touch_conversation(&tx, &m.thread_id, m.thread_type, m.ts)
                .map_err(|e| e.to_string())?;
            if let Some(ts) = read_up_to {
                tx.execute("UPDATE conversations SET last_read_ts = MAX(last_read_ts, ?1) WHERE thread_id = ?2",
                    params![ts, m.thread_id]).map_err(|e| e.to_string())?;
            }
            let inserted: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = ?1)", [&m.msg_id], |r| r.get(0)).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            Ok(!existed && inserted)
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Batch-store messages of one conversation (history pages, cache merges)
    /// in a single transaction, then touch the conversation once.
    #[cfg(test)]
    pub async fn put_messages(
        &self,
        msgs: Vec<StoredMessage>,
        thread_type: u8,
    ) -> Result<(), String> {
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            for m in &msgs {
                if m.thread_type != thread_type {
                    return Err("mixed thread types in history batch".into());
                }
                write_message(&tx, m).map_err(|e| e.to_string())?;
                touch_conversation(&tx, &m.thread_id, m.thread_type, m.ts)
                    .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Persist a complete global API history page atomically.
    #[cfg(test)]
    pub async fn put_history(
        &self,
        msgs: Vec<StoredMessage>,
        thread_type: u8,
    ) -> Result<(), String> {
        self.put_history_checkpoint(msgs, thread_type, None).await
    }

    /// Messages and their completed resume checkpoint commit together.
    pub async fn put_history_checkpoint(
        &self,
        msgs: Vec<StoredMessage>,
        thread_type: u8,
        checkpoint: Option<HistoryState>,
    ) -> Result<(), String> {
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            for message in &msgs {
                if message.thread_type != thread_type { return Err("mixed thread types in history page".into()); }
                write_message(&tx, message).map_err(|e| e.to_string())?;
                touch_conversation(&tx, &message.thread_id, thread_type, message.ts).map_err(|e| e.to_string())?;
            }
            if let Some(state) = checkpoint {
                if state.thread_type != thread_type {
                    return Err("history checkpoint has the wrong thread type".into());
                }
                tx.execute("INSERT INTO history_state (thread_type, older_cursor, newest_ts) VALUES (?1, ?2, ?3)
                    ON CONFLICT(thread_type) DO UPDATE SET older_cursor = excluded.older_cursor,
                    newest_ts = MAX(history_state.newest_ts, excluded.newest_ts)",
                    params![thread_type, state.older_cursor, state.newest_ts]).map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())
        }).await.map_err(|e| e.to_string())?
    }

    pub async fn load_history_state(&self) -> Result<Vec<HistoryState>, String> {
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            // A legacy cache has no completed checkpoint. Recover conservatively
            // back to its earliest saved message, without treating it as a new account.
            let mut query = conn
                .prepare("SELECT thread_type, older_cursor, newest_ts FROM history_state
                    UNION ALL SELECT thread_type, NULL, MIN(ts) FROM messages
                    WHERE thread_type NOT IN (SELECT thread_type FROM history_state) GROUP BY thread_type")
                .map_err(|e| e.to_string())?;
            let rows = query
                .query_map([], |row| {
                    Ok(HistoryState {
                        thread_type: row.get(0)?,
                        older_cursor: row.get(1)?,
                        newest_ts: row.get(2)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Copy the legacy cache using SQLite so uncheckpointed WAL data is included.
    /// The original is retained; only the account named in legacy metadata imports it.
    pub fn copy_to(&self, path: &Path) -> Result<(), String> {
        self.conn
            .lock()
            .map_err(|_| "database is locked".to_string())?
            .execute("VACUUM INTO ?1", params![path.to_string_lossy()])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub async fn load_older_thread(
        &self,
        thread_id: &str,
        before_id: &str,
        limit: u32,
    ) -> Result<Vec<StoredMessage>, String> {
        self.load_window(
            thread_id,
            WindowRequest::Older(before_id.to_string()),
            limit,
        )
        .await
    }

    pub async fn recall(&self, recall: Recall) -> Result<(), String> {
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            if recall.msg_id.is_empty() && recall.cli_msg_id.is_empty() { return Err("recall without an identifier".into()); }
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            tx.execute("INSERT OR IGNORE INTO recalled_messages (thread_id, msg_id, cli_msg_id) VALUES (?1, ?2, ?3)",
                params![recall.thread_id, recall.msg_id, recall.cli_msg_id]).map_err(|e| e.to_string())?;
            tx.execute("DELETE FROM messages WHERE thread_id = ?1 AND ((?2 != '' AND msg_id = ?2) OR (?3 != '' AND cli_msg_id = ?3))",
                params![recall.thread_id, recall.msg_id, recall.cli_msg_id]).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        }).await.map_err(|e| e.to_string())?
    }

    pub async fn load_recalls(&self) -> Result<Vec<Recall>, String> {
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let mut query = conn
                .prepare("SELECT thread_id, msg_id, cli_msg_id FROM recalled_messages")
                .map_err(|e| e.to_string())?;
            let rows = query
                .query_map([], |row| {
                    Ok(Recall {
                        thread_id: row.get(0)?,
                        msg_id: row.get(1)?,
                        cli_msg_id: row.get(2)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Cached conversations, newest activity first (for the startup sidebar).
    pub async fn load_conversations(&self) -> Result<Vec<StoredConversation>, String> {
        self.load_metadata(None).await
    }

    pub async fn load_metadata(
        &self,
        thread_id: Option<&str>,
    ) -> Result<Vec<StoredConversation>, String> {
        let thread_id = thread_id.map(str::to_string);
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let mut stmt = conn
                .prepare("SELECT c.thread_id, c.thread_type, c.last_ts, c.last_read_ts, c.muted, c.pinned,
                    (SELECT COUNT(*) FROM messages m WHERE m.thread_id = c.thread_id AND m.is_self = 0 AND m.ts > c.last_read_ts),
                    COALESCE((SELECT substr(search_text, 1, 160) FROM messages WHERE thread_id = c.thread_id ORDER BY ts DESC, rowid DESC LIMIT 1), ''),
                    COALESCE((SELECT is_self FROM messages WHERE thread_id = c.thread_id ORDER BY ts DESC, rowid DESC LIMIT 1), 0)
                    FROM conversations c WHERE (?1 IS NULL OR c.thread_id = ?1) ORDER BY c.last_ts DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([thread_id], |row| {
                    Ok(StoredConversation {
                        thread_id: row.get(0)?,
                        thread_type: row.get(1)?,
                        last_ts: row.get(2)?,
                        last_read_ts: row.get(3).unwrap_or(0),
                        muted: row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                        pinned: row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
                        unread: row.get(6)?,
                        preview: row.get(7)?,
                        is_self: row.get::<_, i64>(8)? != 0,
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Insert or refresh a conversation row without a message yet.
    pub async fn upsert_conversation(
        &self,
        thread_id: &str,
        thread_type: u8,
        last_ts: i64,
    ) -> Result<(), String> {
        let (thread_id, thread_type, last_ts) = (thread_id.to_string(), thread_type, last_ts);
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            touch_conversation(&conn, &thread_id, thread_type, last_ts).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// One conversation's cached messages, newest last, capped.
    pub async fn load_thread(
        &self,
        thread_id: &str,
        limit: u32,
    ) -> Result<Vec<StoredMessage>, String> {
        let thread_id = thread_id.to_string();
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT msg_id, cli_msg_id, thread_id, sender_id, ts, is_self, msg_type, raw, thread_type, receipt, reactions
                     FROM messages WHERE thread_id = ?1
                     ORDER BY ts DESC, rowid DESC LIMIT ?2",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![thread_id, limit], row_message)
                .map_err(|e| e.to_string())?;
            let mut msgs: Vec<StoredMessage> = rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
            msgs.reverse(); // newest last, like the in-memory thread
            Ok(msgs)
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Remove a recalled message from the cache.
    pub async fn search_thread(
        &self,
        thread_id: &str,
        input: &str,
        limit: u32,
    ) -> Result<Vec<StoredMessage>, String> {
        let Some(query) = crate::search::query(input) else {
            return Ok(Vec::new());
        };
        let thread_id = thread_id.to_string();
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let mut stmt = conn.prepare("SELECT m.msg_id, m.cli_msg_id, m.thread_id, m.sender_id, m.ts, m.is_self, m.msg_type, m.raw, m.thread_type, m.receipt, m.reactions
                FROM messages m JOIN messages_fts ON messages_fts.rowid = m.rowid
                WHERE messages_fts MATCH ?1 AND m.thread_id = ?2
                ORDER BY m.ts DESC, m.rowid DESC LIMIT ?3").map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![query, thread_id, limit.min(100)], row_message).map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
        }).await.map_err(|e| e.to_string())?
    }

    /// A bounded window around a cached message, with rowid tie-breaking.
    pub async fn load_window(
        &self,
        thread_id: &str,
        request: WindowRequest,
        limit: u32,
    ) -> Result<Vec<StoredMessage>, String> {
        if matches!(request, WindowRequest::Latest) {
            return self.load_thread(thread_id, limit).await;
        }
        let thread_id = thread_id.to_string();
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let (id, older, around) = match request {
                WindowRequest::Older(id) => (id, true, false),
                WindowRequest::Newer(id) => (id, false, false),
                WindowRequest::Around(id) => (id, true, true),
                WindowRequest::Latest => unreachable!(),
            };
            let read = |operator: &str, order: &str, cap: u32| -> Result<Vec<StoredMessage>, String> {
                let sql = format!("SELECT msg_id, cli_msg_id, thread_id, sender_id, ts, is_self, msg_type, raw, thread_type, receipt, reactions
                    FROM messages WHERE thread_id = ?1 AND (ts, rowid) {operator}
                    (SELECT ts, rowid FROM messages WHERE thread_id = ?1 AND msg_id = ?2)
                    ORDER BY ts {order}, rowid {order} LIMIT ?3");
                let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
                let rows = stmt.query_map(params![thread_id, id, cap], row_message).map_err(|e| e.to_string())?;
                rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
            };
            let mut rows = read(if around { "<=" } else if older { "<" } else { ">" }, if older { "DESC" } else { "ASC" }, if around { (limit / 2).max(1) } else { limit })?;
            if older { rows.reverse(); }
            if around { rows.extend(read(">", "ASC", limit.saturating_sub(rows.len() as u32))?); }
            Ok(rows)
        }).await.map_err(|e| e.to_string())?
    }

    #[cfg(test)]
    pub async fn delete_message(&self, msg_id: &str) -> Result<(), String> {
        let msg_id = msg_id.to_string();
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            tx.execute("INSERT OR IGNORE INTO recalled_messages (thread_id, msg_id, cli_msg_id) SELECT thread_id, msg_id, cli_msg_id FROM messages WHERE msg_id = ?1", params![msg_id]).map_err(|e| e.to_string())?;
            tx.execute("DELETE FROM messages WHERE msg_id = ?1", params![msg_id]).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Store the read cursor of a conversation (monotone).
    pub async fn set_last_read(&self, thread_id: &str, ts: i64) -> Result<(), String> {
        let (thread_id, v) = (thread_id.to_string(), ts);
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            conn.execute(
                "UPDATE conversations SET last_read_ts = MAX(last_read_ts, ?1) WHERE thread_id = ?2",
                params![v, thread_id],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Store one of the local-only conversation flags (muted / pinned).
    pub async fn set_conv_flag(
        &self,
        thread_id: &str,
        column: ConvFlag,
        value: bool,
    ) -> Result<(), String> {
        let (thread_id, column, v) = (
            thread_id.to_string(),
            column.sql_name().to_string(),
            value as i64,
        );
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            // The column names come from ConvFlag, never from user input.
            conn.execute(
                &format!("UPDATE conversations SET {column} = ?1 WHERE thread_id = ?2"),
                params![v, thread_id],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Store the receipt state of one of our messages.
    pub async fn set_receipt(&self, msg_id: &str, receipt: u8) -> Result<(), String> {
        let (msg_id, v) = (msg_id.to_string(), receipt as i64);
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            conn.execute(
                "UPDATE messages SET receipt = MAX(receipt, ?1) WHERE msg_id = ?2",
                params![v, msg_id],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Store the reaction set of one message (replace: it is keyed to the
    /// message and already contains everybody).
    #[cfg(test)]
    pub async fn set_reactions(&self, msg_id: &str, reactions_json: String) -> Result<(), String> {
        let msg_id = msg_id.to_string();
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            conn.execute(
                "UPDATE messages SET reactions = ?1 WHERE msg_id = ?2",
                params![reactions_json, msg_id],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    pub async fn apply_reaction(
        &self,
        thread_id: &str,
        msg_id: &str,
        user_id: &str,
        icon: Option<String>,
    ) -> Result<(), String> {
        let (thread_id, msg_id, user_id) = (
            thread_id.to_string(),
            msg_id.to_string(),
            user_id.to_string(),
        );
        let conn = self.conn.clone();
        self.spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            let raw: Option<String> = tx
                .query_row(
                    "SELECT reactions FROM messages WHERE thread_id = ?1 AND msg_id = ?2",
                    params![thread_id, msg_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(raw) = raw {
                let mut reactions: Vec<serde_json::Value> =
                    serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                reactions.retain(|r| r["u"].as_str() != Some(&user_id));
                if let Some(icon) = icon {
                    reactions.push(serde_json::json!({"u": user_id, "i": icon}));
                }
                tx.execute(
                    "UPDATE messages SET reactions = ?1 WHERE thread_id = ?2 AND msg_id = ?3",
                    params![
                        serde_json::to_string(&reactions).map_err(|e| e.to_string())?,
                        thread_id,
                        msg_id
                    ],
                )
                .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

fn write_message(conn: &Connection, m: &StoredMessage) -> Result<(), rusqlite::Error> {
    if m.msg_id.trim().is_empty() || m.thread_id.trim().is_empty() || m.thread_type > 1 {
        return Err(rusqlite::Error::InvalidParameterName(
            "invalid message identity".into(),
        ));
    }
    let recalled: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM recalled_messages WHERE thread_id = ?1
        AND ((msg_id != '' AND msg_id = ?2) OR (cli_msg_id != '' AND cli_msg_id = ?3)))",
        params![m.thread_id, m.msg_id, m.cli_msg_id],
        |row| row.get(0),
    )?;
    if recalled {
        return Ok(());
    }
    if !m.cli_msg_id.is_empty() {
        let duplicate: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE thread_id = ?1
            AND thread_type = ?2 AND cli_msg_id = ?3 AND msg_id != ?4)",
            params![m.thread_id, m.thread_type, m.cli_msg_id, m.msg_id],
            |row| row.get(0),
        )?;
        if duplicate {
            return Ok(());
        }
    }
    let previous: Option<String> = conn
        .query_row(
            "SELECT raw FROM messages WHERE msg_id = ?1 AND thread_id = ?2",
            params![m.msg_id, m.thread_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = previous {
        let incomplete = serde_json::from_str::<serde_json::Value>(&previous)
            .ok()
            .is_none_or(|raw| raw.get("uidFrom").is_none() || raw.get("content").is_none());
        let complete = serde_json::from_str::<serde_json::Value>(&m.raw)
            .ok()
            .is_some_and(|raw| raw.get("uidFrom").is_some() && raw.get("content").is_some());
        if incomplete && complete {
            // Authoritative history can repair older local acknowledgement rows.
            // Keep receipt/reaction state; this is not a message-edit protocol.
            conn.execute("UPDATE messages SET raw = ?1, sender_id = ?2, ts = ?3,
                is_self = ?4, msg_type = ?5, cli_msg_id = CASE WHEN cli_msg_id = '' THEN ?6 ELSE cli_msg_id END
                 , search_text = ?9 WHERE msg_id = ?7 AND thread_id = ?8",
                params![m.raw, m.sender_id, m.ts, m.is_self, m.msg_type, m.cli_msg_id, m.msg_id, m.thread_id, crate::search::searchable_text(&m.raw, m.thread_type)])?;
        }
    }
    conn.execute(
        "INSERT OR IGNORE INTO messages
         (msg_id, cli_msg_id, thread_id, sender_id, ts, is_self, msg_type, raw, thread_type, receipt, reactions, search_text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            m.msg_id,
            m.cli_msg_id,
            m.thread_id,
            m.sender_id,
            m.ts,
            m.is_self as i64,
            m.msg_type,
            m.raw,
            m.thread_type,
            m.receipt as i64,
            m.reactions,
            crate::search::searchable_text(&m.raw, m.thread_type)
        ],
    )?;
    Ok(())
}

fn touch_conversation(
    conn: &Connection,
    thread_id: &str,
    thread_type: u8,
    ts: i64,
) -> Result<(), rusqlite::Error> {
    // Insert if absent; otherwise only move last_ts forward (cache, not truth).
    conn.execute(
        "INSERT INTO conversations (thread_id, thread_type, last_ts, updated_at)
         VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(thread_id) DO UPDATE SET
           last_ts = MAX(last_ts, excluded.last_ts),
           updated_at = excluded.updated_at",
        params![thread_id, thread_type as i64, ts],
    )?;
    Ok(())
}

fn row_message(row: &rusqlite::Row) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        msg_id: row.get(0)?,
        cli_msg_id: row.get(1)?,
        thread_id: row.get(2)?,
        sender_id: row.get(3)?,
        ts: row.get(4)?,
        is_self: row.get::<_, i64>(5)? != 0,
        msg_type: row.get(6)?,
        raw: row.get(7)?,
        thread_type: row.get(8).unwrap_or(0),
        receipt: row.get::<_, Option<i64>>(9)?.unwrap_or(0) as u8,
        reactions: row
            .get::<_, Option<String>>(10)?
            .unwrap_or_else(|| "[]".to_string()),
    })
}

/// Run every pending schema migration in order. Public for tests.
fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
    // Write-ahead logging keeps writer/reader separation safe.
    let mut version = conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
    if version > SCHEMA_VERSION {
        // A database from a newer build: leave it alone rather than guess.
        return Ok(());
    }
    // v0 → v1: initial schema.
    if version < 1 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS conversations (
                 thread_id   TEXT PRIMARY KEY,
                 thread_type INTEGER NOT NULL DEFAULT 0,
                 last_ts     INTEGER NOT NULL DEFAULT 0,
                 updated_at  INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS messages (
                 msg_id     TEXT PRIMARY KEY,
                 cli_msg_id TEXT NOT NULL DEFAULT '',
                 thread_id  TEXT NOT NULL,
                 sender_id  TEXT NOT NULL DEFAULT '',
                 ts         INTEGER NOT NULL,
                 is_self    INTEGER NOT NULL DEFAULT 0,
                 msg_type   TEXT NOT NULL DEFAULT '',
                 raw        TEXT NOT NULL,
                 thread_type INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_messages_thread_ts ON messages (thread_id, ts);
             CREATE INDEX IF NOT EXISTS idx_messages_thread_id_msg ON messages (thread_id, msg_id);
             COMMIT;",
        )?;
    }
    // Future migrations:
    // if version < 2 { ... }
    if version < 2 {
        // Unread cursor on conversations; per-message receipt state and
        // reactions. ALTER ADD COLUMN with a constant default is safe.
        conn.execute_batch(
            "ALTER TABLE conversations ADD COLUMN last_read_ts INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN receipt INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE messages ADD COLUMN reactions TEXT NOT NULL DEFAULT '[]';",
        )?;
    }
    if version < 3 {
        conn.execute_batch("BEGIN;
            CREATE TABLE IF NOT EXISTS recalled_messages (
                thread_id TEXT NOT NULL, msg_id TEXT NOT NULL, cli_msg_id TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(thread_id, msg_id, cli_msg_id));
            CREATE INDEX IF NOT EXISTS idx_messages_thread_cli ON messages (thread_id, thread_type, cli_msg_id);
            CREATE INDEX IF NOT EXISTS idx_recalls_message ON recalled_messages (thread_id, msg_id);
            CREATE INDEX IF NOT EXISTS idx_recalls_cli ON recalled_messages (thread_id, cli_msg_id);
            PRAGMA user_version = 3;
            COMMIT;")?;
    }
    if version < 4 {
        // Remove the old app-specific reconnect catch-up cursors. Message
        // history and recall records remain intact.
        conn.execute_batch(
            "BEGIN;
            DROP TABLE IF EXISTS sync_state;
            PRAGMA user_version = 4;
            COMMIT;",
        )?;
    }
    if version < 5 {
        conn.execute_batch(
            "BEGIN;
            CREATE TABLE history_state (
                thread_type INTEGER PRIMARY KEY, older_cursor TEXT,
                newest_ts INTEGER NOT NULL DEFAULT 0);
            PRAGMA user_version = 5;
            COMMIT;",
        )?;
    }
    if version < 6 {
        // Local-only conversation flags: muted (no notifications) and pinned
        // (kept at the top of the sidebar). ALTER ADD COLUMN with a constant
        // default is safe.
        conn.execute_batch(
            "ALTER TABLE conversations ADD COLUMN muted INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE conversations ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 6;",
        )?;
    }
    if version < 7 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch("ALTER TABLE messages ADD COLUMN search_text TEXT NOT NULL DEFAULT '';
            CREATE VIRTUAL TABLE messages_fts USING fts5(search_text, content='messages', content_rowid='rowid', tokenize='unicode61 remove_diacritics 2', prefix='2 3 4');")?;
        // Backfill in bounded batches so large caches do not fill memory on migration.
        let mut after = 0i64;
        loop {
            let rows = {
                let mut stmt = tx.prepare("SELECT rowid, raw, thread_type FROM messages WHERE rowid > ?1 ORDER BY rowid LIMIT 500")?;
                let rows = stmt
                    .query_map([after], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, u8>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            if rows.is_empty() {
                break;
            }
            for (id, raw, tt) in rows {
                tx.execute(
                    "UPDATE messages SET search_text = ?1 WHERE rowid = ?2",
                    params![crate::search::searchable_text(&raw, tt), id],
                )?;
                after = id;
            }
        }
        tx.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
            CREATE TRIGGER messages_search_insert AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, search_text) VALUES (new.rowid, new.search_text); END;
            CREATE TRIGGER messages_search_delete AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, search_text) VALUES('delete', old.rowid, old.search_text); END;
            CREATE TRIGGER messages_search_update AFTER UPDATE OF search_text ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
                INSERT INTO messages_fts(rowid, search_text) VALUES(new.rowid, new.search_text); END;
            PRAGMA user_version = 7;")?;
        tx.commit()?;
    }
    if version != SCHEMA_VERSION {
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    version = conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
    debug_assert_eq!(version, SCHEMA_VERSION);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn durable_ingest_distinguishes_new_messages_from_replays_and_recalls() {
        let db = Db::open(&temp_db("durable-dedup")).unwrap();
        let raw = json!({"msgId": "dedup", "cliMsgId": "client-dedup", "uidFrom": "friend", "idTo": "me", "ts": 100,
            "msgType": "webchat", "content": "hello"});
        let mut row = StoredMessage::from_message(
            &ZaloMessage::from_json(&raw, ThreadType::User, "me").unwrap(),
        );
        assert!(db.put_message_with_read(&row, None).await.unwrap());
        assert!(!db.put_message_with_read(&row, None).await.unwrap());
        row.msg_id = "alias".into();
        assert!(!db.put_message_with_read(&row, None).await.unwrap());
        db.recall(Recall {
            thread_id: "friend".into(),
            msg_id: "dedup".into(),
            cli_msg_id: "client-dedup".into(),
        })
        .await
        .unwrap();
        assert!(!db.put_message_with_read(&row, None).await.unwrap());
    }

    #[tokio::test]
    async fn v6_cache_migration_backfills_search_and_preserves_flags_and_receipts() {
        let path = temp_db("v6-search-backfill");
        let db = Db::open(&path).unwrap();
        let raw = json!({"msgId": "legacy-search", "uidFrom": "me", "idTo": "friend", "ts": 100, "msgType": "webchat", "content": "legacy searchable text"});
        db.put_message(&StoredMessage::from_message(
            &ZaloMessage::from_json(&raw, ThreadType::User, "me").unwrap(),
        ))
        .await
        .unwrap();
        db.set_receipt("legacy-search", 2).await.unwrap();
        db.set_conv_flag("friend", ConvFlag::Pinned, true)
            .await
            .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("DROP TRIGGER messages_search_insert; DROP TRIGGER messages_search_delete; DROP TRIGGER messages_search_update;
                DROP TABLE messages_fts; ALTER TABLE messages DROP COLUMN search_text; PRAGMA user_version = 6;").unwrap();
        }
        drop(db);
        let db = Db::open(&path).unwrap();
        let rows = db
            .search_thread("friend", "legacy search", 100)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].receipt, 2);
        assert!(db.load_conversations().await.unwrap()[0].pinned);
        migrate(&db.conn.lock().unwrap()).unwrap();
        assert_eq!(
            db.search_thread("friend", "legacy search", 100)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn saved_history_search_is_indexed_isolated_and_recall_safe() {
        let path = temp_db("fts-history");
        let db = Db::open(&path).unwrap();
        for i in 0..350 {
            let raw = json!({"msgId": format!("fts-{i}"), "cliMsgId": "", "uidFrom": "friend", "idTo": "me", "ts": i + 1,
                "msgType": "webchat", "content": if i == 0 { "Xin chào Việt Nam" } else { "ordinary message" }});
            let message = ZaloMessage::from_json(&raw, ThreadType::User, "me").unwrap();
            db.put_message(&StoredMessage::from_message(&message))
                .await
                .unwrap();
        }
        assert!(db
            .load_thread("friend", 200)
            .await
            .unwrap()
            .iter()
            .all(|m| m.msg_id != "fts-0"));
        let matches = db.search_thread("friend", "chao viet", 100).await.unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].msg_id, "fts-0");
        assert!(db
            .search_thread("other", "chao", 100)
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .search_thread("friend", "\" OR missing_word_xyz *", 100)
            .await
            .unwrap()
            .is_empty());
        let metadata = db.load_metadata(Some("friend")).await.unwrap();
        assert_eq!(metadata[0].unread, 350);
        db.recall(Recall {
            thread_id: "friend".into(),
            msg_id: "fts-0".into(),
            cli_msg_id: "".into(),
        })
        .await
        .unwrap();
        assert!(db
            .search_thread("friend", "chao", 100)
            .await
            .unwrap()
            .is_empty());
        drop(db);
        assert!(Db::open(&path)
            .unwrap()
            .search_thread("friend", "chao", 100)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn cached_windows_page_both_ways_with_equal_timestamps() {
        let db = Db::open(&temp_db("window-pages")).unwrap();
        for i in 0..20 {
            let raw = json!({"msgId": format!("window-{i}"), "uidFrom": "friend", "idTo": "me", "ts": 100,
                "msgType": "webchat", "content": format!("row {i}")});
            db.put_message(&StoredMessage::from_message(
                &ZaloMessage::from_json(&raw, ThreadType::User, "me").unwrap(),
            ))
            .await
            .unwrap();
        }
        let older = db
            .load_window("friend", WindowRequest::Older("window-10".into()), 5)
            .await
            .unwrap();
        assert_eq!(
            older.iter().map(|m| m.msg_id.as_str()).collect::<Vec<_>>(),
            ["window-5", "window-6", "window-7", "window-8", "window-9"]
        );
        let newer = db
            .load_window("friend", WindowRequest::Newer("window-10".into()), 5)
            .await
            .unwrap();
        assert_eq!(newer[0].msg_id, "window-11");
        assert_eq!(newer[4].msg_id, "window-15");
        let around = db
            .load_window("friend", WindowRequest::Around("window-10".into()), 6)
            .await
            .unwrap();
        assert_eq!(
            around.iter().map(|m| m.msg_id.as_str()).collect::<Vec<_>>(),
            [
                "window-8",
                "window-9",
                "window-10",
                "window-11",
                "window-12",
                "window-13"
            ]
        );
        assert!(db
            .load_window("other", WindowRequest::Around("window-10".into()), 6)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn receipts_and_reactions_update_messages_without_a_loaded_thread() {
        let db = Db::open(&temp_db("evicted-events")).unwrap();
        let raw = json!({"msgId": "evicted", "uidFrom": "me", "idTo": "friend", "ts": 100, "msgType": "webchat", "content": "hello"});
        db.put_message(&StoredMessage::from_message(
            &ZaloMessage::from_json(&raw, ThreadType::User, "me").unwrap(),
        ))
        .await
        .unwrap();
        db.set_receipt("evicted", 2).await.unwrap();
        db.set_receipt("evicted", 1).await.unwrap();
        db.apply_reaction("friend", "evicted", "alice", Some("heart".into()))
            .await
            .unwrap();
        db.apply_reaction("other", "evicted", "bob", Some("sad".into()))
            .await
            .unwrap();
        let rows = db.load_thread("friend", 1).await.unwrap();
        assert_eq!(rows[0].receipt, 2);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&rows[0].reactions).unwrap(),
            json!([{"u": "alice", "i": "heart"}])
        );
        db.apply_reaction("friend", "evicted", "alice", None)
            .await
            .unwrap();
        assert_eq!(
            db.load_thread("friend", 1).await.unwrap()[0].reactions,
            "[]"
        );
    }

    #[tokio::test]
    async fn catchup_checkpoint_advances_only_with_a_complete_committed_page() {
        let path = temp_db("catchup-checkpoint");
        let db = Db::open(&path).unwrap();
        let state = HistoryState {
            thread_type: 0,
            older_cursor: Some("old-scroll-cursor".into()),
            newest_ts: 100,
        };
        db.put_history_checkpoint(
            vec![test_msg("1", 100, "friend1", 0)],
            0,
            Some(state.clone()),
        )
        .await
        .unwrap();
        // Partial recovery saves the page, retaining the previous completed boundary.
        db.put_history_checkpoint(vec![test_msg("3", 300, "friend1", 0)], 0, None)
            .await
            .unwrap();
        assert_eq!(
            Db::open(&path).unwrap().load_history_state().await.unwrap(),
            vec![state.clone()]
        );
        let complete = HistoryState {
            newest_ts: 300,
            ..state.clone()
        };
        let mut invalid = test_msg("bad", 400, "friend1", 0);
        invalid.msg_id.clear();
        assert!(db
            .put_history_checkpoint(
                vec![test_msg("2", 200, "friend1", 0), invalid],
                0,
                Some(complete.clone())
            )
            .await
            .is_err());
        assert_eq!(db.load_history_state().await.unwrap(), vec![state]);
        assert_eq!(db.load_thread("friend1", 20).await.unwrap().len(), 2);
        db.put_history_checkpoint(
            vec![test_msg("2", 200, "friend1", 0)],
            0,
            Some(complete.clone()),
        )
        .await
        .unwrap();
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.load_history_state().await.unwrap(), vec![complete]);
        assert_eq!(reopened.load_thread("friend1", 20).await.unwrap().len(), 3);
        let _ = std::fs::remove_file(path);
    }

    fn raw_msg(id: &str, ts: i64) -> serde_json::Value {
        json!({
            "uidFrom": "friend1", "idTo": "me1", "msgId": id,
            "cliMsgId": format!("c{id}"), "ts": ts, "msgType": "webchat",
            "msg": { "content": format!("body {id}") },
        })
    }

    fn test_msg(id: &str, ts: i64, thread: &str, tt: u8) -> StoredMessage {
        // Groups take their thread id from `idTo`; DMs from the sender.
        let raw = if tt == 1 {
            json!({
                "uidFrom": "friend1", "idTo": thread, "msgId": id,
                "cliMsgId": format!("c{id}"), "ts": ts, "msgType": "webchat",
                "msg": { "content": format!("body {id}") },
            })
        } else {
            raw_msg(id, ts)
        };
        let m = ZaloMessage::from_json(&raw, thread_type_from_code(tt), "me1").expect("decodes");
        assert_eq!(
            m.thread_id, thread,
            "thread_of derives the thread from the raw json"
        );
        StoredMessage::from_message(&m)
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("zalogtk-test-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[tokio::test]
    async fn mute_and_pin_flags_persist_and_survive_reopening() {
        let path = temp_db("conv-flags");
        let db = Db::open(&path).unwrap();
        db.upsert_conversation("friend1", 0, 100).await.unwrap();
        db.set_conv_flag("friend1", super::ConvFlag::Muted, true)
            .await
            .unwrap();
        db.set_conv_flag("friend1", super::ConvFlag::Pinned, true)
            .await
            .unwrap();
        // A later conversation touch must not reset the flags.
        db.upsert_conversation("friend1", 0, 200).await.unwrap();
        let reopened = Db::open(&path).unwrap();
        let convs = reopened.load_conversations().await.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].flags(), (true, true), "mute+pin survive reopen");
        db.set_conv_flag("friend1", super::ConvFlag::Muted, false)
            .await
            .unwrap();
        let convs = reopened.load_conversations().await.unwrap();
        assert_eq!(convs[0].flags(), (false, true), "unmute keeps the pin");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn older_schema_gains_the_flag_columns() {
        // A v5 database (pre-flags) must migrate cleanly.
        let path = temp_db("v5-upgrade");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversations (thread_id TEXT PRIMARY KEY, thread_type INTEGER NOT NULL DEFAULT 0,
                    last_ts INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0, last_read_ts INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE messages (msg_id TEXT PRIMARY KEY, cli_msg_id TEXT NOT NULL DEFAULT '', thread_id TEXT NOT NULL,
                    sender_id TEXT NOT NULL DEFAULT '', ts INTEGER NOT NULL, is_self INTEGER NOT NULL DEFAULT 0,
                    msg_type TEXT NOT NULL DEFAULT '', raw TEXT NOT NULL, thread_type INTEGER NOT NULL DEFAULT 0,
                    receipt INTEGER NOT NULL DEFAULT 0, reactions TEXT NOT NULL DEFAULT '[]');
                 INSERT INTO conversations VALUES ('f1', 0, 10, 10, 5);
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let convs = db.load_conversations().await.unwrap();
        assert_eq!(convs[0].thread_id, "f1");
        assert_eq!(convs[0].flags(), (false, false));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn authoritative_frame_repairs_legacy_acknowledgement_without_losing_decorations() {
        let path = temp_db("legacy-ack-repair");
        let db = Db::open(&path).unwrap();
        let mut legacy = test_msg("1", 100, "friend1", 0);
        legacy.raw = json!({"msgId": "1"}).to_string();
        db.put_message(&legacy).await.unwrap();
        db.set_receipt("1", 2).await.unwrap();
        db.set_reactions("1", r#"[{"u":"me","i":"/-heart"}]"#.into())
            .await
            .unwrap();
        let raw = json!({"uidFrom": "friend1", "idTo": "me1", "msgId": "1", "cliMsgId": "c1",
            "ts": 101, "msgType": "webchat", "content": "recovered text"});
        let frame = ZaloMessage::from_json(&raw, ThreadType::User, "me1").unwrap();
        db.put_history(vec![StoredMessage::from_message(&frame)], 0)
            .await
            .unwrap();
        let saved = Db::open(&path)
            .unwrap()
            .load_thread("friend1", 20)
            .await
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].receipt, 2);
        assert!(saved[0].reactions.contains("/-heart"));
        assert_eq!(saved[0].ts, 101);
        assert_eq!(
            saved[0].clone().into_message("me1").unwrap().text(),
            Some("recovered text")
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn new_conversation_message_and_read_cursor_commit_together() {
        let path = temp_db("message-read-cursor");
        let db = Db::open(&path).unwrap();
        db.put_message_with_read(&test_msg("1", 100, "friend1", 0), Some(100))
            .await
            .unwrap();
        let restored = Db::open(&path).unwrap().load_conversations().await.unwrap();
        assert_eq!(restored[0].last_read_ts, 100);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn v2_migration_preserves_rows_and_removes_sync_state() {
        let path = temp_db("migration-v2");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE conversations (thread_id TEXT PRIMARY KEY, thread_type INTEGER NOT NULL DEFAULT 0,
            last_ts INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0, last_read_ts INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE messages (msg_id TEXT PRIMARY KEY, cli_msg_id TEXT NOT NULL DEFAULT '', thread_id TEXT NOT NULL,
            sender_id TEXT NOT NULL DEFAULT '', ts INTEGER NOT NULL, is_self INTEGER NOT NULL DEFAULT 0,
            msg_type TEXT NOT NULL DEFAULT '', raw TEXT NOT NULL, thread_type INTEGER NOT NULL DEFAULT 0,
            receipt INTEGER NOT NULL DEFAULT 0, reactions TEXT NOT NULL DEFAULT '[]');
            INSERT INTO conversations VALUES ('friend1', 0, 100, 100, 50);
            INSERT INTO messages VALUES ('1', 'c1', 'friend1', 'friend1', 100, 0, 'webchat', '{}', 0, 2, '[]');
            PRAGMA user_version = 2;").unwrap();
        drop(conn);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.load_conversations().await.unwrap()[0].last_read_ts, 50);
        assert_eq!(db.load_thread("friend1", 20).await.unwrap()[0].receipt, 2);
        assert_eq!(
            db.conn
                .lock()
                .unwrap()
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        assert!(!db.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_state')",
            [],
            |row| row.get::<_, bool>(0),
        ).unwrap());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn global_history_page_commits_all_conversations_together() {
        let path = temp_db("global-history");
        let db = Db::open(&path).unwrap();
        let first = test_msg("1", 100, "g1", 1);
        let second = test_msg("2", 200, "g2", 1);
        db.put_history(vec![second.clone(), first.clone()], 1)
            .await
            .unwrap();
        db.put_history(vec![first, second], 1).await.unwrap();
        let reopened = Db::open(&path).unwrap();
        let conversations = reopened.load_conversations().await.unwrap();
        assert_eq!(conversations.len(), 2);
        assert_eq!(reopened.load_thread("g1", 20).await.unwrap()[0].ts, 100);
        assert_eq!(reopened.load_thread("g2", 20).await.unwrap()[0].ts, 200);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn failed_page_rolls_back_messages_and_conversations() {
        let path = temp_db("history-rollback");
        let db = Db::open(&path).unwrap();
        db.put_history(vec![test_msg("1", 100, "g1", 1)], 1)
            .await
            .unwrap();
        let mut invalid = test_msg("3", 300, "g3", 1);
        invalid.msg_id.clear();
        assert!(db
            .put_history(vec![test_msg("2", 200, "g2", 1), invalid], 1)
            .await
            .is_err());
        assert!(db.load_thread("g2", 20).await.unwrap().is_empty());
        assert_eq!(db.load_conversations().await.unwrap().len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn client_id_dedup_is_scoped_to_the_correct_conversation() {
        let path = temp_db("client-dedup");
        let db = Db::open(&path).unwrap();
        let first = test_msg("1", 100, "g1", 1);
        let mut duplicate = first.clone();
        duplicate.msg_id = "different-server-id".into();
        db.put_message(&first).await.unwrap();
        db.put_message(&duplicate).await.unwrap();
        let mut other = test_msg("2", 100, "g2", 1);
        other.cli_msg_id = first.cli_msg_id.clone();
        db.put_message(&other).await.unwrap();
        assert_eq!(db.load_thread("g1", 20).await.unwrap().len(), 1);
        assert_eq!(db.load_thread("g2", 20).await.unwrap().len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn recalls_before_history_and_after_restart_prevent_resurrection() {
        let path = temp_db("recall-replay");
        let db = Db::open(&path).unwrap();
        db.recall(Recall {
            thread_id: "friend1".into(),
            msg_id: "1".into(),
            cli_msg_id: "c1".into(),
        })
        .await
        .unwrap();
        db.put_message(&test_msg("1", 100, "friend1", 0))
            .await
            .unwrap();
        assert!(db.load_thread("friend1", 20).await.unwrap().is_empty());
        let reopened = Db::open(&path).unwrap();
        let mut echo = test_msg("2", 100, "friend1", 0);
        echo.cli_msg_id = "c1".into();
        reopened.put_history(vec![echo], 0).await.unwrap();
        assert!(reopened
            .load_thread("friend1", 20)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(reopened.load_recalls().await.unwrap().len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn older_local_pages_preserve_equal_timestamp_order_without_network() {
        let path = temp_db("offline-pages");
        let db = Db::open(&path).unwrap();
        for id in ["c", "a", "b", "d"] {
            db.put_message(&test_msg(id, 100, "friend1", 0))
                .await
                .unwrap();
        }
        let reopened = Db::open(&path).unwrap();
        let latest = reopened.load_thread("friend1", 2).await.unwrap();
        assert_eq!(
            latest.iter().map(|m| m.msg_id.as_str()).collect::<Vec<_>>(),
            ["b", "d"]
        );
        let older = reopened.load_older_thread("friend1", "b", 2).await.unwrap();
        assert_eq!(
            older.iter().map(|m| m.msg_id.as_str()).collect::<Vec<_>>(),
            ["c", "a"]
        );
        assert!(older.iter().all(|m| m.ts == 100));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn local_sent_text_restores_without_login_or_server_echo() {
        let path = temp_db("local-send-restore");
        let db = Db::open(&path).unwrap();
        let raw = json!({"uidFrom": "me1", "idTo": "friend1", "msgId": "sent", "cliMsgId": "csent", "ts": 123, "msgType": "webchat", "content": "saved text"});
        let mut message = ZaloMessage::from_json(&raw, ThreadType::User, "me1").unwrap();
        message.raw = json!({"error_code": 0});
        db.put_message(&StoredMessage::from_message(&message))
            .await
            .unwrap();
        let restored = Db::open(&path)
            .unwrap()
            .load_thread("friend1", 20)
            .await
            .unwrap()[0]
            .clone()
            .into_message("")
            .unwrap();
        assert_eq!(restored.text(), Some("saved text"));
        assert!(restored.is_self);
        assert_eq!(restored.thread_id, "friend1");
        assert_eq!(restored.ts, 123);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn message_round_trip_and_restoration() {
        let path = temp_db("roundtrip");
        let db = Db::open(&path).expect("open");

        let m = test_msg("1", 100, "friend1", 0);
        db.put_message(&m).await.expect("write");

        let convs = db.load_conversations().await.expect("convs");
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].thread_id, "friend1");
        assert_eq!(convs[0].last_ts, 100);
        assert_eq!(convs[0].thread_type, 0);

        let loaded = db.load_thread("friend1", 200).await.expect("thread");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].msg_id, "1");
        let restored = loaded[0].clone().into_message("me1").expect("restores");
        assert_eq!(restored.msg_id, "1");
        assert_eq!(restored.ts, 100);
        assert_eq!(restored.thread_type, ThreadType::User);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn writes_are_idempotent() {
        let path = temp_db("idempotent");
        let db = Db::open(&path).expect("open");
        let m = test_msg("7", 700, "friend1", 0);
        db.put_message(&m).await.expect("write 1");
        db.put_message(&m).await.expect("write 2 (duplicate id)");
        let loaded = db.load_thread("friend1", 200).await.expect("thread");
        assert_eq!(loaded.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn batch_insert_with_overlap_and_ordering() {
        let path = temp_db("batch");
        let db = Db::open(&path).expect("open");
        // Newest first, as history pages arrive; overlapping ids included.
        let batch = vec![
            test_msg("30", 300, "friend1", 0),
            test_msg("25", 250, "friend1", 0),
            test_msg("20", 200, "friend1", 0),
        ];
        db.put_messages(batch, 0).await.expect("batch 1");
        let batch2 = vec![
            test_msg("25", 250, "friend1", 0),
            test_msg("15", 150, "friend1", 0),
        ];
        db.put_messages(batch2, 0).await.expect("batch 2");

        let loaded = db.load_thread("friend1", 200).await.expect("thread");
        let ids: Vec<&str> = loaded.iter().map(|m| m.msg_id.as_str()).collect();
        assert_eq!(
            ids,
            ["15", "20", "25", "30"],
            "newest last, overlaps merged"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn conversation_last_ts_never_moves_back() {
        let path = temp_db("touch");
        let db = Db::open(&path).expect("open");
        db.put_message(&test_msg("1", 500, "friend1", 0))
            .await
            .expect("w1");
        db.put_message(&test_msg("0", 100, "friend1", 0))
            .await
            .expect("w2 (older)");
        let convs = db.load_conversations().await.expect("convs");
        assert_eq!(convs[0].last_ts, 500);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn receipt_reactions_and_read_cursor_survive_reopen() {
        let path = temp_db("decor");
        let db = Db::open(&path).expect("open");
        db.put_message(&test_msg("1", 100, "friend1", 0))
            .await
            .expect("w1");
        db.set_receipt("1", 2).await.expect("receipt");
        db.set_reactions(
            "1",
            r#"[{"u":"u1","i":"/-heart"},{"u":"u2","i":":>"}]"#.to_string(),
        )
        .await
        .expect("reactions");
        db.set_last_read("friend1", 100).await.expect("read cursor");

        let reopened = Db::open(&path).expect("reopen");
        let loaded = reopened.load_thread("friend1", 200).await.expect("thread");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].receipt, 2);
        assert_eq!(
            loaded[0].reactions,
            r#"[{"u":"u1","i":"/-heart"},{"u":"u2","i":":>"}]"#
        );

        let convs = reopened.load_conversations().await.expect("convs");
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].last_read_ts, 100);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn read_cursor_never_moves_back() {
        let path = temp_db("decor-monotone");
        let db = Db::open(&path).expect("open");
        db.put_message(&test_msg("1", 100, "friend1", 0))
            .await
            .expect("w1");
        db.set_last_read("friend1", 250).await.expect("cursor");
        db.set_last_read("friend1", 120)
            .await
            .expect("older cursor ignored");
        let convs = db.load_conversations().await.expect("convs");
        assert_eq!(convs[0].last_read_ts, 250);
        // Receipt monotonicity is the model's job; the cache takes the value
        // it is given (the UI only sends upgrades).
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn limit_and_thread_isolation() {
        let path = temp_db("isolation");
        let db = Db::open(&path).expect("open");
        let mut batch = vec![
            test_msg("g1", 10, "group9", 1),
            test_msg("g2", 20, "group9", 1),
        ];
        batch.push(test_msg("u1", 30, "friend1", 0));
        db.put_messages(batch[..2].to_vec(), 1)
            .await
            .expect("batch group");
        db.put_message(&batch[2]).await.expect("single dm");

        let dm = db.load_thread("friend1", 200).await.expect("dm");
        assert_eq!(dm.len(), 1);
        let grp = db.load_thread("group9", 200).await.expect("group");
        assert_eq!(grp.len(), 2);
        // Respect the limit, keeping the newest.
        let capped = db.load_thread("group9", 1).await.expect("capped");
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].msg_id, "g2");
        let convs = db.load_conversations().await.expect("convs");
        assert_eq!(convs.len(), 2, "both conversations cached");
        assert_eq!(convs[0].thread_id, "friend1", "newest activity first");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn delete_removes_recalled_message() {
        let path = temp_db("delete");
        let db = Db::open(&path).expect("open");
        db.put_message(&test_msg("1", 100, "friend1", 0))
            .await
            .expect("write");
        db.delete_message("1").await.expect("delete");
        let loaded = db.load_thread("friend1", 200).await.expect("thread");
        assert!(loaded.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn empty_new_conversation_is_persisted_and_loaded() {
        let path = temp_db("new-conversation");
        let db = Db::open(&path).expect("open");
        db.upsert_conversation("friend9", 0, 100)
            .await
            .expect("upsert DM");
        db.upsert_conversation("group9", 1, 200)
            .await
            .expect("upsert group");
        let convs = db.load_conversations().await.expect("load");
        assert_eq!(convs.len(), 2);
        assert_eq!(
            (convs[0].thread_id.as_str(), convs[0].thread_type),
            ("group9", 1)
        );
        assert_eq!(
            (convs[1].thread_id.as_str(), convs[1].thread_type),
            ("friend9", 0)
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn reopening_runs_migrations_from_version_zero() {
        // Simulate a v0 database (fresh file, user_version 0): opening it must
        // bring it to the current schema without losing older data written
        // with the same structural layout.
        let path = temp_db("migrate");
        {
            let db = Db::open(&path).expect("open v0→v1");
            // Sanity: user_version stamped.
            // (checked below on reopen)
            db.put_message(&test_msg("1", 100, "friend1", 0))
                .await
                .expect("write");
            assert_eq!(db.load_thread("friend1", 10).await.unwrap().len(), 1);
        }
        // Reopen: migrations must be idempotent and data must survive.
        let db = Db::open(&path).expect("reopen");
        {
            let conn = db.conn.lock().unwrap();
            let v: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, SCHEMA_VERSION);
            let tables: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('conversations','messages')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tables, 2);
        }
        let loaded = db
            .load_thread("friend1", 10)
            .await
            .expect("thread after reopen");
        assert_eq!(loaded.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn database_from_a_newer_build_is_left_alone() {
        let path = temp_db("newer");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 10)
                .unwrap();
        }
        let db = Db::open(&path).expect("open does not fail on a newer schema");
        let conn = db.conn.lock().unwrap();
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION + 10, "never downgrade someone's cache");
        let _ = std::fs::remove_file(&path);
    }
}
