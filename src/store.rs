use std::path::PathBuf;

/// Where the app stores its data (capabilities: XDG, fallback to ~/.local/share).
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("zalogtk");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local/share/zalogtk");
    }
    PathBuf::from("zalogtk-data")
}

/// The saved Zalo web-session cookies. Live credentials: zca-rs writes them mode 0600.
pub fn credentials_path() -> PathBuf {
    data_dir().join("credentials.json")
}

/// The local SQLite message cache. A cache, never the source of truth.
pub fn db_path() -> PathBuf {
    data_dir().join("messages.db")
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
