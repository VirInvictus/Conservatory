//! The per-file move primitive: idempotent, crash-safe, cross-filesystem aware.
//!
//! A move tries a same-filesystem `rename` (atomic) first, and on a
//! cross-device error falls back to **hash → copy → fsync → read back and
//! compare → delete source** through a same-dir temp file. Every operation is
//! **idempotent**: re-running a completed move is a no-op. That is what makes
//! roll-forward replay safe across a crash between the file move and the
//! journal-complete write (docs/mover.md).
//!
//! Nothing here overwrites a file, and nothing is deleted or treated as already
//! moved on the strength of its path and length (issue #64). The caller passes
//! the [`FileIdentity`] the journal recorded; when it does not vouch for what is
//! on disk, the operation is refused and every file stays where it is.
//!
//! The steps are synchronous but the journal write is not, so an operation that
//! needs a digest on record first returns [`Step::NeedsDigest`]. The caller
//! hashes, persists, and calls again.

use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use super::MoveMode;
use super::identity::{FileIdentity, hex, sha256_file};

/// Temp suffix for the cross-filesystem copy, so a crash mid-copy leaves a
/// recognisable partial file next to the destination rather than a half-written
/// destination.
const PART_SUFFIX: &str = ".conservatory-part";
static NEXT_PART: AtomicU64 = AtomicU64::new(0);

/// How far one call got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The file is in place. Carries its identity there, for the journal
    /// (`None` when the operation left no file, as when undoing a copy).
    Done(Option<FileIdentity>),
    /// Bytes have to be copied or compared, and no current digest is on
    /// record. Nothing was touched.
    NeedsDigest,
}

/// Why an operation was refused. It travels inside an [`io::Error`] so callers
/// can tell a file that was deliberately left alone from an I/O failure
/// ([`is_refusal`]).
#[derive(Debug)]
struct Refusal(String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

fn refuse(kind: io::ErrorKind, message: String) -> io::Error {
    io::Error::new(kind, Refusal(message))
}

fn occupied(dst: &Path) -> io::Error {
    refuse(
        io::ErrorKind::AlreadyExists,
        format!(
            "destination {} holds another file; refusing to overwrite",
            dst.display()
        ),
    )
}

fn unverified(path: &Path, why: &str) -> io::Error {
    refuse(
        io::ErrorKind::InvalidData,
        format!("{} {why}; leaving it in place", path.display()),
    )
}

/// Whether `e` means the files were left alone because they could not be
/// verified, or because something else holds the path.
pub fn is_refusal(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Refusal>())
}

/// [`relocate_step`] driven to completion for a caller with no journal.
pub fn relocate(src: &Path, dst: &Path, mode: MoveMode) -> io::Result<()> {
    let recorded = FileIdentity::stat(src).ok();
    drive(src, recorded, |id| relocate_step(src, dst, mode, id))
}

/// [`revert_step`] driven to completion for a caller with no journal.
pub fn revert(
    src: &Path,
    dst: &Path,
    mode: MoveMode,
    recorded: Option<&FileIdentity>,
) -> io::Result<()> {
    drive(dst, recorded.cloned(), |id| revert_step(src, dst, mode, id))
}

/// How often an operation is retried after hashing a file that keeps changing.
pub(crate) const DIGEST_ATTEMPTS: usize = 3;

pub(crate) fn unstable(path: &Path) -> io::Error {
    unverified(path, "keeps changing while it is being moved")
}

fn drive(
    path: &Path,
    mut recorded: Option<FileIdentity>,
    mut step: impl FnMut(Option<&FileIdentity>) -> io::Result<Step>,
) -> io::Result<()> {
    for _ in 0..=DIGEST_ATTEMPTS {
        match step(recorded.as_ref())? {
            Step::Done(_) => return Ok(()),
            Step::NeedsDigest => recorded = Some(FileIdentity::with_digest(path)?),
        }
    }
    Err(unstable(path))
}

