//! The move journal: the SQLite ledger behind the crash-safe mover (spec §5.4).
//!
//! Writes (`create_job`, `complete_operation`, `revert_operation`,
//! `set_job_state`) run on the single writer via the worker; reads
//! (`in_progress_jobs`, `job_operations`, `get_job`) run on the read pool. Each
//! multi-statement write is one transaction so the journal row and the DB path
//! update it implies never diverge (docs/mover.md).

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use crate::errors::{Error, Result};
use crate::mover::identity::FileIdentity;
use crate::mover::{MoveKind, MoveMode, MoveOp};

/// Lifecycle of a move job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    InProgress,
    Completed,
    Undone,
    Failed,
}

impl JobState {
    /// The TEXT value stored in `move_jobs.state` (public so the CLI's
    /// `organize --jobs` listing can print it).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Undone => "undone",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            "undone" => Self::Undone,
            "failed" => Self::Failed,
            other => return Err(Error::Move(format!("unknown job state {other:?}"))),
        })
    }
}

/// Whether an operation has been applied to disk yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpState {
    Pending,
    Done,
}

impl OpState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "pending" => Self::Pending,
            "done" => Self::Done,
            other => return Err(Error::Move(format!("unknown op state {other:?}"))),
        })
    }
}

/// A `move_jobs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveJobRow {
    pub id: i64,
    pub kind: String,
    pub mode: String,
    pub library_root: String,
    pub state: JobState,
    pub created_at: i64,
}

/// A `move_operations` row, in `seq` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOpRow {
    pub id: i64,
    pub seq: i64,
    pub track_id: Option<i64>,
    pub album_id: Option<i64>,
    pub book_id: Option<i64>,
    pub src_path: String,
    pub dst_path: String,
    pub db_old_path: Option<String>,
    pub db_new_path: Option<String>,
    pub state: OpState,
    /// The file this operation carries: its source until the operation is done,
    /// its destination after. `None` for an operation journaled before
    /// migration 0023.
    pub identity: Option<FileIdentity>,
}

// --- Writes (single writer, via the worker) ---

/// Insert a job and all its operations as `pending`, atomically. This is the
/// durable record written *before* any file is touched.
pub(crate) fn create_job(
    conn: &mut Connection,
    kind: MoveKind,
    mode: MoveMode,
    library_root: &str,
    created_at: i64,
    ops: &[MoveOp],
) -> Result<i64> {
    let tx = conn.transaction()?;
    let job_id = insert_job(&tx, kind, mode, library_root, created_at, ops)?;
    tx.commit()?;
    Ok(job_id)
}

/// Write a job inside the caller's open transaction.
pub(crate) fn insert_job(
    tx: &rusqlite::Transaction<'_>,
    kind: MoveKind,
    mode: MoveMode,
    library_root: &str,
    created_at: i64,
    ops: &[MoveOp],
) -> Result<i64> {
    tx.execute(
        "INSERT INTO move_jobs (kind, mode, library_root, state, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            kind.as_str(),
            mode.as_str(),
            library_root,
            JobState::InProgress.as_str(),
            created_at,
        ],
    )?;
    let job_id = tx.last_insert_rowid();
    for (i, op) in ops.iter().enumerate() {
        let src = op.src.to_string_lossy();
        let dst = op.dst.to_string_lossy();
        // Best-effort: a source that cannot be read here fails the move itself,
        // where the caller sees it.
        let identity = FileIdentity::stat(&op.src).ok();
        tx.execute(
            "INSERT INTO move_operations
                (job_id, seq, track_id, album_id, book_id,
                 src_path, dst_path, db_old_path, db_new_path, state,
                 file_size, file_mtime_ns, file_ino, file_btime_ns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                job_id,
                i as i64,
                op.track_id,
                op.album_id,
                op.book_id,
                src.as_ref(),
                dst.as_ref(),
                op.db_old,
                op.db_new,
                OpState::Pending.as_str(),
                identity.as_ref().map(|i| i.size),
                identity.as_ref().map(|i| i.mtime_ns),
                identity.as_ref().map(|i| i.ino),
                identity.as_ref().and_then(|i| i.btime_ns),
            ],
        )?;
    }
    Ok(job_id)
}

/// Record the file an operation carries, replacing what was there.
pub(crate) fn record_identity(conn: &Connection, op_id: i64, id: &FileIdentity) -> Result<()> {
    conn.execute(
        "UPDATE move_operations
         SET file_size = ?2, file_mtime_ns = ?3, file_ino = ?4,
             file_btime_ns = ?5, file_sha256 = ?6
         WHERE id = ?1",
        params![op_id, id.size, id.mtime_ns, id.ino, id.btime_ns, id.sha256],
    )?;
    Ok(())
}

