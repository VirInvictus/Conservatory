//! `update`: reconcile the database with tags edited outside Conservatory.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, spawn_worker, track_render_rows};
use conservatory_core::mover::{MoveKind, MoveMode, MoveOp, organize_ops};
use conservatory_core::rescan::{self, FileChange, RescanPlan};
use conservatory_core::{mover, resync_album_covers};
use serde_json::{Value, json};

use crate::args::Format;
use crate::format::{print_json, tsv, tsv_path};
use crate::now_secs;
use crate::select::resolve_selector;

pub(crate) async fn run_update(
    db: PathBuf,
    query: String,
    root: PathBuf,
    apply: bool,
    force: bool,
    organize: bool,
    format: Format,
) -> Result<()> {
    // Only `--apply` opens the database for writing.
    let worker = apply
        .then(|| spawn_worker(db.clone()))
        .transpose()
        .context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    if let Some(worker) = &worker {
        mover::recover(worker, &pool).await.context("recovery (a stuck job? `organize --jobs` lists it, `organize --cancel-job <ID>` clears it)")?;
    }
    let ids: Vec<i64> = resolve_selector(&pool, &query)?.into_iter().collect();
    let plan = {
        let conn = pool.open().context("opening pool connection")?;
        rescan::plan(&conn, &root, &ids, force).context("comparing files")?
    };

    // Work out the moves before writing anything, so a blocked move leaves the
    // database as it was.
    let mut moves = Vec::new();
    let mut conflicts = Vec::new();
    if organize {
        let conn = pool.open().context("opening pool connection")?;
        let mut rows = track_render_rows(&conn).context("reading render rows")?;
        let affected = plan.affected_tracks(&rows);
        rows.retain(|r| affected.contains(&r.track_id));
        plan.project(&mut rows);
        let preview = mover::plan(organize_ops(&rows, &root, None));
        moves = preview.ops;
        conflicts = preview.conflicts;
    }
    print_plan(&plan, organize, &moves, format);
    for conflict in &conflicts {
        eprintln!("conflict: {conflict:?}");
    }

    let mut job = None;
    if let Some(worker) = worker {
        anyhow::ensure!(
            conflicts.is_empty(),
            "{} file(s) cannot be moved; nothing was changed",
            conflicts.len()
        );
        worker.apply_rescan(&plan).await.context("updating")?;
        if !moves.is_empty() {
            let id = mover::apply(
                &worker,
                &pool,
                MoveKind::Organize,
                MoveMode::Move,
                &root,
                now_secs(),
                moves,
            )
            .await
            .context("applying move job")?;
            resync_album_covers(&worker, &pool, &root)
                .await
                .context("resyncing covers")?;
            job = Some(id);
        }
        worker.shutdown_ack().await.context("shutdown ack")?;
    }

    summarize(&plan, apply, format);
    if let Some(id) = job {
        say(format, &format!("moved files in job {id}"));
    }
    anyhow::ensure!(
        !apply || plan.unreadable.is_empty(),
        "{} file(s) could not be read",
        plan.unreadable.len()
    );
    Ok(())
}

fn print_plan(plan: &RescanPlan, organize: bool, moves: &[MoveOp], format: Format) {
    match format {
        Format::Json => {
            let files = |list: &[FileChange]| -> Value {
                list.iter()
                    .map(|c| {
                        let changes: Vec<Value> = c
                            .changes
                            .iter()
                            .map(|f| json!({ "field": f.field, "old": f.old, "new": f.new }))
                            .collect();
                        json!({ "track_id": c.track_id, "path": c.file_path, "changes": changes })
                    })
                    .collect()
            };
            let unreadable: Vec<Value> = plan
                .unreadable
                .iter()
                .map(|(path, error)| json!({ "path": path, "error": error }))
                .collect();
            let mut out = json!({
                "unchanged": plan.unchanged,
                "in_sync": plan.in_sync,
                "changed": files(&plan.changed),
                "held": files(&plan.held),
                "missing": plan.missing,
                "unreadable": unreadable,
            });
            if organize {
                out["moves"] = moves
                    .iter()
                    .map(|op| json!({ "from": op.src, "to": op.dst }))
                    .collect();
            }
            print_json(&out);
        }
        Format::Tsv => {
            println!("status\tpath\tfield\told\tnew");
            for (status, list) in [("changed", &plan.changed), ("held", &plan.held)] {
                for c in list {
                    for f in &c.changes {
                        println!(
                            "{status}\t{}\t{}\t{}\t{}",
                            tsv(&c.file_path),
                            f.field,
                            tsv(&f.old),
                            tsv(&f.new)
                        );
                    }
                }
            }
            for path in &plan.missing {
                println!("missing\t{}\t\t\t", tsv(path));
            }
            for (path, error) in &plan.unreadable {
                println!("unreadable\t{}\t\t\t{}", tsv(path), tsv(error));
            }
            for op in moves {
                println!("move\t{}\t\t\t{}", tsv_path(&op.src), tsv_path(&op.dst));
            }
        }
        Format::Human => {
            for (list, note) in [
                (&plan.changed, ""),
                (&plan.held, "  (held: no earlier state recorded)"),
            ] {
                for c in list {
                    println!("{}{note}", c.file_path);
                    for f in &c.changes {
                        println!("    {}: {:?} -> {:?}", f.field, f.old, f.new);
                    }
                }
            }
            for path in &plan.missing {
                println!("missing: {path}");
            }
            for (path, error) in &plan.unreadable {
                println!("unreadable: {path}: {error}");
            }
            for op in moves {
                println!("move: {}  ->  {}", op.src.display(), op.dst.display());
            }
        }
    }
}

fn summarize(plan: &RescanPlan, apply: bool, format: Format) {
    let verb = if apply { "updated" } else { "would update" };
    say(
        format,
        &format!(
            "{verb} {} file(s); {} unchanged, {} in sync, {} held, {} missing, {} unreadable{}",
            plan.changed.len(),
            plan.unchanged,
            plan.in_sync,
            plan.held.len(),
            plan.missing.len(),
            plan.unreadable.len(),
            if apply {
                ""
            } else {
                " (dry-run; pass --apply to write)"
            }
        ),
    );
    if !plan.held.is_empty() {
        say(
            format,
            "held files have no recorded state, so either side may be newer: \
             --force takes the file's tags, embed-tags writes the database's",
        );
    }
}

/// A sentence for people, kept off machine output.
fn say(format: Format, text: &str) {
    match format {
        Format::Human => println!("{text}"),
        Format::Tsv | Format::Json => eprintln!("{text}"),
    }
}
