//! The local SQLite message cache.
//!
//! A cache, deliberately not a second source of truth: Zalo's server owns the
//! data, this only makes restarts fast and offline browsing possible. Writes
//! are idempotent (primary keys + INSERT OR IGNORE), batches run in
//! transactions, and every call is CPU-cheap SQL moved onto blocking threads
//! so the GTK main loop never waits for the disk.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection};
use zca_rust::{ThreadType, ZaloMessage};

/// Current schema version (`PRAGMA user_version`). Bump and add a migration
/// step in [`migrate`] whenever the schema changes.
const SCHEMA_VERSION: i64 = 2;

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
        Self {
            msg_id: m.msg_id.clone(),
            cli_msg_id: m.cli_msg_id.clone(),
            thread_id: m.thread_id.clone(),
            sender_id: m.uid_from.clone(),
            ts: m.ts,
            is_self: m.is_self,
            msg_type: m.msg_type.clone(),
            raw: m.raw.to_string(),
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
        ZaloMessage::from_json(&raw, tt, own_uid)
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
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Store one message and touch its conversation, in one transaction.
    /// Idempotent: a duplicate id updates nothing.
    pub async fn put_message(&self, m: &StoredMessage) -> Result<(), String> {
        let m = m.clone();
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            write_message(&tx, &m).map_err(|e| e.to_string())?;
            touch_conversation(&tx, &m.thread_id, m.thread_type, m.ts)
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Batch-store messages of one conversation (history pages, cache merges)
    /// in a single transaction, then touch the conversation once.
    pub async fn put_messages(
        &self,
        msgs: Vec<StoredMessage>,
        thread_type: u8,
    ) -> Result<(), String> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let last_ts = msgs.iter().map(|m| m.ts).max().unwrap_or(0);
            let thread_id = msgs.first().map(|m| m.thread_id.clone());
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            for m in &msgs {
                write_message(&tx, m).map_err(|e| e.to_string())?;
            }
            if let Some(tid) = thread_id {
                touch_conversation(&tx, &tid, thread_type, last_ts).map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Cached conversations, newest activity first (for the startup sidebar).
    pub async fn load_conversations(&self) -> Result<Vec<StoredConversation>, String> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let mut stmt = conn
                .prepare("SELECT thread_id, thread_type, last_ts, last_read_ts FROM conversations ORDER BY last_ts DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(StoredConversation {
                        thread_id: row.get(0)?,
                        thread_type: row.get(1)?,
                        last_ts: row.get(2)?,
                        last_read_ts: row.get(3).unwrap_or(0),
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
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
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT msg_id, cli_msg_id, thread_id, sender_id, ts, is_self, msg_type, raw, thread_type, receipt, reactions
                     FROM messages WHERE thread_id = ?1
                     ORDER BY ts DESC, msg_id DESC LIMIT ?2",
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
    pub async fn delete_message(&self, msg_id: &str) -> Result<(), String> {
        let msg_id = msg_id.to_string();
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            conn.execute("DELETE FROM messages WHERE msg_id = ?1", params![msg_id])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| format!("cache task failed: {e}"))?
    }

    /// Store the read cursor of a conversation (monotone).
    pub async fn set_last_read(&self, thread_id: &str, ts: i64) -> Result<(), String> {
        let (thread_id, v) = (thread_id.to_string(), ts);
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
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

    /// Store the receipt state of one of our messages.
    pub async fn set_receipt(&self, msg_id: &str, receipt: u8) -> Result<(), String> {
        let (msg_id, v) = (msg_id.to_string(), receipt as i64);
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn.lock().map_err(|_| "database is locked".to_string())?;
            conn.execute(
                "UPDATE messages SET receipt = ?1 WHERE msg_id = ?2",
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
    pub async fn set_reactions(&self, msg_id: &str, reactions_json: String) -> Result<(), String> {
        let msg_id = msg_id.to_string();
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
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
}

fn write_message(conn: &Connection, m: &StoredMessage) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT OR IGNORE INTO messages
         (msg_id, cli_msg_id, thread_id, sender_id, ts, is_self, msg_type, raw, thread_type, receipt, reactions)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
            m.reactions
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
    // if version < 3 { ... }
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
        drop(conn);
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
