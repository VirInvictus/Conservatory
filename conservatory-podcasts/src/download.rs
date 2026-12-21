//! Episode download into the managed tree (Phase 6a-iii-b).
//!
//! Streams an episode's audio to `<root>/<episode.folder_path>/<filename>`
//! (the managed download layout, spec §5.3) and records the relative
//! `audio_path` on success. The write is crash-safe in the shape of
//! `core::mover::fsops`: stream to a sibling `.part` file, fsync, then rename
//! into place. `audio_path` stays `None` if anything fails, so a partial
//! download is never mistaken for a complete one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use conservatory_core::db::{Episode, Show, WorkerHandle};
use conservatory_core::mover::managed_path;
use reqwest::Client;
use tokio::io::AsyncWriteExt;

use crate::error::{FetchError, Result};
use conservatory_core::secret::{BasicAuth, CredentialStore};

/// A progress observer for a running download (16.5e): called per chunk with
/// `(bytes written so far, expected total)`. The total comes from the response
/// `Content-Length` when the server sends one, else the feed's enclosure size,
/// else `None`. Crosses into the tokio task, hence `Send + Sync`.
pub type ProgressFn = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// Download an episode's audio, recording its `audio_path`. Reuses the caller's
/// `reqwest::Client` (so it shares the [`Fetcher`](crate::Fetcher) pool).
/// `auth` carries HTTP Basic credentials for a private feed; a 401/404 surfaces
/// as a transport error (the file is not created).
pub async fn download_episode(
    client: &Client,
    worker: &WorkerHandle,
    root: &Path,
    episode: &Episode,
    auth: Option<&BasicAuth>,
) -> Result<PathBuf> {
    download_episode_with_progress(client, worker, root, episode, auth, None).await
}

/// Resolve stored credentials for a subscribed episode before downloading it.
pub async fn download_subscribed_episode(
    client: &Client,
    worker: &WorkerHandle,
    root: &Path,
    episode: &Episode,
    show: Option<&Show>,
    credentials: Option<&CredentialStore>,
    progress: Option<ProgressFn>,
) -> Result<PathBuf> {
    let auth = match (show, credentials) {
        (Some(show), Some(store)) if show.id == episode.show_id => store
            .resolve(show.auth_user.as_deref(), show.auth_pass_ref.as_deref())
            .await
            .ok()
            .flatten(),
        _ => None,
    };
    download_episode_with_progress(client, worker, root, episode, auth.as_ref(), progress).await
}

/// [`download_episode`] with an optional per-chunk progress callback (16.5e:
/// the GUI's download indicator; the CLI passes `None` through the plain fn).
pub async fn download_episode_with_progress(
    client: &Client,
    worker: &WorkerHandle,
    root: &Path,
    episode: &Episode,
    auth: Option<&BasicAuth>,
    progress: Option<ProgressFn>,
) -> Result<PathBuf> {
    let url = episode
        .audio_url
        .as_deref()
        .ok_or_else(|| FetchError::Download("episode has no audio URL".into()))?;

    let filename = filename_for(url, episode.mime_type.as_deref(), episode.id);
    let rel = format!("{}/{}", episode.folder_path, filename);
    let dst = managed_path::resolve(root, Path::new(&rel))
        .map_err(|e| FetchError::Download(e.to_string()))?;
    let dir = dst
        .parent()
        .ok_or_else(|| FetchError::Download("episode path has no parent".into()))?;
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| FetchError::Download(format!("creating {}: {e}", dir.display())))?;

    let mut req = client.get(url);
    if let Some(a) = auth {
        req = req.basic_auth(&a.user, Some(&a.password));
    }
    // A 401 or 404 fails before we create the partial download.
    tracing::debug!(target: "conservatory::net", url, episode = episode.id, "download: GET");
    let mut response = req.send().await?.error_for_status()?;
    // Content-Length is authoritative when present; feeds routinely carry a
    // stale enclosure length, so it is only the fallback for progress.
    let expected = response.content_length().or(episode.file_size);

    // Stream to a sibling temp file, fsync, then rename atomically (same dir).
    let tmp = part_path(&dst);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await
        .map_err(|e| FetchError::Download(format!("creating {}: {e}", tmp.display())))?;
    let tmp = PartialDownload(tmp);
    let mut written: u64 = 0;
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk)
            .await
            .map_err(|e| FetchError::Download(format!("writing {}: {e}", tmp.0.display())))?;
        written += chunk.len() as u64;
        if let Some(p) = &progress {
            p(written, expected);
        }
    }
    file.sync_all()
        .await
        .map_err(|e| FetchError::Download(format!("fsync {}: {e}", tmp.0.display())))?;
    drop(file);
    tokio::fs::rename(&tmp.0, &dst)
        .await
        .map_err(|e| FetchError::Download(format!("renaming into {}: {e}", dst.display())))?;
    tracing::debug!(target: "conservatory::io", dst = %dst.display(), bytes = written, "download: wrote episode");

    if let Some(expected) = episode.file_size
        && expected != written
    {
        // Feeds routinely carry a stale enclosure length; warn but keep the file.
        tracing::warn!(
            expected,
            written,
            episode = episode.id,
            "download: enclosure size mismatch"
        );
    }

    worker.set_episode_audio_path(episode.id, rel).await?;
    Ok(dst)
}

