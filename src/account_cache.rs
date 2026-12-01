//! Account-specific cache restoration, including the one-time legacy import.

use std::path::{Path, PathBuf};

use crate::{
    contacts::Snapshot,
    db::{Db, HistoryState, Recall, StoredConversation},
    store,
};

pub struct AccountCache {
    pub uid: String,
    pub db: Option<Db>,
    pub contacts: Snapshot,
    pub recalls: Vec<Recall>,
    pub conversations: Vec<StoredConversation>,
    pub history: Vec<HistoryState>,
}

impl AccountCache {
    pub fn empty(uid: String) -> Self {
        Self {
            contacts: Snapshot {
                own_uid: uid.clone(),
                ..Default::default()
            },
            uid,
            db: None,
            recalls: Vec::new(),
            conversations: Vec::new(),
            history: Vec::new(),
        }
    }
}

/// `last_account.json` is separate from legacy contacts, which remain untouched.
pub fn last_account(root: &Path) -> Result<Option<(String, bool)>, String> {
    match Snapshot::load(&root.join("last_account.json"))? {
        Some(marker) => Ok(Some((marker.own_uid, false))),
        None => {
            Ok(Snapshot::load(&root.join("contacts.json"))?
                .map(|snapshot| (snapshot.own_uid, true)))
        }
    }
}

#[cfg(test)]
pub async fn load(root: PathBuf, uid: String, import_legacy: bool) -> Result<AccountCache, String> {
    load_scoped(
        root,
        uid,
        import_legacy,
        None,
        crate::session_scope::Scope::new(),
    )
    .await
}

pub async fn load_scoped(
    root: PathBuf,
    uid: String,
    import_legacy: bool,
    my_cloud_id: Option<String>,
    scope: crate::session_scope::Scope,
) -> Result<AccountCache, String> {
    let identity = uid.clone();
    let worker_scope = scope.clone();
    let (db, contacts) = tokio::task::spawn_blocking(move || {
        worker_scope.run_blocking(|| {
            let directory = store::account_dir(&root, &identity);
            std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
            }
            let path = directory.join("messages.db");
            let legacy = if import_legacy {
                Snapshot::load(&root.join("contacts.json"))?
                    .filter(|snapshot| snapshot.own_uid == identity)
            } else {
                None
            };
            if legacy.is_some() && !path.exists() && root.join("messages.db").exists() {
                Db::open(&root.join("messages.db"))
                    .map_err(|e| e.to_string())?
                    .copy_to(&path)?;
            }
            let db = Db::open(&path).map_err(|e| e.to_string())?;
            let contacts_path = directory.join("contacts.json");
            let mut contacts = Snapshot::load(&contacts_path)?
                .filter(|snapshot| snapshot.own_uid == identity)
                .or(legacy)
                .unwrap_or_else(|| Snapshot {
                    own_uid: identity.clone(),
                    ..Default::default()
                });
            if let Some(id) = my_cloud_id {
                contacts.my_cloud_id = Some(id);
            }
            contacts.save(&contacts_path)?;
            Snapshot {
                own_uid: identity,
                ..Default::default()
            }
            .save(&root.join("last_account.json"))?;
            Ok::<_, String>((db, contacts))
        })
    })
    .await
    .map_err(|e| e.to_string())???;
    let db = db.with_scope(scope);
    let recalls = db.load_recalls().await?;
    let conversations = db.load_conversations().await?;
    let history = db.load_history_state().await?;
    Ok(AccountCache {
        uid,
        db: Some(db),
        contacts,
        recalls,
        conversations,
        history,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_wal_import_and_account_switch_keep_overlapping_ids_separate() {
        let root = std::env::temp_dir().join(format!("zalogtk-accounts-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        Snapshot {
            own_uid: "account-a".into(),
            ..Default::default()
        }
        .save(&root.join("contacts.json"))
        .unwrap();
        let legacy = Db::open(&root.join("messages.db")).unwrap();
        let raw = serde_json::json!({"uidFrom": "friend", "idTo": "account-a", "msgId": "same-id", "ts": 123,
            "msgType": "webchat", "content": "A's message"});
        let message =
            zca_rust::ZaloMessage::from_json(&raw, zca_rust::ThreadType::User, "account-a")
                .unwrap();
        legacy
            .put_message(&crate::db::StoredMessage::from_message(&message))
            .await
            .unwrap();
        assert_eq!(
            last_account(&root).unwrap(),
            Some(("account-a".into(), true))
        );
        let a = load_scoped(
            root.clone(),
            "account-a".into(),
            true,
            Some("cloud-a".into()),
            crate::session_scope::Scope::new(),
        )
        .await
        .unwrap();
        assert_eq!(a.contacts.my_cloud_id.as_deref(), Some("cloud-a"));
        assert_eq!(a.conversations.len(), 1);
        assert_eq!(
            a.db.unwrap().load_thread("friend", 20).await.unwrap()[0]
                .clone()
                .into_message("account-a")
                .unwrap()
                .text(),
            Some("A's message")
        );
        let b = load(root.clone(), "account-b".into(), false).await.unwrap();
        assert!(b.conversations.is_empty());
        assert_eq!(b.contacts.my_cloud_id, None);
        let mut raw_b = raw.clone();
        raw_b["idTo"] = "account-b".into();
        raw_b["content"] = "B's message".into();
        let message_b =
            zca_rust::ZaloMessage::from_json(&raw_b, zca_rust::ThreadType::User, "account-b")
                .unwrap();
        b.db.unwrap()
            .put_message(&crate::db::StoredMessage::from_message(&message_b))
            .await
            .unwrap();
        assert_eq!(
            last_account(&root).unwrap(),
            Some(("account-b".into(), false))
        );
        let a = load(root.clone(), "account-a".into(), false).await.unwrap();
        let b = load(root.clone(), "account-b".into(), false).await.unwrap();
        assert_eq!(a.contacts.my_cloud_id.as_deref(), Some("cloud-a"));
        assert_eq!(
            a.db.unwrap().load_thread("friend", 20).await.unwrap()[0]
                .clone()
                .into_message("account-a")
                .unwrap()
                .text(),
            Some("A's message")
        );
        assert_eq!(
            b.db.unwrap().load_thread("friend", 20).await.unwrap()[0]
                .clone()
                .into_message("account-b")
                .unwrap()
                .text(),
            Some("B's message")
        );
        assert!(
            root.join("messages.db").exists(),
            "the legacy original is preserved"
        );
        drop(legacy);
        let _ = std::fs::remove_dir_all(root);
    }
}