/// Mark an operation `done` and apply the DB path it implies, in one
/// transaction: the move's `from` path is `db_old`, its `to` path is `db_new`.
/// `identity` is the file as it now sits at the destination.
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_operation(
    conn: &mut Connection,
    op_id: i64,
    track_id: Option<i64>,
    album_id: Option<i64>,
    book_id: Option<i64>,
    db_old_path: Option<&str>,
    db_new_path: Option<&str>,
    identity: Option<&FileIdentity>,
) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE move_operations SET state = ?2 WHERE id = ?1",
        params![op_id, OpState::Done.as_str()],
    )?;
    if let Some(identity) = identity {
        record_identity(&tx, op_id, identity)?;
    }
    let job_id = op_job_id(&tx, op_id)?;
    apply_db_path(
        &tx,
        job_id,
        track_id,
        album_id,
        book_id,
        db_old_path,
        db_new_path,
        false,
    )?;
    tx.commit()?;
    Ok(())
}

/// Restore the pre-move DB path and reset the operation to `pending` (so undo is
/// itself replayable), in one transaction. Undo is the reverse move, so its
/// `from` path is `db_new` and its `to` path is `db_old`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn revert_operation(
    conn: &mut Connection,
    op_id: i64,
    track_id: Option<i64>,
    album_id: Option<i64>,
    book_id: Option<i64>,
    db_old_path: Option<&str>,
    db_new_path: Option<&str>,
) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE move_operations SET state = ?2 WHERE id = ?1",
        params![op_id, OpState::Pending.as_str()],
    )?;
    let job_id = op_job_id(&tx, op_id)?;
    apply_db_path(
        &tx,
        job_id,
        track_id,
        album_id,
        book_id,
        db_new_path,
        db_old_path,
        true,
    )?;
    tx.commit()?;
    Ok(())
}

/// Point the moved row's path columns at `to`: a track's `file_path` and its
/// album's `folder_path` (the album root, see [`album_folder_root`]), or a
/// book's chapter rows and its `folder_path`. The book chapters are matched by
/// (`book_id`, `from`), so a single M4B that backs many chapters rewrites all
/// of them in one statement while a per-chapter file rewrites exactly its one
/// row. A `None` `to` leaves the rows untouched (the track/album branch ignores
/// `from`).
#[allow(clippy::too_many_arguments)]
fn apply_db_path(
    tx: &Connection,
    job_id: Option<i64>,
    track_id: Option<i64>,
    album_id: Option<i64>,
    book_id: Option<i64>,
    from: Option<&str>,
    to: Option<&str>,
    reverting: bool,
) -> Result<()> {
    // The album cover op (a move-mode import's journaled sidecar: `album_id`
    // set, `track_id` and `book_id` `None`) rewrites `albums.cover_path` under
    // its (album_id, from) guard, the book branch's shape. The forward set is
    // left to the import's post-move write (it stamps the accent too); the undo
    // is the journal's business: a reorg-style op (both paths set) rewrites the
    // pointer, while an import op (`db_old` is `None`, no managed cover existed
    // before) clears it, so undo never leaves the album pointing at a file that
    // moved back to the source. Runs before the `to`-less early return, which
    // the import undo hits.
    if let Some(album_id) = album_id
        && track_id.is_none()
        && book_id.is_none()
        && let Some(from) = from
    {
        match to {
            Some(to) => {
                tx.execute(
                    "UPDATE albums SET cover_path = ?3 WHERE id = ?1 AND cover_path = ?2",
                    params![album_id, from, to],
                )?;
            }
            None => {
                tx.execute(
                    "UPDATE albums SET cover_path = NULL WHERE id = ?1 AND cover_path = ?2",
                    params![album_id, from],
                )?;
            }
        }
    }
    // The book cover op's import shape (`book_id` set, `track_id`/`album_id`
    // `None`): the undo clears `books.cover_path` under its (book_id, from)
    // guard, exactly the album branch's reasoning. The forward pointer is the
    // import's post-move write; the reorg-shaped op (both paths set) is
    // handled by the guarded rewrite inside the book branch below.
    if let Some(book_id) = book_id
        && track_id.is_none()
        && album_id.is_none()
        && let Some(from) = from
        && to.is_none()
    {
        tx.execute(
            "UPDATE books SET cover_path = NULL WHERE id = ?1 AND cover_path = ?2",
            params![book_id, from],
        )?;
    }
    let Some(to) = to else { return Ok(()) };
    if let Some(track_id) = track_id {
        tx.execute(
            "UPDATE tracks SET file_path = ?2 WHERE id = ?1",
            params![track_id, to],
        )?;
    }
    if let Some(album_id) = album_id {
        let folder = match job_id {
            Some(job_id) => album_folder_root(tx, job_id, album_id, to, reverting)?,
            None => parent_string(to),
        };
        tx.execute(
            "UPDATE albums SET folder_path = ?2 WHERE id = ?1",
            params![album_id, folder],
        )?;
    }
    if let Some(book_id) = book_id {
        if let Some(from) = from {
            tx.execute(
                "UPDATE book_chapters SET file_path = ?3 WHERE book_id = ?1 AND file_path = ?2",
                params![book_id, from, to],
            )?;
            // The book's cover op rides the same journal (its `from` is the
            // old cover path, not a chapter path, so this fires only for it;
            // the match guard keeps every other op a no-op here). Like the
            // chapter rewrite it is guarded and undo-symmetric.
            tx.execute(
                "UPDATE books SET cover_path = ?3 WHERE id = ?1 AND cover_path = ?2",
                params![book_id, from, to],
            )?;
        }
        tx.execute(
            "UPDATE books SET folder_path = ?2 WHERE id = ?1",
            params![book_id, parent_string(to)],
        )?;
    }
    Ok(())
}

