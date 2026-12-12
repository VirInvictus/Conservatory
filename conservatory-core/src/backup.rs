//! Database backup and restore (spec §9, the data-safety contract).
//!
//! The database is canonical and owns the files, so the curated layer a
//! re-import cannot rebuild (ratings, play counts, podcast triage, Perspectives,
//! shelf-genre overrides; spec §5.6) lives only here. `backup` snapshots it
//! through the single-writer worker with SQLite's `VACUUM INTO`: the statement
//! runs on the writer's own connection inside the blocking task (the same
//! discipline as every other write), takes a consistent copy including
//! committed WAL content, and never touches the live file. `restore` is the
//! documented replace path: stage and validate a same-directory copy of the
//! backup, checkpoint the live database's write-ahead log, and atomically
//! install the synced snapshot. The emptied sidecars are swept after the rename. Every intermediate state is safe: a crash before the rename loses
//! nothing, and a crash after it leaves only an inert empty `-wal` beside the
//! restored file, which the next open re-initializes instead of replaying.
//! The caller reopens the database afterwards (`spawn_worker` runs the
//! migrations), which also proves the restored file opens cleanly.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::db::WorkerHandle;
use crate::errors::{Error, Result};

static NEXT_RESTORE: AtomicU64 = AtomicU64::new(0);

/// The 16-byte header every SQLite 3 database starts with.
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Snapshot the live database to `out` via `VACUUM INTO`, executed through the
/// worker. Refuses an existing target so a backup is never silently
/// overwritten (the engine refuses too; this is the readable front line).
pub async fn backup(worker: &WorkerHandle, out: &Path) -> Result<()> {
    if out.exists() {
        return Err(Error::Backup(format!(
            "backup target {} already exists",
            out.display()
        )));
    }
    worker.vacuum_into(out.to_string_lossy().into_owned()).await
}

/// Replace the database at `db` with `backup_file`. File-level only: no worker
/// may be open against `db` (the CLI restores before spawning one), and the
/// caller should reopen afterwards so migrations run on the restored file.
pub fn restore(db: &Path, backup_file: &Path) -> Result<()> {
    restore_with_options(db, backup_file, false)
}

