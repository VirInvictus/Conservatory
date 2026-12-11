//! The per-file move primitive: idempotent, crash-safe, cross-filesystem aware.
//!
//! `relocate` tries a same-filesystem `rename` (atomic) first, and on a
//! cross-device error falls back to **copy → fsync → verify → delete source**
//! (the copy step models Atrium's `write_atomic`: a same-dir temp file, fsynced,
//! then renamed into place). Every operation is **idempotent**: re-running a
//! completed move is a no-op. That is what makes roll-forward replay safe across
//! a crash between the file move and the journal-complete write (docs/mover.md).
//!
//! Forward moves never overwrite: the same-filesystem rename runs with
//! `RENAME_NOREPLACE`, so a destination that appeared after the plan's
//! existence check is a surfaced conflict, not a silently replaced file. Only
//! the undo retry (`revert`) may overwrite, because its crash window leaves
//! both copies of a cross-filesystem move-back in place and the retry must
//! complete over its own copy.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::MoveMode;

/// Temp suffix for the cross-filesystem copy, so a crash mid-copy leaves a
/// recognisable partial file next to the destination rather than a half-written
/// destination.
const PART_SUFFIX: &str = ".conservatory-part";
static NEXT_PART: AtomicU64 = AtomicU64::new(0);

/// Whether a move's rename may replace a destination that already exists.
/// Forward operations (`relocate`) refuse; the undo retry (`revert`) allows,
/// per the module doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overwrite {
    Refused,
    Allowed,
}

/// Move or copy `src` to `dst` per `mode`. Idempotent: if `src` is gone and a
/// valid `dst` already exists, the operation already completed and this is a
/// no-op success. A move never replaces an existing destination: a `dst` that
/// appeared after the plan is an [`io::ErrorKind::AlreadyExists`] conflict.
pub fn relocate(src: &Path, dst: &Path, mode: MoveMode) -> io::Result<()> {
    relocate_inner(src, dst, mode, Overwrite::Refused)
}

/// Undo a previously-applied operation. For `Move`, move the file back to its
/// source; for `Copy`, delete the copied destination and leave the source.
///
/// Idempotent across the undo crash window (a crash between the move-back and
/// the journal's `revert_operation` write leaves the op `done` while its file
/// is already home): for `Move`, a missing destination (the managed path) with
/// the source present is the already-reverted state and comes back as a no-op
/// success through [`relocate`]'s guard, and a crash mid-copy with *both*
/// copies present re-runs the move over the restored file. The retry of
/// `mover::undo` therefore finishes a job a crash interrupted (recovery only
/// drives in_progress jobs, and a job stays `completed` across an undo).
pub fn revert(src: &Path, dst: &Path, mode: MoveMode) -> io::Result<()> {
    match mode {
        MoveMode::Move => relocate_inner(dst, src, MoveMode::Move, Overwrite::Allowed),
        MoveMode::Copy => {
            if dst.try_exists()? {
                tracing::debug!(target: "conservatory::io", dst = %dst.display(), "mover: revert (delete copy)");
                fs::remove_file(dst)?;
            }
            Ok(())
        }
    }
}

/// The shared relocate body; `overwrite` distinguishes the forward apply
/// (never replaces) from the undo retry (completes over its own copy, the
/// cross-filesystem move-back crash window).
fn relocate_inner(src: &Path, dst: &Path, mode: MoveMode, overwrite: Overwrite) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }

    match fs::symlink_metadata(src) {
        Ok(meta) => {
            ensure_parent(dst)?;
            match mode {
                MoveMode::Move => move_one(src, dst, meta.len(), overwrite),
                MoveMode::Copy => copy_one(src, dst, fs::metadata(src)?.len()),
            }
        }
        // Source gone: only a success if the destination is already in place
        // (the op completed before a crash); otherwise the source is genuinely
        // missing and the caller must surface a conflict.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if dst.try_exists()? {
                Ok(())
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    }
}