/// Move or copy `src` to `dst` per `mode`, never replacing an existing file.
/// `recorded` is the journal's identity for the source, `None` for an operation
/// journaled before identities were kept.
///
/// Idempotent: with `src` gone, a `dst` the record vouches for means the
/// operation already completed. With both present, a `dst` holding the same
/// bytes is the finished copy of an interrupted run.
pub fn relocate_step(
    src: &Path,
    dst: &Path,
    mode: MoveMode,
    recorded: Option<&FileIdentity>,
) -> io::Result<Step> {
    if src == dst {
        return Ok(Step::Done(Some(FileIdentity::stat(src)?)));
    }

    let Some(src_meta) = lstat(src)? else {
        // Source gone: a success only if the destination is provably the file
        // this operation carried; otherwise the source is genuinely missing
        // and the caller must surface a conflict.
        if lstat(dst)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("source {} is missing", src.display()),
            ));
        }
        return match recorded {
            Some(id) if is_recorded_file(id, dst)? => done(dst, id),
            Some(_) => Err(unverified(
                dst,
                "is not the file this move was carrying, and the source is gone",
            )),
            None => Err(unverified(
                dst,
                "cannot be verified (the job predates file identities), and the source is gone",
            )),
        };
    };

    let src_now = FileIdentity::stat(src)?;
    if let Some(id) = recorded
        && !is_recorded_file(id, src)?
    {
        return Err(unverified(src, "was replaced after the move was planned"));
    }
    ensure_parent(dst)?;

    match lstat(dst)? {
        Some(dst_meta) => {
            if mode == MoveMode::Move && linked_twice(&src_meta, &dst_meta) {
                // The hard-link fallback crashed before dropping the source.
                fs::remove_file(src)?;
                return Ok(Step::Done(Some(FileIdentity::stat(dst)?)));
            }
            let digest = recorded.and_then(|id| id.fresh_digest(&src_now));
            // A same-filesystem move is atomic, so it never leaves both paths
            // behind. A digest on record means this one had to copy (a bind
            // mount reports the same device but refuses the rename).
            if mode == MoveMode::Move && src_meta.dev() == dst_meta.dev() && digest.is_none() {
                return Err(occupied(dst));
            }
            let Some(digest) = digest else {
                return Ok(Step::NeedsDigest);
            };
            if !dst_meta.is_file() || sha256_file(dst)? != digest {
                return Err(occupied(dst));
            }
            if mode == MoveMode::Move {
                sync_parent(dst)?;
                remove_verified(src, digest)?;
                tracing::debug!(target: "conservatory::io", src = %src.display(), dst = %dst.display(), "mover: cross-device copy already complete (replay); removed source");
            }
            done_with(dst, digest)
        }
        None => {
            if mode == MoveMode::Move {
                match rename_no_replace(src, dst) {
                    Ok(()) => {
                        tracing::debug!(target: "conservatory::io", src = %src.display(), dst = %dst.display(), bytes = src_meta.len(), "mover: rename");
                        let mut id = FileIdentity::stat(dst)?;
                        id.sha256 = recorded
                            .and_then(|r| r.fresh_digest(&src_now))
                            .map(str::to_string);
                        return Ok(Step::Done(Some(id)));
                    }
                    Err(e) if is_cross_device(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            let Some(digest) = recorded.and_then(|id| id.fresh_digest(&src_now)) else {
                return Ok(Step::NeedsDigest);
            };
            if !copy_across(src, dst, digest)? {
                return Ok(Step::NeedsDigest);
            }
            if mode == MoveMode::Move {
                if FileIdentity::stat(src)? != src_now {
                    return Err(unverified(src, "changed while it was being copied"));
                }
                fs::remove_file(src)?;
                tracing::debug!(target: "conservatory::io", src = %src.display(), "mover: removed source after cross-device copy");
            }
            done_with(dst, digest)
        }
    }
}

/// Undo a previously-applied operation. For `Move`, move the file back to its
/// source; for `Copy`, delete the copied destination and leave the source.
/// `recorded` is the journal's identity for the file at `dst`.
///
/// Never replaces a file at `src`, and never deletes a `dst` whose bytes are
/// not either on record or still present at `src`.
///
/// Idempotent across the undo crash window (a crash between the move-back and
/// the journal's `revert_operation` write leaves the op `done` while its file
/// is already home), so a retry of `mover::undo` finishes the job.
pub fn revert_step(
    src: &Path,
    dst: &Path,
    mode: MoveMode,
    recorded: Option<&FileIdentity>,
) -> io::Result<Step> {
    let dst_meta = lstat(dst)?;
    if mode == MoveMode::Copy {
        if dst_meta.is_none() {
            return Ok(Step::Done(None));
        }
        let expected = match recorded.and_then(|id| id.sha256.clone()) {
            Some(digest) => digest,
            // Journaled before digests were kept: only an intact source
            // proves that deleting the copy loses nothing.
            None if fs::metadata(src).is_ok_and(|m| m.is_file()) => sha256_file(src)?,
            None => {
                return Err(unverified(
                    dst,
                    "cannot be verified as this job's copy, and the source is gone",
                ));
            }
        };
        remove_verified(dst, &expected)?;
        tracing::debug!(target: "conservatory::io", dst = %dst.display(), "mover: revert (delete copy)");
        return Ok(Step::Done(None));
    }

    match (dst_meta, lstat(src)?) {
        (None, None) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is missing", dst.display()),
        )),
        (None, Some(_)) => match recorded {
            Some(id) if is_recorded_file(id, src)? => done(src, id),
            _ => Err(unverified(
                src,
                "is not verifiably the file this job moved, and the moved file is gone",
            )),
        },
        (Some(dst_meta), src_meta) => {
            if let Some(id) = recorded
                && !is_recorded_file(id, dst)?
            {
                return Err(unverified(dst, "was replaced after this job moved it"));
            }
            if let Some(src_meta) = src_meta {
                if !linked_twice(&dst_meta, &src_meta) {
                    // A cross-filesystem move-back that crashed before dropping
                    // the managed copy leaves the same bytes at both paths.
                    // Anything else at the source belongs to someone else.
                    if !(src_meta.is_file() && dst_meta.is_file())
                        || src_meta.len() != dst_meta.len()
                    {
                        return Err(occupied(src));
                    }
                    let digest = sha256_file(src)?;
                    if sha256_file(dst)? != digest {
                        return Err(occupied(src));
                    }
                    sync_parent(src)?;
                    remove_verified(dst, &digest)?;
                    return done_with(src, &digest);
                }
                fs::remove_file(dst)?;
                return Ok(Step::Done(Some(FileIdentity::stat(src)?)));
            }
            // The plain case is the forward move with the paths swapped.
            relocate_step(dst, src, MoveMode::Move, recorded)
        }
    }
}