/// The job id an operation row belongs to, read back inside the completing
/// transaction so the album-folder fold can see the whole job.
fn op_job_id(tx: &Connection, op_id: i64) -> Result<Option<i64>> {
    Ok(tx
        .query_row(
            "SELECT job_id FROM move_operations WHERE id = ?1",
            params![op_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// The album folder a completed (or reverted) move leaves behind: the deepest
/// directory every one of the job's destination paths for the album shares,
/// folded with this op's own destination. A flat album's ops all share one
/// parent, so this equals the single `parent()` it used to return; an album
/// whose template renders a disc level converges on the folder *above* the
/// disc subfolders, so covers (written into `folder_path`) land at the album
/// root instead of inside `CD1/` (the 2026-08-23 sweep). The fold reads the
/// journal's planned rows for the whole job, not the ops applied so far, so
/// the result is order-independent and stable across the crash-safe
/// roll-forward; an undo folds the same rows' `from` sides.
fn album_folder_root(
    tx: &Connection,
    job_id: i64,
    album_id: i64,
    to: &str,
    reverting: bool,
) -> Result<String> {
    let column = if reverting {
        "db_old_path"
    } else {
        "db_new_path"
    };
    let sql = format!("SELECT {column} FROM move_operations WHERE job_id = ?1 AND album_id = ?2");
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map(params![job_id, album_id], |row| {
        row.get::<_, Option<String>>(0)
    })?;
    let mut acc: Option<String> = None;
    for path in rows {
        // A destination at the tree root (no parent) would collapse the fold;
        // skip it rather than let it erase the shared prefix.
        if let Some(parent) = path?
            .as_deref()
            .map(parent_string)
            .filter(|p| !p.is_empty())
        {
            acc = Some(match acc {
                None => parent,
                Some(cur) => common_directory(&cur, &parent),
            });
        }
    }
    let own = parent_string(to);
    Ok(match acc {
        None => own,
        Some(cur) if !own.is_empty() => common_directory(&cur, &own),
        Some(cur) => cur,
    })
}

/// The deepest directory two root-relative paths share, compared by component.
/// Empty when they share none.
fn common_directory(a: &str, b: &str) -> String {
    let mut acc = PathBuf::new();
    for (x, y) in Path::new(a).components().zip(Path::new(b).components()) {
        if x == y {
            acc.push(x);
        } else {
            break;
        }
    }
    acc.to_string_lossy().into_owned()
}

/// The parent directory of a root-relative path, as a string (the folder the
/// album / book is recorded under). An empty string if there is no parent.
fn parent_string(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) fn set_job_state(conn: &Connection, job_id: i64, state: JobState) -> Result<()> {
    conn.execute(
        "UPDATE move_jobs SET state = ?2 WHERE id = ?1",
        params![job_id, state.as_str()],
    )?;
    Ok(())
}

// --- Reads (read pool) ---

/// A [`MoveJobRow`] with its operation progress (the `organize --jobs`
/// listing): `ops_done` of `ops_total` operations have been applied to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveJobSummary {
    pub job: MoveJobRow,
    pub ops_done: i64,
    pub ops_total: i64,
}

/// Every job with its progress, newest first. The inspection surface behind
/// `organize --jobs`: a job stuck `in_progress` (its files unrecoverable) is
/// visible here and clearable with [`crate::mover::cancel`].
pub fn list_jobs(conn: &Connection) -> Result<Vec<MoveJobSummary>> {
    let mut stmt = conn.prepare(
        "SELECT j.id, j.kind, j.mode, j.library_root, j.state, j.created_at,
                COALESCE(SUM(o.state = 'done'), 0) AS ops_done,
                COUNT(o.id) AS ops_total
         FROM move_jobs j
         LEFT JOIN move_operations o ON o.job_id = j.id
         GROUP BY j.id ORDER BY j.id DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        let ops_done: i64 = row.get("ops_done")?;
        let ops_total: i64 = row.get("ops_total")?;
        Ok(row_to_job(row)?.map(|job| MoveJobSummary {
            job,
            ops_done,
            ops_total,
        }))
    })?;
    rows.map(|r| r?).collect()
}

/// All jobs still `in_progress` (interrupted by a crash), oldest first.
pub fn in_progress_jobs(conn: &Connection) -> Result<Vec<MoveJobRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, mode, library_root, state, created_at
         FROM move_jobs WHERE state = 'in_progress' ORDER BY id",
    )?;
    let rows = stmt.query_map([], row_to_job)?;
    rows.map(|r| r?).collect()
}