fn move_one(src: &Path, dst: &Path, src_len: u64, overwrite: Overwrite) -> io::Result<()> {
    let renamed = match overwrite {
        Overwrite::Allowed => fs::rename(src, dst),
        Overwrite::Refused => rename_no_replace(src, dst),
    };
    match renamed {
        Ok(()) => {
            tracing::debug!(target: "conservatory::io", src = %src.display(), dst = %dst.display(), bytes = src_len, "mover: rename");
            Ok(())
        }
        Err(e) if is_cross_device(&e) => {
            let src_len = fs::metadata(src)?.len();
            // Cross-filesystem replay: a crash between the copy and the source
            // removal leaves both copies in place. A destination matching the
            // source by size is the completed copy (the crate's size-match
            // idempotency discipline, as in `copy_one`), so the move finishes
            // by dropping the source; a different size is a foreign file that
            // appeared after the plan, and a refused-overwrite move surfaces
            // it instead of clobbering. An allowed overwrite (the undo retry)
            // re-copies over its own file, as before.
            if overwrite == Overwrite::Refused && dst.try_exists()? {
                let meta = fs::symlink_metadata(dst)?;
                if meta.is_file() && meta.len() == src_len {
                    tracing::debug!(target: "conservatory::io", src = %src.display(), dst = %dst.display(), "mover: cross-device copy already complete (replay); removing source");
                    return fs::remove_file(src);
                }
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "destination {} appeared after the plan; refusing to overwrite",
                        dst.display()
                    ),
                ));
            }
            copy_across(src, dst, src_len, overwrite)?;
            tracing::debug!(target: "conservatory::io", src = %src.display(), "mover: remove source after cross-device copy");
            fs::remove_file(src)
        }
        Err(e) => Err(e),
    }
}

/// `rename(2)` with `RENAME_NOREPLACE` on Linux: an existing destination fails
/// with `AlreadyExists` instead of being replaced. Kernels without `renameat2`
/// (`ENOSYS`) and filesystems that reject the flag (`EINVAL`) fall back to the
/// check-then-rename shape, which reopens only the narrow post-check race on
/// systems where the atomic form does not exist.
fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        match (
            std::ffi::CString::new(src.as_os_str().as_encoded_bytes()),
            std::ffi::CString::new(dst.as_os_str().as_encoded_bytes()),
        ) {
            (Ok(src_c), Ok(dst_c)) => {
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
                    // The flag is unsupported here: degrade to the racy
                    // pre-check rather than refuse every move.
                    Some(libc::ENOSYS) | Some(libc::EINVAL) => fallback_no_replace(src, dst),
                    _ => Err(err),
                }
            }
            // A path with an interior NUL is not a valid file name; report it
            // the way the syscall would.
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains an interior NUL byte",
            )),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        fallback_no_replace(src, dst)
    }
}

fn fallback_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "destination {} appeared after the plan; refusing to overwrite",
                dst.display()
            ),
        ));
    }
    fs::rename(src, dst)
}

fn copy_one(src: &Path, dst: &Path, src_len: u64) -> io::Result<()> {
    // Idempotent copy replay: a destination that already matches by size is
    // treated as done (the source is intact in copy mode, so we can re-check).
    match fs::symlink_metadata(dst) {
        Ok(meta) if meta.is_file() && meta.len() == src_len => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "destination {} appeared after the plan; refusing to overwrite",
                    dst.display()
                ),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    copy_across(src, dst, src_len, Overwrite::Refused)
}

