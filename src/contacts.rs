//! Last successful contact metadata, stored separately from SQLite messages.
//! Failed refreshes never write an empty replacement. Includes the account ID
//! so online restoration cannot apply another account's contact names.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub own_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub my_cloud_id: Option<String>,
    pub friends: HashMap<String, String>,
    pub groups: HashMap<String, String>,
    pub avatars: HashMap<String, Option<String>>,
}

impl Snapshot {
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let snapshot: Self =
            serde_json::from_slice(&bytes).map_err(|_| "invalid saved contact metadata")?;
        if snapshot.own_uid.trim().is_empty() {
            return Err("saved contact metadata has no account ID".into());
        }
        Ok(Some(snapshot))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if self.own_uid.trim().is_empty() {
            return Err("contact snapshot has no account ID".into());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp).map_err(|e| e.to_string())?;
        file.write_all(&serde_json::to_vec(self).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        std::fs::rename(temp, path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_round_trip_and_invalid_replacement_preserve_last_snapshot() {
        let path = std::env::temp_dir().join(format!(
            "zalogtk-contact-snapshot-{}.json",
            std::process::id()
        ));
        let snapshot = Snapshot {
            own_uid: "me".into(),
            friends: HashMap::from([("1".into(), "Alice".into())]),
            avatars: HashMap::from([("1".into(), Some("https://example.test/a".into()))]),
            ..Default::default()
        };
        snapshot.save(&path).unwrap();
        assert!(Snapshot::default().save(&path).is_err());
        let restored = Snapshot::load(&path).unwrap().unwrap();
        assert_eq!(restored.friends, snapshot.friends);
        assert_eq!(restored.avatars, snapshot.avatars);
        let _ = std::fs::remove_file(path);
    }
}