fn lstat(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether the file at `path` is the recorded one: the same file on disk, or a
/// copy with the recorded bytes.
fn is_recorded_file(id: &FileIdentity, path: &Path) -> io::Result<bool> {
    Ok(id.same_file(&FileIdentity::stat(path)?) || id.digest_matches(path)?)
}

/// Two directory entries for one inode. The link count rules out one entry seen
/// under two spellings on a case-insensitive filesystem, where dropping either
/// would lose the file.
fn linked_twice(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino() && a.nlink() > 1
}

fn done(path: &Path, recorded: &FileIdentity) -> io::Result<Step> {
    let mut id = FileIdentity::stat(path)?;
    // A digest that vouched for a copy still describes it; one left stale by an
    // in-place edit is dropped rather than carried forward.
    if recorded.unchanged(&id) || recorded.digest_matches(path)? {
        id.sha256 = recorded.sha256.clone();
    }
    Ok(Step::Done(Some(id)))
}

fn done_with(path: &Path, digest: &str) -> io::Result<Step> {
    let mut id = FileIdentity::stat(path)?;
    id.sha256 = Some(digest.to_string());
    Ok(Step::Done(Some(id)))
}

/// Delete `path` only if it holds exactly the bytes `digest` describes.
fn remove_verified(path: &Path, digest: &str) -> io::Result<()> {
    let id = FileIdentity::with_digest(path)?;
    if id.sha256.as_deref() != Some(digest) {
        return Err(unverified(path, "changed since this job recorded it"));
    }
    fs::remove_file(path)
}

/// Move `src` to `dst` atomically, failing with a refusal if `dst` exists.
///
/// `RENAME_NOREPLACE` where the kernel and filesystem support it. Elsewhere
/// (`ENOSYS`, `EINVAL`) a hard link gives the same guarantee: `link(2)` fails if
/// the destination exists. A filesystem with neither gets a refusal, because
/// checking first and renaming second can still replace a file that arrives in
/// between.
fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let c_path = |p: &Path| {
            std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains an interior NUL byte",
                )
            })
        };
        let (src_c, dst_c) = (c_path(src)?, c_path(dst)?);
        // SAFETY: both pointers are valid NUL-terminated paths for the
        // duration of the call; renameat2 does not retain them.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                src_c.as_ptr(),
                libc::AT_FDCWD,
                dst_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOSYS) | Some(libc::EINVAL) => link_no_replace(src, dst),
            Some(libc::EEXIST) => Err(occupied(dst)),
            _ => Err(err),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        link_no_replace(src, dst)
    }
}

