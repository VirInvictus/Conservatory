//! Crash-safe file mover (spec §5.4, docs/mover.md, roadmap Phase 2c).
//!
//! Moving the user's files is the headline risk: a move bug damages a real
//! library (AGENTS.md hard rule). Every relocation is a journaled **job** with a
//! dry-run preview, an undo journal written *before* any file is touched, and
//! crash-safe roll-forward replay on restart. The journal lives in SQLite
//! (migration `0002`, written through the single-writer worker); the file I/O
//! itself runs off the worker.
//!
//! The engine layers are: [`fsops`] (the idempotent per-file primitive),
//! [`identity`] (the evidence that a file is the one a move carries),
//! [`journal`] (the DB ledger), and the orchestration in this module
//! ([`plan`] / [`apply`] / [`undo`] / [`recover`]).

pub mod fsops;
pub mod identity;
pub mod journal;
pub mod managed_path;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::db::{ReadPool, TrackRenderRow, WorkerHandle};
use crate::errors::{Error, Result};
use crate::mover::fsops::Step;
use crate::mover::identity::FileIdentity;
use crate::mover::journal::{JobState, MoveJobRow, MoveOpRow, OpState};
use crate::path_template::{PathTemplate, TrackFields, find_collisions};

/// Whether a job consumes its sources (`Move`) or leaves them in place (`Copy`).
/// Copy-vs-move is a per-import user choice (spec §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveMode {
    Move,
    Copy,
}

impl MoveMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Copy => "copy",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "move" => Ok(Self::Move),
            "copy" => Ok(Self::Copy),
            other => Err(Error::Move(format!("unknown move mode {other:?}"))),
        }
    }
}

/// One file relocation within a job, built by the caller (the engine renders
/// `dst` via Phase 2a). Paths are absolute for the filesystem; `db_old`/`db_new`
/// are the relative-to-root values stored in the DB, recorded for the update and
/// the undo.
#[derive(Debug, Clone)]
pub struct MoveOp {
    pub track_id: Option<i64>,
    pub album_id: Option<i64>,
    /// The book this moved file belongs to (spec §5.7). On completion every
    /// `book_chapters` row of the book whose `file_path` matches the moved file
    /// is rewritten (one file can back many chapters in a single M4B). A music op
    /// leaves it `None`, and a book op leaves `track_id` / `album_id` `None`.
    pub book_id: Option<i64>,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub db_old: Option<String>,
    pub db_new: Option<String>,
}

/// Build the organize move ops by re-rendering each track's target path from the
/// DB (the `organize` flow, spec §5.1). `albums = None` covers the whole library;
/// `Some(set)` scopes to the given album ids (a path-affecting tag edit). This is
/// the single source of the render-to-`MoveOp` mapping shared by the CLI
/// (`organize`, `tag set`) and the GUI; a new `TrackFields` field is then added
/// in exactly one place.
pub fn organize_ops(rows: &[TrackRenderRow], root: &Path, albums: Option<&[i64]>) -> Vec<MoveOp> {
    let template = PathTemplate::default_music();
    rows.iter()
        .filter(|row| match albums {
            Some(set) => row.album_id.map(|a| set.contains(&a)).unwrap_or(false),
            None => true,
        })
        .map(|row| {
            let fields = TrackFields {
                shelf_genre: row.shelf_genre.as_deref(),
                albumartist: row.album_artist_sort.as_deref(),
                album: row.album.as_deref(),
                year: row.year,
                track_no: row.track_no,
                disc_no: row.disc_no,
                title: Some(row.title.as_str()),
                artist: row.track_artist.as_deref(),
                ext: row.format.as_deref(),
            };
            let rel = template.render(&fields);
            MoveOp {
                track_id: Some(row.track_id),
                album_id: row.album_id,
                book_id: None,
                src: root.join(&row.file_path),
                dst: root.join(&rel),
                db_old: Some(row.file_path.clone()),
                db_new: Some(rel.to_string_lossy().into_owned()),
            }
        })
        .collect()
}

/// Why a job is running: a fresh import, or a re-render of the managed tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    Import,
    Organize,
}

