//! Evidence that a file on disk is the one a move operation carries (issue #64).
//!
//! A path and a length do not identify a file. The journal records what the
//! file looked like when the job was planned, and SHA-256 once an operation has
//! to copy bytes. Replay and undo check that record before they treat a move as
//! finished, remove a file, or move one back.
//!
//! A rename keeps the inode and birth time, so a same-filesystem job never
//! reads file contents. Only copies and cross-filesystem moves are hashed.

use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

/// What the journal knows about the file an operation carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub size: i64,
    pub mtime_ns: i64,
    pub ino: i64,
    /// `None` where the filesystem does not report a birth time.
    pub btime_ns: Option<i64>,
    /// Lowercase hex SHA-256, present once the operation has needed it.
    pub sha256: Option<String>,
}

impl FileIdentity {
    /// The identity of `path` without reading its contents. Does not follow a
    /// symlink: a rename moves the link itself.
    pub fn stat(path: &Path) -> io::Result<Self> {
        Ok(Self::from_metadata(&fs::symlink_metadata(path)?))
    }

    /// The identity of `path` with its SHA-256. Fails if the file changes while
    /// it is being read, so a digest always describes the recorded metadata.
    pub fn with_digest(path: &Path) -> io::Result<Self> {
        let before = Self::stat(path)?;
        let digest = sha256_file(path)?;
        if Self::stat(path)? != before {
            return Err(io::Error::other(format!(
                "{} changed while it was being read",
                path.display()
            )));
        }
        Ok(Self {
            sha256: Some(digest),
            ..before
        })
    }

    fn from_metadata(meta: &Metadata) -> Self {
        Self {
            size: meta.len() as i64,
            mtime_ns: meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
            ino: meta.ino() as i64,
            btime_ns: meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64),
            sha256: None,
        }
    }

    /// Whether `now` is the same file on disk, possibly edited in place (a tag
    /// write keeps the inode). The birth time guards against a reused inode
    /// number; some filesystems invent inode numbers per mount, so matching
    /// size and mtime stand in for the inode there. Without a birth time the
    /// file must be entirely unchanged.
    pub fn same_file(&self, now: &Self) -> bool {
        let same_stat = self.size == now.size && self.mtime_ns == now.mtime_ns;
        match (self.btime_ns, now.btime_ns) {
            (Some(a), Some(b)) => a == b && (self.ino == now.ino || same_stat),
            _ => self.ino == now.ino && same_stat,
        }
    }

    /// Whether `now` is the same file with no edit since this was recorded.
    pub fn unchanged(&self, now: &Self) -> bool {
        self.same_file(now) && self.size == now.size && self.mtime_ns == now.mtime_ns
    }

    /// The recorded digest, if it still describes `now`.
    pub(crate) fn fresh_digest(&self, now: &Self) -> Option<&str> {
        self.sha256.as_deref().filter(|_| self.unchanged(now))
    }

    /// Whether the file at `path` holds the recorded bytes. `false` when no
    /// digest was recorded.
    pub(crate) fn digest_matches(&self, path: &Path) -> io::Result<bool> {
        match &self.sha256 {
            Some(want) if fs::metadata(path)?.is_file() => Ok(sha256_file(path)? == *want),
            _ => Ok(false),
        }
    }
}

/// Lowercase hex SHA-256 of a file's contents.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
