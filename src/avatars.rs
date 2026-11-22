//! Small, URL-keyed avatar cache, separate from SQLite messages. Network IO is
//! asynchronous; filesystem IO, image decoding and resizing run on workers.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_BYTES: usize = 512 * 1024;
pub use crate::image_decode::Pixels as AvatarPixels;

#[derive(Serialize, Deserialize)]
struct Metadata {
    url: String,
    image_file: String,
}

#[derive(Clone)]
pub struct AvatarCache {
    root: PathBuf,
    permits: Arc<tokio::sync::Semaphore>,
    scope: crate::session_scope::Scope,
}

pub fn cache_key(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl AvatarCache {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            permits: Arc::new(tokio::sync::Semaphore::new(4)),
            scope: crate::session_scope::Scope::new(),
        }
    }

    pub fn with_scope(mut self, scope: crate::session_scope::Scope) -> Self {
        self.scope = scope;
        self
    }

    pub async fn load(&self, url: &str) -> Result<AvatarPixels, String> {
        self.load_with(url, |url| async move {
            crate::media_http::get(url.as_str()).await
        })
        .await
    }

    async fn load_with<F, Fut>(&self, url: &str, fetch: F) -> Result<AvatarPixels, String>
    where
        F: FnOnce(reqwest::Url) -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::Response, String>>,
    {
        let parsed = reqwest::Url::parse(url).map_err(|_| "invalid avatar URL")?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return Err("unsupported avatar URL scheme".into());
        }
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| "avatar loader stopped")?;
        let directory = self.root.join(cache_key(url));
        let cached_directory = directory.clone();
        let cached_url = url.to_string();
        if let Some(pixels) =
            tokio::task::spawn_blocking(move || read_cached(&cached_directory, &cached_url))
                .await
                .map_err(|e| e.to_string())?
        {
            return Ok(pixels);
        }
        let _network_permit = crate::media_http::acquire().await?;
        let response = fetch(parsed).await?;
        if response
            .content_length()
            .is_some_and(|size| size > MAX_BYTES as u64)
        {
            return Err("avatar exceeds 512 KiB limit".into());
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.without_url().to_string())?;
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err("avatar exceeds 512 KiB limit".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let url = url.to_string();
        let scope = self.scope.clone();
        tokio::task::spawn_blocking(move || {
            scope.run_blocking(|| {
                let (pixels, png) = decode(&bytes)?;
                // Disk errors still allow this session to display the image.
                if let Err(error) = write_cached(&directory, &url, &png) {
                    eprintln!("Could not save profile picture cache: {error}");
                }
                Ok(pixels)
            })
        })
        .await
        .map_err(|e| e.to_string())??
    }

    pub async fn load_local(&self, url: &str) -> Result<AvatarPixels, String> {
        let directory = self.root.join(cache_key(url));
        let url = url.to_string();
        tokio::task::spawn_blocking(move || {
            read_cached(&directory, &url).ok_or_else(|| "no cached profile picture".to_string())
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

fn decode(bytes: &[u8]) -> Result<(AvatarPixels, Vec<u8>), String> {
    if bytes.len() > MAX_BYTES {
        return Err("avatar exceeds 512 KiB limit".into());
    }
    let pixels = crate::image_decode::decode(bytes, crate::image_decode::AVATAR)?;
    let decoded = image::RgbaImage::from_raw(pixels.width, pixels.height, pixels.rgba.clone())
        .ok_or_else(|| "invalid profile picture pixels".to_string())?;
    let mut png = Cursor::new(Vec::new());
    decoded
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok((pixels, png.into_inner()))
}

fn read_cached(directory: &Path, url: &str) -> Option<AvatarPixels> {
    let metadata_path = directory.join("metadata.json");
    if std::fs::metadata(&metadata_path).ok()?.len() > 16 * 1024 {
        return None;
    }
    let metadata: Metadata = serde_json::from_slice(&std::fs::read(metadata_path).ok()?).ok()?;
    // Only read our fixed filename; do not trust arbitrary paths in metadata.
    if metadata.url != url || metadata.image_file != "avatar.png" {
        return None;
    }
    let path = directory.join("avatar.png");
    if std::fs::metadata(&path).ok()?.len() > MAX_BYTES as u64 {
        return None;
    }
    decode(&std::fs::read(path).ok()?)
        .ok()
        .map(|(pixels, _)| pixels)
}

fn write_cached(directory: &Path, url: &str, png: &[u8]) -> Result<(), String> {
    std::fs::create_dir_all(directory).map_err(|e| e.to_string())?;
    let temp = directory.join(format!("avatar-{}.tmp", std::process::id()));
    std::fs::write(&temp, png).map_err(|e| e.to_string())?;
    std::fs::rename(temp, directory.join("avatar.png")).map_err(|e| e.to_string())?;
    let metadata = Metadata {
        url: url.to_string(),
        image_file: "avatar.png".into(),
    };
    let temp = directory.join(format!("metadata-{}.tmp", std::process::id()));
    std::fs::write(
        &temp,
        serde_json::to_vec(&metadata).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    std::fs::rename(temp, directory.join("metadata.json")).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Duration;

    // Exercise response/caching rules with a loopback fixture. Production loads
    // still use media_http's checked public-host downloader.
    async fn load_fixture(cache: &AvatarCache, url: &str) -> Result<AvatarPixels, String> {
        cache
            .load_with(url, |url| async move {
                reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .map_err(|e| e.to_string())?
                    .get(url)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| e.to_string())
            })
            .await
    }

    fn png() -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(120, 120)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn server(status: u16, bytes: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/avatar", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0u8; 4096];
            let mut received = 0;
            while !request[..received]
                .windows(4)
                .any(|bytes| bytes == b"\r\n\r\n")
            {
                let read = socket.read(&mut request[received..]).unwrap();
                assert!(read > 0, "incomplete HTTP request headers");
                received += read;
            }
            write!(
                socket,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            let _ = socket.write_all(&bytes);
        });
        url
    }

    fn root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("zalogtk-avatars-{}-{name}", std::process::id()))
    }

    #[tokio::test]
    async fn download_cache_hit_and_changed_url() {
        let directory = root("hit");
        let cache = AvatarCache::new(directory.clone());
        let first_url = server(200, png());
        let first = load_fixture(&cache, &first_url).await.unwrap();
        assert_eq!((first.width, first.height), (96, 96));
        // The one-shot HTTP server is gone: this succeeds only from disk.
        let reopened = AvatarCache::new(directory.clone());
        assert_eq!(reopened.load(&first_url).await.unwrap().rgba, first.rgba);
        let second_url = server(200, png());
        assert_ne!(cache_key(&first_url), cache_key(&second_url));
        assert!(load_fixture(&cache, &second_url).await.is_ok());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn corrupt_disk_entry_is_replaced_after_successful_download() {
        let directory = root("repair");
        let cache = AvatarCache::new(directory.clone());
        let url = server(200, png());
        let entry = directory.join(cache_key(&url));
        write_cached(&entry, &url, b"invalid cached image").unwrap();
        assert_eq!(load_fixture(&cache, &url).await.unwrap().width, 96);
        assert!(read_cached(&entry, &url).is_some());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn failed_invalid_and_oversized_downloads_do_not_create_cache_entries() {
        let directory = root("failure");
        let cache = AvatarCache::new(directory.clone());
        assert!(cache.load("").await.is_err());
        assert!(cache.load("file:///tmp/avatar.png").await.is_err());
        for (status, bytes) in [
            (404, png()),
            (200, b"invalid image".to_vec()),
            (200, vec![0; MAX_BYTES + 1]),
        ] {
            let url = server(status, bytes);
            assert!(load_fixture(&cache, &url).await.is_err());
            assert!(!directory.join(cache_key(&url)).exists());
        }
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn corrupt_or_mismatched_cache_is_ignored() {
        let directory = root("corrupt");
        write_cached(&directory, "https://example.test/a", &png()).unwrap();
        assert!(read_cached(&directory, "https://example.test/b").is_none());
        std::fs::write(directory.join("avatar.png"), b"broken").unwrap();
        assert!(read_cached(&directory, "https://example.test/a").is_none());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn production_loader_rejects_loopback_before_contacting_the_host() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let cache = AvatarCache::new(root("public-host-policy"));
        let url = format!("http://{}/avatar", listener.local_addr().unwrap());
        assert!(cache.load(&url).await.unwrap_err().contains("non-public"));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