/// Copy `src` to `dst` via a same-dir temp file, fsync, rename, then verify the
/// size. Public to the crate so the cross-filesystem path is directly testable
/// without a second filesystem. Leaves the source untouched.
fn copy_across(src: &Path, dst: &Path, src_len: u64, overwrite: Overwrite) -> io::Result<()> {
    ensure_parent(dst)?;
    let (temp, mut output) = create_temp(dst)?;

    let result = (|| -> io::Result<()> {
        let mut input = File::open(src)?;
        let copied_len = io::copy(&mut input, &mut output)?;
        output.set_permissions(input.metadata()?.permissions())?;
        output.sync_all()?;
        drop(output);
        if copied_len != src_len {
            return Err(io::Error::other(format!(
                "copy verification failed: {} is {copied_len} bytes, expected {src_len}",
                temp.display()
            )));
        }
        match overwrite {
            Overwrite::Allowed => fs::rename(&temp, dst)?,
            Overwrite::Refused => rename_no_replace(&temp, dst)?,
        }
        tracing::debug!(target: "conservatory::io", src = %src.display(), dst = %dst.display(), bytes = src_len, "mover: copy + fsync + rename");
        Ok(())
    })();

    if result.is_err() {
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
    e.raw_os_error() == Some(18)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    #[test]
    fn rename_fast_path_moves_and_creates_parents() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("a/b/c/dst.flac");
        write(&src, b"audio");

        relocate(&src, &dst, MoveMode::Move).unwrap();

        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"audio");
    }

    #[test]
    fn move_is_idempotent_after_completion() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"x");

        relocate(&src, &dst, MoveMode::Move).unwrap();
        // Replay: source already gone, destination present => clean no-op.
        relocate(&src, &dst, MoveMode::Move).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"x");
    }

    #[test]
    fn missing_source_with_no_destination_errors() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("nope.flac");
        let dst = dir.path().join("dst.flac");
        let err = relocate(&src, &dst, MoveMode::Move).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn copy_mode_leaves_source_and_is_idempotent() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("out/dst.flac");
        write(&src, b"hello");

        relocate(&src, &dst, MoveMode::Copy).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"hello"); // source kept
        assert_eq!(fs::read(&dst).unwrap(), b"hello");

        // Replay: destination already matches by size => no-op.
        relocate(&src, &dst, MoveMode::Copy).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"hello");
    }

    #[cfg(unix)]
    #[test]
    fn copies_the_bytes_of_a_symlink_target() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.flac");
        let src = dir.path().join("link.flac");
        let dst = dir.path().join("copied.flac");
        write(&target, b"target audio bytes");
        std::os::unix::fs::symlink(&target, &src).unwrap();
        relocate(&src, &dst, MoveMode::Copy).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"target audio bytes");
        assert!(fs::symlink_metadata(&src).unwrap().is_symlink());

        let cross = dir.path().join("cross.flac");
        copy_across(
            &src,
            &cross,
            fs::metadata(&src).unwrap().len(),
            Overwrite::Refused,
        )
        .unwrap();
        assert_eq!(fs::read(&cross).unwrap(), b"target audio bytes");
    }

    #[test]
    fn forward_copy_refuses_to_replace_another_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"source");
        write(&dst, b"existing");
        let err = relocate(&src, &dst, MoveMode::Copy).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        // Exercise the final rename race boundary directly.
        let err = copy_across(&src, &dst, 6, Overwrite::Refused).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&src).unwrap(), b"source");
        assert_eq!(fs::read(&dst).unwrap(), b"existing");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn copy_across_copies_verifies_and_is_idempotent() {
        // Exercises the cross-filesystem branch directly (no second FS needed).
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("nested/dst.flac");
        write(&src, b"some bytes");

        copy_across(
            &src,
            &dst,
            fs::metadata(&src).unwrap().len(),
            Overwrite::Allowed,
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"some bytes");
        assert!(src.exists());
        // No stray temp file left behind.
        assert_eq!(fs::read_dir(dst.parent().unwrap()).unwrap().count(), 1);

        // Re-copy over an existing destination is fine.
        copy_across(
            &src,
            &dst,
            fs::metadata(&src).unwrap().len(),
            Overwrite::Allowed,
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"some bytes");
    }

    #[test]
    fn revert_move_returns_the_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"v");

        relocate(&src, &dst, MoveMode::Move).unwrap();
        revert(&src, &dst, MoveMode::Move).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"v");
        assert!(!dst.exists());
    }

    #[test]
    fn revert_move_after_an_undo_crash_is_a_noop() {
        // The undo crash window: the file is already back at the source and
        // the managed copy is gone. The retry must treat that as reverted.
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"v");

        relocate(&src, &dst, MoveMode::Move).unwrap();
        revert(&src, &dst, MoveMode::Move).unwrap();
        revert(&src, &dst, MoveMode::Move).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"v");
        assert!(!dst.exists());
    }

    #[test]
    fn revert_move_with_both_copies_present_redoes_the_move_back() {
        // A cross-filesystem move-back crashed between copy and source
        // removal: both paths hold the file. The retry completes the move
        // back and leaves the managed path empty.
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"v");
        write(&dst, b"v");

        revert(&src, &dst, MoveMode::Move).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"v");
        assert!(!dst.exists());
    }

    #[test]
    fn revert_copy_deletes_only_the_destination() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"v");

        relocate(&src, &dst, MoveMode::Copy).unwrap();
        revert(&src, &dst, MoveMode::Copy).unwrap();
        assert!(src.exists()); // source untouched
        assert!(!dst.exists());
        // Idempotent revert.
        revert(&src, &dst, MoveMode::Copy).unwrap();
    }

    #[test]
    fn src_equals_dst_is_noop() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("x.flac");
        write(&p, b"x");
        relocate(&p, &p, MoveMode::Move).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"x");
    }

    #[test]
    fn forward_move_refuses_a_destination_that_already_exists() {
        // The TOCTOU fix: a destination that appeared after the plan's exists()
        // check is a surfaced conflict, not a silently replaced file.
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.flac");
        let dst = dir.path().join("dst.flac");
        write(&src, b"mine");
        write(&dst, b"foreign");

        let err = relocate(&src, &dst, MoveMode::Move).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        // Both files are untouched: nothing was consumed or clobbered.
        assert_eq!(fs::read(&src).unwrap(), b"mine");
        assert_eq!(fs::read(&dst).unwrap(), b"foreign");
    }
}
