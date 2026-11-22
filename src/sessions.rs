//! Where the Zalo web session (the login cookies) persists. The session is a
//! secret, so the OS keyring is used first: the Secret Service
//! (`org.freedesktop.secrets` — GNOME Keyring, KWallet) on Linux, the Windows
//! Credential Manager on Windows and the Apple Keychain on macOS. Systems
//! without a working keyring fall back to the previous mode-0600 credentials
//! file, and a file session migrates into the keyring automatically once one
//! becomes reachable.

use zca_rust::Credentials;

/// The keyring service and account under which the session is stored.
const SERVICE: &str = "io.github.zalogtk";
const ACCOUNT: &str = "zalo-session";

/// Where a session was loaded from, or where a save ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Keyring,
    File,
}

/// The session as a JSON string to hand to [`from_json`], or `None` when no
/// session is stored. The keyring is preferred; any keyring failure (missing
/// Secret Service, locked collection) falls through to the credentials file.
pub fn load() -> Result<Option<(String, Source)>, String> {
    if let Ok(entry) = keyring::Entry::new(SERVICE, ACCOUNT) {
        if let Ok(json) = entry.get_password() {
            if !json.is_empty() {
                return Ok(Some((json, Source::Keyring)));
            }
        }
        // No keyring copy (or the service is unreachable): try the file.
    }
    let path = crate::store::credentials_path();
    match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => Ok(Some((
            String::from_utf8_lossy(&bytes).into_owned(),
            Source::File,
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(_) => Ok(None),
    }
}

/// Persist the session JSON. Returns the storage that now holds it. The
/// keyring is tried first; on any keyring failure the mode-0600 file is
/// written instead, so a session survives even on systems without a keyring
/// daemon. When the keyring write succeeds, the plain file is removed: one
/// copy of a secret.
pub fn store(json: &str) -> Result<Source, String> {
    if let Ok(entry) = keyring::Entry::new(SERVICE, ACCOUNT) {
        if entry.set_password(json).is_ok() {
            let path = crate::store::credentials_path();
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    // The keyring copy is in place; the stray file is not
                    // fatal, but report it.
                    return Err(format!(
                        "keyring updated, but the old credentials file could not be removed: {e}"
                    ));
                }
            }
            return Ok(Source::Keyring);
        }
    }
    store_in_file(json).map(|_| Source::File)
}

/// Stamp out the (still-migrating) file copy: pretty JSON, mode 0600.
fn store_in_file(json: &str) -> Result<(), String> {
    let path = crate::store::credentials_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| e.to_string())?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        file.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, json).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Remove every stored session (logout): the keyring entry and the file.
pub fn clear() -> Result<(), String> {
    let keyring = keyring::Entry::new(SERVICE, ACCOUNT).and_then(|entry| entry.delete_credential());
    let keyring = match keyring {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("system keyring: {e}")),
    };
    let file = match std::fs::remove_file(crate::store::credentials_path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("credentials file: {e}")),
    };
    deletion_result(keyring, file)
}

fn deletion_result(keyring: Result<(), String>, file: Result<(), String>) -> Result<(), String> {
    let errors: Vec<_> = [keyring, file]
        .into_iter()
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Parse a stored session JSON into zca-rs credentials.
pub fn from_json(json: &str) -> Result<Credentials, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

/// Serialize credentials into the form [`load`]/[`store`] exchange them in.
pub fn to_json(creds: &Credentials) -> Result<String, String> {
    serde_json::to_string(creds).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_requires_both_stores_and_is_idempotent_when_absent() {
        assert!(deletion_result(Ok(()), Ok(())).is_ok());
        assert_eq!(
            deletion_result(Err("locked keyring".into()), Ok(())).unwrap_err(),
            "locked keyring"
        );
        assert_eq!(
            deletion_result(Ok(()), Err("file denied".into())).unwrap_err(),
            "file denied"
        );
        assert_eq!(
            deletion_result(Err("keyring".into()), Err("file".into())).unwrap_err(),
            "keyring; file"
        );
    }

    /// The stored form of a session must come back as it went in: the
    /// keyring and the file both hold exactly this JSON.
    #[test]
    fn session_json_round_trips() {
        let creds = Credentials::new(zca_rust::CookieJar::new());
        let json = to_json(&creds).expect("serializes");
        let back = from_json(&json).expect("deserializes");
        assert_eq!(back.imei, creds.imei);
        assert_eq!(back.user_agent, creds.user_agent);
        let again = to_json(&back).expect("re-serializes");
        assert_eq!(json, again, "round trip is stable");
    }

    /// Garbage must not become credentials: a corrupted store entry falls
    /// back to the QR login instead of half-working.
    #[test]
    fn invalid_session_json_is_rejected() {
        assert!(from_json("not json").is_err());
        assert!(from_json("{}").is_err(), "cookies and imei are required");
    }
}