fn link_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => fs::remove_file(src),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(occupied(dst)),
        Err(e) if is_cross_device(&e) => Err(e),
        Err(e) => Err(refuse(
            io::ErrorKind::Unsupported,
            format!(
                "the filesystem at {} cannot place a file without risking an overwrite ({e})",
                dst.display()
            ),
        )),
    }
}

/// Copy `src` to `dst` through a same-dir temp file: hash while copying, fsync,
/// read the temp back, publish without replacing, then fsync the directory so
/// the new name survives a crash before the caller deletes the source. Returns
/// `false`, with nothing published, if the source no longer has the bytes
/// `digest` describes. Leaves the source untouched.
fn copy_across(src: &Path, dst: &Path, digest: &str) -> io::Result<bool> {
    ensure_parent(dst)?;
    let (temp, mut output) = create_temp(dst)?;

    let result = (|| -> io::Result<bool> {
        let mut input = File::open(src)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut bytes = 0u64;
        loop {
            let n = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            hasher.update(&buf[..n]);
            output.write_all(&buf[..n])?;
            bytes += n as u64;
        }
        if hex(&hasher.finalize()) != digest {
            return Ok(false);
        }
        output.set_permissions(input.metadata()?.permissions())?;
        output.sync_all()?;
        drop(output);
        if sha256_file(&temp)? != digest {
            return Err(io::Error::other(format!(
                "copy verification failed: {} does not match {}",
                temp.display(),
                src.display()
            )));
        }
        rename_no_replace(&temp, dst)?;
        sync_parent(dst)?;
        tracing::debug!(target: "conservatory::io", src = %src.display(), dst = %dst.display(), bytes, "mover: copy + verify + rename");
        Ok(true)
    })();

    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Make a file's directory entry durable. Some filesystems refuse to fsync a
/// directory; the file's own bytes are already synced by then.
fn sync_parent(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    match File::open(parent)?.sync_all() {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

fn create_temp(dst: &Path) -> io::Result<(PathBuf, File)> {
    let name = dst.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "relocate: destination has no file name",
        )
    })?;
    loop {
        let id = NEXT_PART.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = name.to_os_string();
        temp_name.push(format!(".{}.{id}{PART_SUFFIX}", std::process::id()));
        let path = dst.with_file_name(temp_name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// EXDEV (cross-device link) is how `rename` reports a cross-filesystem move.
/// `io::ErrorKind::CrossesDevices` is still unstable, so match the raw code.
fn is_cross_device(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EXDEV)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    /// Put a different file at `path`: a new inode, as an outside tool that
    /// saves through a temp file would leave.
    fn replace(path: &Path, bytes: &[u8]) {
        let temp = path.with_extension("replacement");
        write(&temp, bytes);
        fs::rename(&temp, path).unwrap();
    }

    fn src_dst() -> (TempDir, PathBuf, PathBuf) {
        let dir = tempdir().unwrap();
        let (src, dst) = (dir.path().join("src.flac"), dir.path().join("out/dst.flac"));
        (dir, src, dst)
    }

    /// `src` and `dst` on two filesystems, so a move really gets EXDEV. `None`
    /// where the machine has no second filesystem to use.
    fn cross_device() -> Option<(TempDir, TempDir, PathBuf, PathBuf)> {
        let shm = Path::new("/dev/shm");
        let near = tempfile::tempdir_in(std::env::current_exe().ok()?.parent()?).ok()?;
        let far = tempfile::tempdir_in(shm).ok()?;
        let dev = |p: &Path| fs::metadata(p).unwrap().dev();
        if dev(near.path()) == dev(far.path()) {
            eprintln!("skipping: no second filesystem at /dev/shm");
            return None;
        }
        let (src, dst) = (
            near.path().join("src.flac"),
            far.path().join("out/dst.flac"),
        );
        Some((near, far, src, dst))
    }

    #[track_caller]
    fn assert_refused(r: io::Result<impl fmt::Debug>) {
        let e = r.unwrap_err();
        assert!(is_refusal(&e), "expected a refusal, got {e:?}");
    }

    #[track_caller]
    fn assert_bytes(path: &Path, bytes: &[u8]) {
        assert_eq!(fs::read(path).unwrap(), bytes, "{}", path.display());
    }

    fn identity_after(step: Step) -> FileIdentity {
        match step {
            Step::Done(Some(id)) => id,
            other => panic!("expected a finished step, got {other:?}"),
        }
    }

    #[test]
    fn rename_moves_creates_parents_and_replays() {
        let (_d, src, dst) = src_dst();
        write(&src, b"audio");
        let id = FileIdentity::stat(&src).unwrap();

        let step = relocate_step(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert!(!src.exists());
        assert_bytes(&dst, b"audio");
        assert!(id.same_file(&identity_after(step)), "a rename is one file");

        // Source gone, destination verifiably ours: a clean no-op.
        relocate_step(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert_bytes(&dst, b"audio");
    }

    #[test]
    fn missing_source_with_no_destination_errors() {
        let (_d, src, dst) = src_dst();
        let err = relocate(&src, &dst, MoveMode::Move).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!is_refusal(&err));
    }

    #[test]
    fn missing_source_does_not_accept_a_foreign_destination() {
        let (_d, src, dst) = src_dst();
        write(&src, b"mine!");
        let id = FileIdentity::stat(&src).unwrap();
        fs::remove_file(&src).unwrap();
        write(&dst, b"other");

        assert_refused(relocate_step(&src, &dst, MoveMode::Move, Some(&id)));
        // An operation journaled before identities were kept proves nothing.
        assert_refused(relocate_step(&src, &dst, MoveMode::Move, None));
        assert_bytes(&dst, b"other");
    }

    #[test]
    fn source_replaced_after_planning_is_refused() {
        let (_d, src, dst) = src_dst();
        write(&src, b"planned");
        let id = FileIdentity::stat(&src).unwrap();
        replace(&src, b"another");

        for mode in [MoveMode::Move, MoveMode::Copy] {
            assert_refused(relocate_step(&src, &dst, mode, Some(&id)));
        }
        assert_bytes(&src, b"another");
        assert!(!dst.exists());
    }

    #[test]
    fn copy_keeps_the_source_and_replays() {
        let (_d, src, dst) = src_dst();
        write(&src, b"hello");
        relocate(&src, &dst, MoveMode::Copy).unwrap();
        relocate(&src, &dst, MoveMode::Copy).unwrap();
        assert_bytes(&src, b"hello");
        assert_bytes(&dst, b"hello");
    }

    #[test]
    fn copy_asks_for_a_digest_before_touching_anything() {
        let (_d, src, dst) = src_dst();
        write(&src, b"hello");
        let id = FileIdentity::stat(&src).unwrap();
        let step = relocate_step(&src, &dst, MoveMode::Copy, Some(&id)).unwrap();
        assert_eq!(step, Step::NeedsDigest);
        assert!(!dst.exists());
    }

    #[test]
    fn same_length_foreign_destination_is_never_a_finished_copy() {
        let (_d, src, dst) = src_dst();
        write(&src, b"source");
        write(&dst, b"foreig");
        assert_refused(relocate(&src, &dst, MoveMode::Copy));
        assert_refused(relocate(&src, &dst, MoveMode::Move));
        assert_bytes(&src, b"source");
        assert_bytes(&dst, b"foreig");
    }

    #[test]
    fn publishing_a_copy_never_replaces_a_late_arrival() {
        let (d, src, _) = src_dst();
        let dst = d.path().join("dst.flac");
        write(&src, b"source");
        write(&dst, b"existing");
        let digest = sha256_file(&src).unwrap();
        assert_refused(copy_across(&src, &dst, &digest));
        assert_bytes(&dst, b"existing");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2, "no stray temp");
    }

    #[test]
    fn source_that_changes_under_the_copy_publishes_nothing() {
        let (d, src, _) = src_dst();
        let dst = d.path().join("dst.flac");
        write(&src, b"before");
        let digest = sha256_file(&src).unwrap();
        write(&src, b"after!");
        assert!(!copy_across(&src, &dst, &digest).unwrap());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "no stray temp");
        assert_bytes(&src, b"after!");
    }

    #[test]
    fn copies_the_bytes_of_a_symlink_target() {
        let (d, src, dst) = src_dst();
        let target = d.path().join("target.flac");
        write(&target, b"target audio bytes");
        std::os::unix::fs::symlink(&target, &src).unwrap();
        relocate(&src, &dst, MoveMode::Copy).unwrap();
        assert_bytes(&dst, b"target audio bytes");
        assert!(fs::symlink_metadata(&src).unwrap().is_symlink());
        assert!(!fs::symlink_metadata(&dst).unwrap().is_symlink());
    }

    #[test]
    fn hard_link_fallback_is_exclusive_and_replays() {
        let (d, src, _) = src_dst();
        let dst = d.path().join("dst.flac");
        write(&src, b"mine");
        write(&dst, b"foreign");
        assert_refused(link_no_replace(&src, &dst));
        assert_bytes(&src, b"mine");
        assert_bytes(&dst, b"foreign");

        fs::remove_file(&dst).unwrap();
        let id = FileIdentity::stat(&src).unwrap();
        // Crash between the link and dropping the source.
        fs::hard_link(&src, &dst).unwrap();
        relocate_step(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert!(!src.exists());
        assert_bytes(&dst, b"mine");
    }

    #[test]
    fn cross_device_move_replays_and_refuses_foreign_files() {
        let Some((_a, _b, src, dst)) = cross_device() else {
            return;
        };
        write(&src, b"source");
        let bare = FileIdentity::stat(&src).unwrap();
        assert_eq!(
            relocate_step(&src, &dst, MoveMode::Move, Some(&bare)).unwrap(),
            Step::NeedsDigest
        );
        let id = FileIdentity::with_digest(&src).unwrap();

        // The original bug: an equal-length stranger at the destination.
        write(&dst, b"foreig");
        assert_refused(relocate_step(&src, &dst, MoveMode::Move, Some(&id)));
        assert_bytes(&src, b"source");
        assert_bytes(&dst, b"foreig");

        // An exact copy left by a crash before the source was dropped.
        write(&dst, b"source");
        relocate_step(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert!(!src.exists());

        // And the crash after it: only the digest can vouch for the copy.
        let step = relocate_step(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert_eq!(identity_after(step).sha256, id.sha256);
        assert_refused(relocate_step(&src, &dst, MoveMode::Move, Some(&bare)));
        assert_bytes(&dst, b"source");
    }

    #[test]
    fn cross_device_move_and_undo_round_trip() {
        let Some((_a, _b, src, dst)) = cross_device() else {
            return;
        };
        write(&src, b"source");
        let id = FileIdentity::with_digest(&src).unwrap();
        let moved = identity_after(relocate_step(&src, &dst, MoveMode::Move, Some(&id)).unwrap());
        assert!(!src.exists());

        // A stranger at the original path blocks the undo and survives it.
        write(&src, b"foreig");
        assert_refused(revert_step(&src, &dst, MoveMode::Move, Some(&moved)));
        assert_bytes(&src, b"foreig");
        assert_bytes(&dst, b"source");

        fs::remove_file(&src).unwrap();
        revert_step(&src, &dst, MoveMode::Move, Some(&moved)).unwrap();
        assert_bytes(&src, b"source");
        assert!(!dst.exists());
        // Crash after the move-back: the retry recognises it by digest.
        revert_step(&src, &dst, MoveMode::Move, Some(&moved)).unwrap();
        assert_bytes(&src, b"source");
    }

    #[test]
    fn revert_move_returns_the_file_and_replays() {
        let (_d, src, dst) = src_dst();
        write(&src, b"v");
        let id = FileIdentity::stat(&src).unwrap();
        relocate(&src, &dst, MoveMode::Move).unwrap();
        // An in-place tag edit is still the same file.
        fs::write(&dst, b"v, retagged").unwrap();
        revert(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        revert(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert_bytes(&src, b"v, retagged");
        assert!(!dst.exists());
    }

    #[test]
    fn revert_move_with_both_copies_present_finishes_the_move_back() {
        let (_d, src, dst) = src_dst();
        write(&src, b"v");
        write(&dst, b"v");
        let id = FileIdentity::stat(&dst).unwrap();
        revert(&src, &dst, MoveMode::Move, Some(&id)).unwrap();
        assert_bytes(&src, b"v");
        assert!(!dst.exists());
    }

    #[test]
    fn revert_move_refuses_a_replaced_file() {
        let (_d, src, dst) = src_dst();
        write(&src, b"mine");
        let id = FileIdentity::stat(&src).unwrap();
        relocate(&src, &dst, MoveMode::Move).unwrap();
        replace(&dst, b"else");
        assert_refused(revert(&src, &dst, MoveMode::Move, Some(&id)));
        assert_bytes(&dst, b"else");
        assert!(!src.exists());
    }

    #[test]
    fn revert_move_without_a_record_still_never_overwrites() {
        let (_d, src, dst) = src_dst();
        write(&dst, b"mine");
        write(&src, b"else");
        assert_refused(revert(&src, &dst, MoveMode::Move, None));
        assert_bytes(&src, b"else");
        fs::remove_file(&src).unwrap();
        revert(&src, &dst, MoveMode::Move, None).unwrap();
        assert_bytes(&src, b"mine");
    }

    #[test]
    fn revert_copy_deletes_only_the_recorded_bytes() {
        let (_d, src, dst) = src_dst();
        write(&src, b"mine");
        relocate(&src, &dst, MoveMode::Copy).unwrap();
        let id = FileIdentity::with_digest(&dst).unwrap();

        // Overwritten in place: same inode, same length, different file.
        fs::write(&dst, b"else").unwrap();
        assert_refused(revert(&src, &dst, MoveMode::Copy, Some(&id)));
        assert_refused(revert(&src, &dst, MoveMode::Copy, None));
        assert_bytes(&dst, b"else");

        fs::write(&dst, b"mine").unwrap();
        revert(&src, &dst, MoveMode::Copy, Some(&id)).unwrap();
        assert!(!dst.exists());
        revert(&src, &dst, MoveMode::Copy, Some(&id)).unwrap();
        assert_bytes(&src, b"mine");
    }

    #[test]
    fn revert_copy_without_a_record_needs_the_source() {
        let (_d, src, dst) = src_dst();
        write(&src, b"mine");
        write(&dst, b"mine");
        fs::rename(&src, src.with_extension("away")).unwrap();
        assert_refused(revert(&src, &dst, MoveMode::Copy, None));
        assert_bytes(&dst, b"mine");
        fs::rename(src.with_extension("away"), &src).unwrap();
        revert(&src, &dst, MoveMode::Copy, None).unwrap();
        assert!(!dst.exists());
    }

    #[test]
    fn src_equals_dst_is_noop() {
        let (_d, src, _) = src_dst();
        write(&src, b"x");
        relocate(&src, &src, MoveMode::Move).unwrap();
        assert_bytes(&src, b"x");
    }
}