// Cleaning up on drop covers errors in the stream and cancellation while
// awaiting a chunk. The file is no longer at this path after a successful rename.
struct PartialDownload(PathBuf);

impl Drop for PartialDownload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A running download's completed fraction (16.5e): `None` when the total is
/// unknown (or zero), else `written / expected` clamped to `0.0..=1.0` (a
/// stale enclosure size must never push the bar past full). Pure.
pub fn download_fraction(written: u64, expected: Option<u64>) -> Option<f64> {
    match expected {
        Some(total) if total > 0 => Some((written as f64 / total as f64).clamp(0.0, 1.0)),
        _ => None,
    }
}

/// The URL's last path segment when it looks like a filename, else a name
/// synthesized from the MIME type.
///
/// The synthesized fallback carries the episode id: shows whose enclosure URLs
/// have no filename (`.../play`, tokenized CDN paths) would otherwise give
/// every episode the identical name, and two episodes that also share a
/// `(pub_date, title)`-derived folder would silently overwrite each other.
fn filename_for(url: &str, mime: Option<&str>, episode_id: i64) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.next_back().map(str::to_string))
        })
        .filter(|s| !s.is_empty() && s.contains('.'))
        .unwrap_or_else(|| format!("episode-{episode_id}.{}", ext_for_mime(mime)))
}

fn ext_for_mime(mime: Option<&str>) -> &'static str {
    match mime.map(|m| m.split(';').next().unwrap_or(m).trim()) {
        Some("audio/mpeg") => "mp3",
        Some("audio/mp4" | "audio/x-m4a" | "audio/aac") => "m4a",
        Some("audio/ogg" | "audio/opus") => "ogg",
        Some("audio/flac" | "audio/x-flac") => "flac",
        Some("audio/wav" | "audio/x-wav") => "wav",
        _ => "bin",
    }
}

/// `foo.mp3` -> `foo.mp3.part-<pid>-<nanos>` (a sibling, so the rename is a
/// same-dir move). Unique per attempt: two concurrent downloads of the same
/// episode must never interleave writes into one shared temp file — each gets
/// its own, and the atomic rename means the last finisher wins whole.
fn part_path(dst: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut s = dst.as_os_str().to_owned();
    s.push(format!(".part-{}-{nanos}", std::process::id()));
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_from_url_basename() {
        assert_eq!(
            filename_for("https://cdn.example/ep-12.mp3", None, 7),
            "ep-12.mp3"
        );
        // Query strings are ignored (path only).
        assert_eq!(
            filename_for("https://cdn.example/audio/ep-12.m4a?token=abc", None, 7),
            "ep-12.m4a"
        );
    }

    #[test]
    fn filename_falls_back_to_mime_with_episode_id() {
        // The id keeps extension-less enclosure URLs from colliding across
        // episodes that share a folder.
        assert_eq!(
            filename_for("https://cdn.example/stream", Some("audio/mpeg"), 12),
            "episode-12.mp3"
        );
        assert_eq!(
            filename_for("https://cdn.example/", Some("audio/mp4"), 3),
            "episode-3.m4a"
        );
        assert_eq!(
            filename_for("https://cdn.example/x", None, 9),
            "episode-9.bin"
        );
    }

    #[test]
    fn download_fraction_clamps_and_handles_unknown_totals() {
        assert_eq!(download_fraction(50, Some(200)), Some(0.25));
        // A stale enclosure size smaller than reality never reads past full.
        assert_eq!(download_fraction(300, Some(200)), Some(1.0));
        assert_eq!(download_fraction(50, None), None);
        assert_eq!(download_fraction(50, Some(0)), None);
    }

    #[test]
    fn part_path_is_a_unique_sibling() {
        let a = part_path(Path::new("/lib/Podcasts/s/e/a.mp3"));
        assert!(
            a.to_string_lossy()
                .starts_with("/lib/Podcasts/s/e/a.mp3.part-"),
            "got {a:?}"
        );
        // Same dir (sibling), so the rename stays a same-filesystem move.
        assert_eq!(a.parent(), Some(Path::new("/lib/Podcasts/s/e")));
    }
}