impl MoveKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Organize => "organize",
        }
    }
}

/// A reason a planned operation cannot run. A plan with any conflict is refused
/// by [`apply`] (no silent overwrite or auto-rename, the safe default). Every
/// variant names the files involved, so a conflict report is actionable on its
/// own (the pre-1.0 gate's real-library run surfaced 25 duplicates and the
/// op-index form gave no way to see which files competed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    /// Two or more operations target the same path. `srcs` are the competing
    /// source files, in op order.
    DuplicateTarget { dst: PathBuf, srcs: Vec<PathBuf> },
    /// The source file does not exist.
    MissingSource { src: PathBuf },
    /// The destination already exists (refusing to overwrite).
    TargetExists { dst: PathBuf, src: PathBuf },
}

/// The dry-run preview: the operations that would run, the conflicts that block
/// them, and how many no-op (`src == dst`) operations were skipped. Pure: built
/// without touching anything but `stat`.
#[derive(Debug)]
pub struct MovePlan {
    pub ops: Vec<MoveOp>,
    pub conflicts: Vec<Conflict>,
    pub skipped: usize,
}

impl MovePlan {
    pub fn is_blocked(&self) -> bool {
        !self.conflicts.is_empty()
    }
}

/// Build the dry-run plan for a set of operations. No side effects: it reads the
/// filesystem (existence checks) but changes nothing.
pub fn plan(ops: Vec<MoveOp>) -> MovePlan {
    let mut conflicts = Vec::new();

    // Duplicate targets across the batch (reuses the Phase 2a collision finder).
    let dsts: Vec<PathBuf> = ops.iter().map(|o| o.dst.clone()).collect();
    for (dst, idxs) in find_collisions(&dsts) {
        let srcs = idxs.iter().map(|&i| ops[i].src.clone()).collect();
        conflicts.push(Conflict::DuplicateTarget { dst, srcs });
    }

    let mut actionable = Vec::new();
    let mut skipped = 0;
    for op in ops.into_iter() {
        if op.src == op.dst {
            skipped += 1;
            continue;
        }
        if !op.src.exists() {
            conflicts.push(Conflict::MissingSource {
                src: op.src.clone(),
            });
            continue;
        }
        if op.dst.exists() {
            conflicts.push(Conflict::TargetExists {
                dst: op.dst.clone(),
                src: op.src.clone(),
            });
            continue;
        }
        actionable.push(op);
    }

    MovePlan {
        ops: actionable,
        conflicts,
        skipped,
    }
}

/// Apply a move job: journal it (durable) **before** any file moves, then run
/// each operation and finalize. Refuses a plan with any conflict, moving nothing.
/// Returns the new job id.
pub async fn apply(
    worker: &WorkerHandle,
    pool: &ReadPool,
    kind: MoveKind,
    mode: MoveMode,
    library_root: &Path,
    created_at: i64,
    ops: Vec<MoveOp>,
) -> Result<i64> {
    let plan = plan(ops);
    if plan.is_blocked() {
        return Err(Error::MoveRefused(plan.conflicts));
    }

    let root = library_root.to_string_lossy().into_owned();
    let job_id = worker
        .create_move_job(kind, mode, root, created_at, plan.ops)
        .await?;

    // The journal is now the source of truth for execution; drive it.
    run_job(worker, pool, job_id).await?;
    Ok(job_id)
}

pub(crate) async fn run_job(worker: &WorkerHandle, pool: &ReadPool, job_id: i64) -> Result<()> {
    let job = read_job(pool, job_id)?;
    drive_job(worker, pool, &job).await
}

/// Roll-forward recovery: drive every `in_progress` job to completion. Called at
/// startup before normal operation. Idempotent (already-moved files are no-ops).
/// Returns the number of jobs recovered.
pub async fn recover(worker: &WorkerHandle, pool: &ReadPool) -> Result<usize> {
    let jobs = {
        let conn = pool.open()?;
        journal::in_progress_jobs(&conn)?
    };
    let n = jobs.len();
    for job in &jobs {
        drive_job(worker, pool, job).await?;
    }
    Ok(n)
}

