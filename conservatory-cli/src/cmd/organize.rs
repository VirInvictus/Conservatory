//! `organize` and `shelf-genre-set`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, get_album, spawn_worker, track_render_rows};
use conservatory_core::mover::{MoveKind, MoveMode, journal, organize_ops};
use conservatory_core::{mover, resync_album_covers};
use serde_json::json;

use crate::args::Format;
use crate::format::{print_json, tsv_path};
use crate::{block_on, now_secs};

#[allow(clippy::too_many_arguments)]
pub(crate) fn organize(
    db: PathBuf,
    root: Option<PathBuf>,
    apply: bool,
    copy: bool,
    undo: Option<i64>,
    jobs: bool,
    cancel_job: Option<i64>,
    format: Format,
) -> Result<()> {
    block_on(run_organize(
        db, root, apply, copy, undo, jobs, cancel_job, format,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_organize(
    db: PathBuf,
    root: Option<PathBuf>,
    apply: bool,
    copy: bool,
    undo: Option<i64>,
    jobs: bool,
    cancel_job: Option<i64>,
    format: Format,
) -> Result<()> {
    let worker = if !jobs && (apply || undo.is_some() || cancel_job.is_some()) {
        Some(spawn_worker(db.clone()).context("spawning worker")?)
    } else {
        None
    };
    let pool = ReadPool::new(db, 3).context("opening read pool")?;

    if jobs {
        let summaries = {
            let conn = pool.open().context("opening pool connection")?;
            journal::list_jobs(&conn).context("listing move jobs")?
        };
        match format {
            Format::Json => {
                let rows = summaries.iter().map(|s| {
                    json!({
                        "id": s.job.id,
                        "kind": s.job.kind.to_string(),
                        "mode": s.job.mode.to_string(),
                        "state": s.job.state.as_str(),
                        "ops_done": s.ops_done,
                        "ops_total": s.ops_total,
                        "created_at": s.job.created_at,
                    })
                });
                print_json(&rows.collect());
            }
            Format::Tsv => {
                for s in &summaries {
                    println!(
                        "{}\t{}\t{}\t{}\t{}/{}\t{}",
                        s.job.id,
                        s.job.kind,
                        s.job.mode,
                        s.job.state.as_str(),
                        s.ops_done,
                        s.ops_total,
                        s.job.created_at
                    );
                }
            }
            Format::Human => {
                if summaries.is_empty() {
                    println!("no move jobs");
                }
                for s in &summaries {
                    println!(
                        "job {}: {} ({}), {}; {}/{} operation(s) applied",
                        s.job.id,
                        s.job.kind,
                        s.job.mode,
                        s.job.state.as_str(),
                        s.ops_done,
                        s.ops_total
                    );
                }
            }
        }
        return Ok(());
    }

    if let (Some(job_id), Some(worker)) = (cancel_job, &worker) {
        mover::cancel(worker, &pool, job_id)
            .await
            .with_context(|| format!("cancelling job {job_id}"))?;
        match format {
            Format::Json => print_json(&json!({ "cancelled": job_id })),
            Format::Tsv => println!("cancelled\n{job_id}"),
            Format::Human => println!(
                "cancelled job {job_id} (marked failed; recovery will no longer retry it; \
                 `organize --undo {job_id}` can still revert its applied operations)"
            ),
        }
        worker.shutdown_ack().await.context("shutdown ack")?;
        return Ok(());
    }

    let root = root.context("a library root is required")?;
    let Some(worker) = worker else {
        let conn = pool.open().context("opening pool connection")?;
        let jobs = journal::in_progress_jobs(&conn).context("checking interrupted jobs")?;
        if !jobs.is_empty() {
            eprintln!(
                "warning: {} interrupted job(s); apply will recover them before planning",
                jobs.len()
            );
        }
        let ops = organize_ops(
            &track_render_rows(&conn).context("reading track render rows")?,
            &root,
            None,
        );
        let preview = mover::plan(ops);
        match format {
            Format::Json => print_json(&json!({
                "to_move": preview.ops.len(),
                "in_place": preview.skipped,
                "conflicts": preview.conflicts.len(),
            })),
            Format::Tsv => {
                for op in &preview.ops {
                    println!("{}\t{}", tsv_path(&op.src), tsv_path(&op.dst));
                }
            }
            Format::Human => {
                for op in &preview.ops {
                    println!("{}  ->  {}", op.src.display(), op.dst.display());
                }
                println!(
                    "\n{} to move, {} already in place, {} conflict(s)",
                    preview.ops.len(),
                    preview.skipped,
                    preview.conflicts.len()
                );
                for conflict in &preview.conflicts {
                    println!("  conflict: {conflict:?}");
                }
                println!("(dry-run; pass --apply to execute)");
            }
        }
        return Ok(());
    };

    let recovered = mover::recover(&worker, &pool).await.context("recovery (a stuck job? `organize --jobs` lists it, `organize --cancel-job <ID>` clears it)")?;
    if recovered > 0 && undo.is_none() {
        eprintln!("recovered {recovered} interrupted job(s)");
    }

    if let Some(job_id) = undo {
        // Files undo refuses to touch do not stop the rest, so the reverted
        // albums still need their covers before the error is reported.
        let held = match mover::undo(&worker, &pool, job_id).await {
            Err(e @ conservatory_core::errors::Error::UndoHeld(_)) => Some(e),
            other => {
                other.with_context(|| format!("undoing job {job_id}"))?;
                None
            }
        };
        // Covers are not journaled (Phase 5d, idempotent), so undo must resync
        // them back like apply does; otherwise the reverted album folder loses
        // its cover and cover_path goes stale.
        let covers = resync_album_covers(&worker, &pool, &root)
            .await
            .context("resyncing covers")?;
        if let Some(e) = held {
            worker.shutdown_ack().await.context("shutdown ack")?;
            return Err(e).with_context(|| format!("undoing job {job_id}"));
        }
        match format {
            Format::Json => print_json(&json!({ "undid": job_id, "covers": covers })),
            Format::Tsv => println!("undid\tcovers\n{job_id}\t{covers}"),
            Format::Human => println!(
                "undid job {job_id}{}",
                if covers > 0 {
                    format!(" ({covers} cover(s) moved)")
                } else {
                    String::new()
                }
            ),
        }
        worker.shutdown_ack().await.context("shutdown ack")?;
        return Ok(());
    }

    // Build the operations: src = current managed path, dst = re-rendered target
    // (the shared core builder, so the render mapping lives in one place).
    let ops = {
        let conn = pool.open().context("opening pool connection")?;
        organize_ops(
            &track_render_rows(&conn).context("reading track render rows")?,
            &root,
            None,
        )
    };

    let mode = if copy { MoveMode::Copy } else { MoveMode::Move };
    // Report what actually moves, not the size of the library: plan()
    // splits the ops into real moves and already-in-place tracks, and
    // apply journals only the real ones (found by the 2026-09-11
    // functional pass: a no-op organize reported "N track(s) organized"
    // for every track in the library).
    let count = mover::plan(ops.clone()).ops.len();
    let job_id = mover::apply(
        &worker,
        &pool,
        MoveKind::Organize,
        mode,
        &root,
        now_secs(),
        ops,
    )
    .await
    .context("applying move job")?;
    // Covers follow their albums after the move (Phase 5d, idempotent).
    let covers = resync_album_covers(&worker, &pool, &root)
        .await
        .context("resyncing covers")?;
    match format {
        Format::Json => {
            print_json(&json!({ "job_id": job_id, "tracks": count, "covers": covers }));
        }
        Format::Tsv => println!("job_id\ttracks\tcovers\n{job_id}\t{count}\t{covers}"),
        Format::Human => println!(
            "applied job {job_id}: {count} track(s) organized under {}{}",
            root.display(),
            if covers > 0 {
                format!(" ({covers} cover(s) moved)")
            } else {
                String::new()
            }
        ),
    }

    worker.shutdown_ack().await.context("shutdown ack")?;
    Ok(())
}

pub(crate) fn shelf_genre_set(db: PathBuf, album_id: i64, value: String) -> Result<()> {
    block_on(run_shelf_genre_set(db, album_id, value))
}

async fn run_shelf_genre_set(db: PathBuf, album_id: i64, value: String) -> Result<()> {
    {
        let pool = ReadPool::new(db.clone(), 1).context("opening read pool")?;
        let conn = pool.open().context("opening pool connection")?;
        get_album(&conn, album_id)
            .context("looking up album")?
            .with_context(|| format!("no album with id {album_id}"))?;
    }
    let worker = spawn_worker(db).context("spawning worker")?;
    worker
        .set_album_shelf_genre(album_id, value.clone())
        .await
        .with_context(|| format!("setting shelf genre for album {album_id}"))?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("album {album_id} shelf genre set to {value:?}; run `organize` to move it");
    Ok(())
}
