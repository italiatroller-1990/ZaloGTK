use std::path::PathBuf;

/// Where the app stores its data (capabilities: XDG, fallback to ~/.local/share).
pub fn data_dir() -> PathBuf {
    let path = if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(dir).join("zalogtk")
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(home).join(".local/share/zalogtk")
    } else {
        PathBuf::from("zalogtk-data")
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::create_dir_all(&path).is_ok() {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        }
    }
    path
}

/// The saved Zalo web-session cookies. Live credentials: zca-rs writes them mode 0600.
pub fn credentials_path() -> PathBuf {
    data_dir().join("credentials.json")
}

/// Hash the account ID so it cannot become a path component supplied by a server.
pub fn account_dir(root: &std::path::Path, uid: &str) -> PathBuf {
    root.join("accounts").join(crate::avatars::cache_key(uid))
}

/// Where attachments are saved (XDG download dir, fallback ~/Downloads).
pub fn downloads_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("Downloads");
    }
    PathBuf::from("downloads")
}