/// Cancel a stuck `in_progress` job: mark it `failed` so [`recover`] stops
/// retrying it (recovery only drives `in_progress` jobs). The escape hatch for
/// a job that can never roll forward (a source file gone with no destination
/// in place): without it, every recovery gate fails on the same job forever.
/// Touches no files and no DB paths; operations already applied stay applied,
/// and [`undo`] still works on the failed job (it reverts only `done` ops).
/// Refuses any other state: completed / undone / failed jobs block nothing.
pub async fn cancel(worker: &WorkerHandle, pool: &ReadPool, job_id: i64) -> Result<()> {
    let job = read_job(pool, job_id)?;
    if job.state != JobState::InProgress {
        return Err(Error::Move(format!(
            "job {job_id} is {}, not in_progress; only a stuck in-progress job can be cancelled",
            job.state.as_str()
        )));
    }
    worker.set_job_state(job_id, JobState::Failed).await?;
    Ok(())
}

/// Undo a job: revert each `done` operation in reverse, then mark the job
/// `undone`. Idempotent.
///
/// A file that is missing, was replaced since the job ran, or whose original
/// path is now taken is left where it is, along with its DB path. The rest of
/// the job is still reverted, and the call returns [`Error::UndoHeld`] naming
/// each held file. The job keeps its state, so a later undo picks up only what
/// was held.
pub async fn undo(worker: &WorkerHandle, pool: &ReadPool, job_id: i64) -> Result<()> {
    let job = read_job(pool, job_id)?;
    if job.state == JobState::Undone {
        return Ok(());
    }
    let mode = MoveMode::parse(&job.mode)?;
    let mut ops = {
        let conn = pool.open()?;
        journal::job_operations(&conn, job_id)?
    };
    ops.reverse();

    let mut held: Vec<(PathBuf, String)> = Vec::new();
    let mut held_dirs: HashSet<PathBuf> = HashSet::new();
    for op in &ops {
        if op.state != OpState::Done {
            continue;
        }
        let src = PathBuf::from(&op.src_path);
        let dst = PathBuf::from(&op.dst_path);
        match run_step(worker, op, &op.dst_path, move |id| {
            fsops::revert_step(&src, &dst, mode, id)
        })
        .await
        {
            Ok(_) => {}
            Err(Error::Io(e))
                if fsops::is_refusal(&e) || e.kind() == std::io::ErrorKind::NotFound =>
            {
                tracing::warn!(target: "conservatory::io", job = job_id, error = %e, "mover: undo left a file in place");
                held_dirs.extend(Path::new(&op.dst_path).parent().map(Path::to_path_buf));
                held.push((PathBuf::from(&op.dst_path), e.to_string()));
                continue;
            }
            Err(e) => return Err(e),
        }
        worker
            .revert_operation(
                op.id,
                op.track_id,
                op.album_id,
                op.book_id,
                op.db_old_path.clone(),
                op.db_new_path.clone(),
            )
            .await?;
    }
    if held.is_empty() {
        worker.set_job_state(job_id, JobState::Undone).await?;
    }

    // The destination folders this revert just emptied may hold canonical
    // cover files the post-move resync wrote (covers are deliberately not
    // journaled, see covers.rs), and the undo that moves the audio back would
    // strand those bytes in the abandoned tree (issue #8; the Phase 20 crash
    // drill stranded 13 of them). Prune the canonical covers from destination
    // folders no live row still claims. Best-effort like the resync itself: a
    // prune failure never un-does the completed revert, it only leaves
    // re-derivable bytes behind.
    let root = Path::new(&job.library_root);
    let mut abandoned: HashSet<PathBuf> = HashSet::new();
    for op in &ops {
        if op.state != OpState::Done {
            continue;
        }
        if let Some(dir) = Path::new(&op.dst_path).parent()
            && !held_dirs.contains(dir)
            && let Ok(rel) = dir.strip_prefix(root)
            && !rel.as_os_str().is_empty()
        {
            abandoned.insert(rel.to_path_buf());
        }
    }
    let abandoned: Vec<PathBuf> = abandoned.into_iter().collect();
    if let Err(e) = crate::covers::prune_orphaned_covers(pool, root, &abandoned).await {
        tracing::warn!(
            target: "conservatory::io",
            job = job_id,
            error = %e,
            "mover: abandoned-cover prune failed; the revert itself is complete"
        );
    }
    if held.is_empty() {
        Ok(())
    } else {
        Err(Error::UndoHeld(held))
    }
}