pub fn get_job(conn: &Connection, job_id: i64) -> Result<Option<MoveJobRow>> {
    conn.query_row(
        "SELECT id, kind, mode, library_root, state, created_at FROM move_jobs WHERE id = ?1",
        params![job_id],
        row_to_job,
    )
    .optional()?
    .transpose()
}

/// A job's operations in `seq` order.
pub fn job_operations(conn: &Connection, job_id: i64) -> Result<Vec<MoveOpRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {OP_COLUMNS} FROM move_operations WHERE job_id = ?1 ORDER BY seq"
    ))?;
    let rows = stmt.query_map(params![job_id], row_to_op)?;
    rows.map(|r| r?).collect()
}

/// The applied operations that put a file at `dst_path` (absolute).
pub fn operations_at(conn: &Connection, dst_path: &str) -> Result<Vec<MoveOpRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {OP_COLUMNS} FROM move_operations WHERE dst_path = ?1 AND state = 'done'"
    ))?;
    let rows = stmt.query_map(params![dst_path], row_to_op)?;
    rows.map(|r| r?).collect()
}

const OP_COLUMNS: &str = "id, seq, track_id, album_id, book_id,
    src_path, dst_path, db_old_path, db_new_path, state,
    file_size, file_mtime_ns, file_ino, file_btime_ns, file_sha256";

// The row mappers return `rusqlite::Result<Result<Row>>`: the outer is a query
// error, the inner an enum-parse error. The callers flatten with `r?`.
fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<MoveJobRow>> {
    let state: String = row.get("state")?;
    Ok((|| {
        Ok(MoveJobRow {
            id: row.get("id")?,
            kind: row.get("kind")?,
            mode: row.get("mode")?,
            library_root: row.get("library_root")?,
            state: JobState::parse(&state)?,
            created_at: row.get("created_at")?,
        })
    })())
}

fn row_to_op(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<MoveOpRow>> {
    let state: String = row.get("state")?;
    Ok((|| {
        Ok(MoveOpRow {
            id: row.get("id")?,
            seq: row.get("seq")?,
            track_id: row.get("track_id")?,
            album_id: row.get("album_id")?,
            book_id: row.get("book_id")?,
            src_path: row.get("src_path")?,
            dst_path: row.get("dst_path")?,
            db_old_path: row.get("db_old_path")?,
            db_new_path: row.get("db_new_path")?,
            state: OpState::parse(&state)?,
            identity: row_to_identity(row)?,
        })
    })())
}

fn row_to_identity(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<FileIdentity>> {
    let (Some(size), Some(mtime_ns), Some(ino)) = (
        row.get("file_size")?,
        row.get("file_mtime_ns")?,
        row.get("file_ino")?,
    ) else {
        return Ok(None);
    };
    Ok(Some(FileIdentity {
        size,
        mtime_ns,
        ino,
        btime_ns: row.get("file_btime_ns")?,
        sha256: row.get("file_sha256")?,
    }))
}
