//! Private playback downloads use hashed names and publish only complete files.

use futures_util::StreamExt;
use std::path::{Path, PathBuf};

pub fn path_for(root: &Path, generation: u64, message_id: &str, url: &str) -> PathBuf {
    let extension = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| {
            Path::new(url.path())
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_string)
        })
        .filter(|ext| {
            ext.len() <= 10 && !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or_else(|| "bin".into());
    let key = crate::avatars::cache_key(&format!("{}:{message_id}{url}", message_id.len()));
    root.join(format!("session-{}-{generation}", std::process::id()))
        .join(format!("{key}.{extension}"))
}

pub(crate) struct Partial(PathBuf);

impl Partial {
    pub fn track(path: PathBuf) -> Self {
        Self(path)
    }
    pub fn keep(&mut self) {
        self.0.clear();
    }
    fn create(destination: &Path) -> Result<(Self, std::fs::File), String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = destination
            .parent()
            .ok_or("playback path has no directory")?;
        std::fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        let path = directory.join(format!(
            "partial-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|e| e.to_string())?;
        Ok((Self(path), file))
    }

    fn finish(mut self, destination: &Path) -> Result<(), String> {
        std::fs::rename(&self.0, destination).map_err(|e| e.to_string())?;
        self.0.clear();
        Ok(())
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() {
            return;
        }
        if let Err(error) = std::fs::remove_file(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Could not remove incomplete playback download: {error}");
            }
        }
    }
}

async fn copy_stream<S, B, E>(
    mut stream: S,
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    limit: u64,
) -> Result<(), String>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| e.to_string())?;
        total = total.saturating_add(bytes.as_ref().len() as u64);
        if total > limit {
            return Err(format!("attachment exceeds {limit} bytes"));
        }
        tokio::io::AsyncWriteExt::write_all(writer, bytes.as_ref())
            .await
            .map_err(|e| e.to_string())?;
    }
    tokio::io::AsyncWriteExt::flush(writer)
        .await
        .map_err(|e| e.to_string())
}

pub async fn download(
    url: &str,
    destination: PathBuf,
    tx: &crate::session_scope::Sender,
) -> Result<String, String> {
    let check = destination.clone();
    let exists = tx
        .blocking(move || match std::fs::symlink_metadata(check) {
            Ok(metadata)
                if metadata.file_type().is_file()
                    && metadata.len() <= crate::tasks::MAX_ATTACHMENT_BYTES =>
            {
                Ok(true)
            }
            Ok(_) => Err("invalid cached playback file".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.to_string()),
        })
        .await??;
    if !exists {
        let response = crate::media_http::get(url).await?;
        if response
            .content_length()
            .is_some_and(|size| size > crate::tasks::MAX_ATTACHMENT_BYTES)
        {
            return Err("attachment exceeds the playback size limit".into());
        }
        let target = destination.clone();
        let (partial, file) = tx.blocking(move || Partial::create(&target)).await??;
        let mut writer = tokio::io::BufWriter::new(tokio::fs::File::from_std(file));
        copy_stream(
            response.bytes_stream(),
            &mut writer,
            crate::tasks::MAX_ATTACHMENT_BYTES,
        )
        .await?;
        drop(writer);
        let target = destination.clone();
        tx.blocking(move || partial.finish(&target)).await??;
    }
    Ok(destination.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hostile_ids_cannot_escape_and_sessions_do_not_share_paths() {
        let root = Path::new("/tmp/zalogtk-playback-paths");
        for id in [
            "../credentials",
            "/tmp/overwrite",
            "../../etc/profile",
            "normal",
        ] {
            let path = path_for(root, 1, id, "https://example.test/file.mp4");
            assert_eq!(
                path.parent(),
                Some(
                    root.join(format!("session-{}-1", std::process::id()))
                        .as_path()
                )
            );
            assert_eq!(path.extension().unwrap(), "mp4");
            assert_ne!(path, path_for(root, 2, id, "https://example.test/file.mp4"));
        }
    }

    #[tokio::test]
    async fn failed_oversized_and_cancelled_downloads_never_publish_partial_files() {
        let root =
            std::env::temp_dir().join(format!("zalogtk-playback-test-{}", std::process::id()));
        let destination = root.join("complete.bin");
        for chunks in [
            vec![Ok(vec![1; 5])],
            vec![Ok(vec![1]), Err("stream failed")],
        ] {
            let (partial, file) = Partial::create(&destination).unwrap();
            let path = partial.0.clone();
            let mut writer = tokio::fs::File::from_std(file);
            assert!(
                copy_stream(futures_util::stream::iter(chunks), &mut writer, 4)
                    .await
                    .is_err()
            );
            drop(writer);
            drop(partial);
            assert!(!path.exists());
            assert!(!destination.exists());
        }
        let (partial, file) = Partial::create(&destination).unwrap();
        drop(file);
        let path = partial.0.clone();
        let scope = crate::session_scope::Scope::new();
        let rt =
            crate::session_scope::Runtime::new(tokio::runtime::Handle::current(), scope.clone());
        let (started, wait) = tokio::sync::oneshot::channel();
        let job = rt.spawn(async move {
            let _partial = partial;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        wait.await.unwrap();
        scope.cancel();
        job.await.unwrap();
        assert!(!path.exists());
        assert!(!destination.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