/// Run one file operation off the async threads. When it needs a digest on
/// record, hash `carried` (the path holding the operation's file), journal the
/// result, and only then let the operation copy or delete anything.
async fn run_step(
    worker: &WorkerHandle,
    op: &MoveOpRow,
    carried: &str,
    step: impl Fn(Option<&FileIdentity>) -> std::io::Result<Step> + Clone + Send + 'static,
) -> Result<Option<FileIdentity>> {
    let mut identity = op.identity.clone();
    for _ in 0..=fsops::DIGEST_ATTEMPTS {
        let (step, id) = (step.clone(), identity.clone());
        match blocking(move || step(id.as_ref())).await? {
            Step::Done(id) => return Ok(id),
            Step::NeedsDigest => {
                let path = PathBuf::from(carried);
                let id = blocking(move || FileIdentity::with_digest(&path)).await?;
                worker.record_operation_identity(op.id, id.clone()).await?;
                identity = Some(id);
            }
        }
    }
    Err(Error::Io(fsops::unstable(Path::new(carried))))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T> {
    Ok(tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Move(format!("file task failed to run: {e}")))??)
}

/// Bring the journal up to date after Conservatory itself rewrote the managed
/// file at `path` (absolute), so a later undo still recognises it. Call it only
/// after our own writes: an outside edit must stay visible to undo as a change.
/// A file no journaled move put there needs nothing.
pub async fn refresh_identity(worker: &WorkerHandle, pool: &ReadPool, path: &Path) -> Result<()> {
    let ops = {
        let conn = pool.open()?;
        journal::operations_at(&conn, &path.to_string_lossy())?
    };
    for op in ops {
        let Some(old) = op.identity else { continue };
        let path = path.to_path_buf();
        let id = blocking(move || match old.sha256 {
            Some(_) => FileIdentity::with_digest(&path),
            None => FileIdentity::stat(&path),
        })
        .await?;
        worker.record_operation_identity(op.id, id).await?;
    }
    Ok(())
}

/// Execute a job's still-`pending` operations and finalize it. Shared by
/// [`apply`] and [`recover`]; idempotent per operation.
///
/// Each `relocate` runs on the blocking thread pool (`spawn_blocking`), not
/// the worker thread: the GUI's runtime has one worker, and it also drives
/// the player, MPRIS, and the scrobble outbox, so a large job blocking in
/// file I/O inline would freeze them all for its duration.
async fn drive_job(worker: &WorkerHandle, pool: &ReadPool, job: &MoveJobRow) -> Result<()> {
    let mode = MoveMode::parse(&job.mode)?;
    let ops = {
        let conn = pool.open()?;
        journal::job_operations(&conn, job.id)?
    };

    for op in ops {
        if op.state == OpState::Done {
            continue;
        }
        let src = PathBuf::from(&op.src_path);
        let dst = PathBuf::from(&op.dst_path);
        let identity = run_step(worker, &op, &op.src_path, move |id| {
            fsops::relocate_step(&src, &dst, mode, id)
        })
        .await?;
        worker
            .complete_operation(
                op.id,
                op.track_id,
                op.album_id,
                op.book_id,
                op.db_old_path,
                op.db_new_path,
                identity,
            )
            .await?;
    }

    worker.set_job_state(job.id, JobState::Completed).await?;
    Ok(())
}

fn read_job(pool: &ReadPool, job_id: i64) -> Result<MoveJobRow> {
    let conn = pool.open()?;
    journal::get_job(&conn, job_id)?.ok_or_else(|| Error::Move(format!("no move job {job_id}")))
}