/// Like [`restore`], with explicit permission to replace a corrupt target.
pub fn restore_with_options(db: &Path, backup_file: &Path, force: bool) -> Result<()> {
    if db == backup_file {
        return Err(Error::Backup(
            "restore source and target are the same file".into(),
        ));
    }
    let mut source = File::open(backup_file)
        .map_err(|e| Error::Backup(format!("cannot open backup {}: {e}", backup_file.display())))?;
    let source_metadata = source.metadata()?;
    if !source_metadata.is_file() {
        return Err(Error::Backup(format!(
            "{} is not a file",
            backup_file.display()
        )));
    }
    let target_exists = match fs::metadata(db) {
        Ok(target) => {
            if !target.is_file() {
                return Err(Error::Backup(format!("{} is not a file", db.display())));
            }
            if db.canonicalize()? == backup_file.canonicalize()?
                || same_file(&source_metadata, &target)
            {
                return Err(Error::Backup(
                    "restore source and target are the same file".into(),
                ));
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };

    let (temp, mut staged) = create_restore_temp(db)?;
    let result = (|| -> Result<()> {
        io::copy(&mut source, &mut staged)?;
        staged.sync_all()?;
        drop(staged);
        validate_snapshot(&temp, backup_file)?;

        if target_exists {
            match checkpoint_live_wal(db) {
                Err(Error::Sqlite(e))
                    if matches!(
                        e.sqlite_error_code(),
                        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
                    ) =>
                {
                    if !force {
                        return Err(Error::Backup(format!(
                            "live database {} is corrupt: {e}; use --force to replace it",
                            db.display()
                        )));
                    }
                    // An uncheckpointed WAL alongside a corrupt main file may
                    // still contain data. Preserve it for separate recovery.
                    match fs::metadata(wal_path(db)) {
                        Ok(wal) if wal.len() > 0 => return Err(Error::Backup(
                            "the corrupt live database has a nonempty WAL; preserve it before restoring".into(),
                        )),
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(Error::Sqlite(e)) => {
                    return Err(Error::Backup(format!(
                        "cannot checkpoint {}: {e}",
                        db.display()
                    )));
                }
                other => other?,
            }
        }

        // The snapshot has been validated and synced. The rename is the
        // commit point, with only empty WAL sidecars left to clear.
        fs::rename(&temp, db)?;
        for sidecar in [wal_path(db), shm_path(db)] {
            let _ = fs::remove_file(&sidecar);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn validate_snapshot(temp: &Path, backup_file: &Path) -> Result<()> {
    let invalid = |reason: &dyn std::fmt::Display| {
        Error::Backup(format!(
            "invalid backup {}: {reason}",
            backup_file.display()
        ))
    };
    let mut header = [0u8; SQLITE_HEADER.len()];
    File::open(temp)?
        .read_exact(&mut header)
        .map_err(|e| invalid(&e))?;
    if header != *SQLITE_HEADER {
        return Err(invalid(&"not a SQLite database"));
    }
    let conn = Connection::open_with_flags(
        temp,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| invalid(&e))?;
    let mut stmt = conn
        .prepare("PRAGMA quick_check")
        .map_err(|e| invalid(&e))?;
    let mut rows = stmt.query([]).map_err(|e| invalid(&e))?;
    let first = rows
        .next()
        .map_err(|e| invalid(&e))?
        .map(|row| row.get::<_, String>(0))
        .transpose()
        .map_err(|e| invalid(&e))?;
    if first.as_deref() != Some("ok") || rows.next().map_err(|e| invalid(&e))?.is_some() {
        return Err(invalid(&first.as_deref().unwrap_or("no integrity result")));
    }
    Ok(())
}

#[cfg(unix)]
fn same_file(source: &Metadata, target: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (source.dev(), source.ino()) == (target.dev(), target.ino())
}

#[cfg(not(unix))]
fn same_file(_source: &Metadata, _target: &Metadata) -> bool {
    false
}

/// Checkpoint (and truncate) the live database's write-ahead log, so every
/// committed transaction is durable in the main file before the rename.
/// Refuses while another connection holds the database busy, rather than
/// proceeding with commits still outside the main file.
fn checkpoint_live_wal(db: &Path) -> Result<()> {
    // Probe the main file without giving SQLite permission to discard a
    // sidecar while diagnosing a corrupt target.
    let probe = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    probe.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))?;
    drop(probe);
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(Error::Backup(
            "the live database is busy; close other connections before restoring".into(),
        ));
    }
    Ok(())
}

/// The `VACUUM INTO` half of [`backup`], on the writer connection. Internal:
/// reached only through the worker (`Command::VacuumInto`).
pub(crate) fn vacuum_into(conn: &Connection, out: &str) -> Result<()> {
    conn.execute("VACUUM INTO ?1", [out])?;
    Ok(())
}

fn create_restore_temp(db: &Path) -> Result<(PathBuf, File)> {
    let name = db
        .file_name()
        .ok_or_else(|| Error::Backup(format!("{} has no file name", db.display())))?;
    loop {
        let next = NEXT_RESTORE.fetch_add(1, Ordering::Relaxed);
        let mut temp = name.to_os_string();
        temp.push(format!(
            ".{}.{}.conservatory-restore",
            std::process::id(),
            next
        ));
        let path = db.with_file_name(temp);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn wal_path(db: &Path) -> PathBuf {
    sidecar(db, "-wal")
}

fn shm_path(db: &Path) -> PathBuf {
    sidecar(db, "-shm")
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_fixture_db(path: &Path) {
        Connection::open(path)
            .unwrap()
            .execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('backup');")
            .unwrap();
    }

    #[test]
    fn sqlite_header_alone_does_not_make_a_backup_valid() {
        let dir = tempdir().unwrap();
        let live = dir.path().join("live.db");
        let source = dir.path().join("truncated.db");
        let keeper = Connection::open(&live).unwrap();
        keeper
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES ('live');",
            )
            .unwrap();
        let live_before = fs::read(&live).unwrap();
        let wal_before = fs::read(wal_path(&live)).unwrap();
        fs::write(&source, [SQLITE_HEADER.as_slice(), &[0; 16]].concat()).unwrap();

        assert!(restore_with_options(&live, &source, true).is_err());
        assert_eq!(fs::read(&live).unwrap(), live_before);
        assert_eq!(fs::read(wal_path(&live)).unwrap(), wal_before);
    }

    #[test]
    fn only_force_recovers_a_corrupt_live_file() {
        let dir = tempdir().unwrap();
        let live = dir.path().join("live.db");
        let source = dir.path().join("backup.db");
        fs::write(&live, b"damaged").unwrap();
        write_fixture_db(&source);

        let err = restore(&live, &source).unwrap_err();
        assert!(err.to_string().contains("--force"), "got: {err}");
        assert_eq!(fs::read(&live).unwrap(), b"damaged");
        restore_with_options(&live, &source, true).unwrap();
        assert_eq!(fs::read(&live).unwrap(), fs::read(&source).unwrap());
    }

    #[test]
    fn force_preserves_a_nonempty_wal_when_the_live_file_is_corrupt() {
        let dir = tempdir().unwrap();
        let live = dir.path().join("live.db");
        let source = dir.path().join("backup.db");
        fs::write(&live, b"damaged").unwrap();
        fs::write(wal_path(&live), b"uncheckpointed data").unwrap();
        write_fixture_db(&source);

        assert!(restore_with_options(&live, &source, true).is_err());
        assert_eq!(fs::read(&live).unwrap(), b"damaged");
        assert_eq!(fs::read(wal_path(&live)).unwrap(), b"uncheckpointed data");
    }

    #[test]
    fn same_file_spelling_and_hard_link_are_refused() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        write_fixture_db(&db);
        let dot = dir.path().join("./library.db");
        let hard = dir.path().join("hard.db");
        fs::hard_link(&db, &hard).unwrap();
        for alias in [dot, hard] {
            let err = restore_with_options(&db, &alias, true).unwrap_err();
            assert!(err.to_string().contains("same file"), "got: {err}");
        }
    }

    #[test]
    fn restore_refuses_a_same_path_pair() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        assert!(restore(&db, &db).is_err());
    }

    #[test]
    fn restore_refuses_a_missing_or_non_sqlite_backup() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        let missing = dir.path().join("nope.db");
        assert!(restore(&db, &missing).is_err());

        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, b"not a database at all").unwrap();
        assert!(restore(&db, &junk).is_err());
    }

    #[test]
    fn restore_replaces_the_file_and_clears_the_sidecars() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        let backup_file = dir.path().join("backup.db");
        write_fixture_db(&backup_file);
        std::fs::write(wal_path(&db), b"stale wal").unwrap();
        std::fs::write(shm_path(&db), b"stale shm").unwrap();

        restore(&db, &backup_file).unwrap();

        assert_eq!(fs::read(&db).unwrap(), fs::read(&backup_file).unwrap());
        assert!(!wal_path(&db).exists());
        assert!(!shm_path(&db).exists());
        assert!(
            !fs::read_dir(dir.path()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".conservatory-restore")),
            "no temp file left behind"
        );
    }

    #[test]
    fn a_failed_restore_leaves_the_live_file_alone() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        std::fs::write(&db, b"live body").unwrap();
        let backup_file = dir.path().join("backup.db");
        write_fixture_db(&backup_file);

        // A live file that is not a database fails at the checkpoint step.
        assert!(restore(&db, &backup_file).is_err());
        assert_eq!(fs::read(&db).unwrap(), b"live body");

        // A directory cannot be read as a backup.
        let not_a_file = dir.path().join("dir.db");
        std::fs::create_dir(&not_a_file).unwrap();
        assert!(restore(&db, &not_a_file).is_err());
        assert_eq!(fs::read(&db).unwrap(), b"live body");
    }

    #[test]
    fn the_checkpoint_folds_wal_resident_commits_into_the_main_file() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        let live = Connection::open(&db).unwrap();
        live.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE t(v TEXT);
             INSERT INTO t VALUES ('precious');",
        )
        .unwrap();
        // Keep a second connection attached (a plain read, so no read
        // transaction blocks the checkpoint below) so the writer's close
        // cannot run the checkpoint-and-remove for us: the commit must stay
        // WAL-resident.
        let keeper = Connection::open(&db).unwrap();
        keeper.execute_batch("SELECT count(*) FROM t;").unwrap();
        drop(live);
        assert!(
            wal_path(&db).metadata().unwrap().len() > 0,
            "the commit is WAL-resident"
        );

        checkpoint_live_wal(&db).unwrap();

        // The crash-window property: the main file alone now carries every
        // committed transaction, no sidecar required.
        let alone = dir.path().join("alone.db");
        fs::copy(&db, &alone).unwrap();
        let v: String = Connection::open(&alone)
            .unwrap()
            .query_row("SELECT v FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "precious");
        drop(keeper);
    }

    #[test]
    fn restore_refuses_while_a_reader_holds_the_live_database() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("library.db");
        let backup_file = dir.path().join("backup.db");
        let live = Connection::open(&db).unwrap();
        live.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE t(v TEXT);
             INSERT INTO t VALUES ('live');",
        )
        .unwrap();
        let backup = Connection::open(&backup_file).unwrap();
        backup
            .execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('backup');")
            .unwrap();

        // An open read transaction keeps a checkpoint from completing: the
        // restore must refuse rather than replace a database with commits
        // still outside its main file.
        let reader = Connection::open(&db).unwrap();
        reader
            .execute_batch(
                "BEGIN;
             SELECT count(*) FROM t;",
            )
            .unwrap();

        let err = restore_with_options(&db, &backup_file, true).unwrap_err();
        assert!(err.to_string().contains("busy"), "got: {err}");
        let v: String = reader
            .query_row("SELECT v FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "live", "the live database is untouched by the refusal");
    }

    #[test]
    fn the_post_rename_crash_window_is_inert() {
        let dir = tempdir().unwrap();

        // The restored database: a WAL-mode file (as every VACUUM INTO
        // snapshot of this library is), single file after its close.
        let restored_src = dir.path().join("restored.db");
        let restored = Connection::open(&restored_src).unwrap();
        restored
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE t(v TEXT);
                 INSERT INTO t VALUES ('fresh');",
            )
            .unwrap();
        drop(restored);

        // An old database with a committed frame stranded in its WAL, kept
        // WAL-resident by a second attached connection (one plain read, so
        // the sidecars survive the writer's close).
        let old_src = dir.path().join("old.db");
        let old = Connection::open(&old_src).unwrap();
        old.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE t(v TEXT);
             INSERT INTO t VALUES ('stale');",
        )
        .unwrap();
        let keeper = Connection::open(&old_src).unwrap();
        keeper.execute_batch("SELECT count(*) FROM t;").unwrap();
        drop(old);
        let stale_shm = fs::read(shm_path(&old_src)).unwrap();
        assert!(wal_path(&old_src).metadata().unwrap().len() > 0);
        drop(keeper);

        // Assemble the crash window the new ordering can leave behind: the
        // rename has installed the restored file, the checkpoint emptied the
        // WAL, and the sweep has not run (0-byte -wal plus the old -shm).
        let db = dir.path().join("library.db");
        fs::copy(&restored_src, &db).unwrap();
        fs::write(wal_path(&db), b"").unwrap();
        fs::write(shm_path(&db), &stale_shm).unwrap();

        let conn = Connection::open(&db).unwrap();
        let v: String = conn.query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "fresh", "the stale WAL must not replay over the restore");
        let ok: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
    }
}
