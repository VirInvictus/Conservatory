//! `apestrip` and its undo.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{ApeStripRow, ReadPool, ape_strips, audit_track_rows, spawn_worker};
use conservatory_core::{
    StripPlan, commit_strip, locate_ape, plan_strip, restore_bytes, write_atomic_plain,
};

use crate::args::Format;
use crate::cmd::refresh_move_identity;

pub(crate) async fn run_apestrip(
    db: PathBuf,
    root: PathBuf,
    apply: bool,
    undo: bool,
    format: Format,
) -> Result<()> {
    if undo {
        return run_apestrip_undo(db, root).await;
    }

    // Candidate MP3s from the DB.
    let candidates: Vec<String> = {
        let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
        let conn = pool.open().context("opening pool connection")?;
        audit_track_rows(&conn)
            .context("reading track rows")?
            .into_iter()
            .filter(|r| {
                r.format
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case("mp3"))
            })
            .map(|r| r.file_path)
            .collect()
    };

    // Plan: which files carry a strippable stray APE.
    let mut planned: Vec<(String, StripPlan)> = Vec::new();
    for fp in &candidates {
        match plan_strip(&root.join(fp)) {
            Ok(Some(plan)) => planned.push((fp.clone(), plan)),
            Ok(None) => {}
            Err(e) => eprintln!("skip {fp}: {e}"),
        }
    }

    if !apply {
        for (fp, plan) in &planned {
            match format {
                Format::Tsv => println!("{fp}\t{}\t{}", plan.item_count, plan.ape_bytes.len()),
                _ => println!(
                    "{fp}  ({} item(s), {} bytes)",
                    plan.item_count,
                    plan.ape_bytes.len()
                ),
            }
        }
        println!(
            "{} file(s) carry a stray APE; pass --apply to strip (dry-run)",
            planned.len()
        );
        return Ok(());
    }

    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let worker = spawn_worker(db).context("spawning worker")?;
    let now = Utc::now().timestamp();
    let mut stripped = 0usize;
    let mut failed = 0usize;
    for (fp, plan) in &planned {
        // Record the undo row FIRST so the excised bytes are journaled before
        // the file is touched (crash-safe ordering).
        let row = ApeStripRow {
            file_path: fp.clone(),
            ape_bytes: plan.ape_bytes.clone(),
            tag_start: plan.tag_start as i64,
            orig_size: plan.orig_size as i64,
            orig_mtime: plan.orig_mtime,
            stripped_at: now,
        };
        if let Err(e) = worker.record_ape_strip(row).await {
            eprintln!("skip {fp}: could not record undo: {e}");
            failed += 1;
            continue;
        }
        match commit_strip(&root.join(fp), &plan.stripped) {
            Ok(()) => {
                refresh_move_identity(&worker, &pool, &root.join(fp)).await;
                println!("stripped {fp}");
                stripped += 1;
            }
            Err(e) => {
                // The strip did not happen; drop the now-stale undo row.
                eprintln!("FAILED {fp}: {e}");
                let _ = worker.delete_ape_strip(fp.clone()).await;
                failed += 1;
            }
        }
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("{stripped} stripped, {failed} failed");
    Ok(())
}

async fn run_apestrip_undo(db: PathBuf, root: PathBuf) -> Result<()> {
    let rows = {
        let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
        let conn = pool.open().context("opening pool connection")?;
        ape_strips(&conn).context("reading ape_strips")?
    };
    if rows.is_empty() {
        println!("nothing to undo");
        return Ok(());
    }

    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let worker = spawn_worker(db).context("spawning worker")?;
    let mut restored = 0usize;
    let mut skipped = 0usize;
    for row in &rows {
        let abs = root.join(&row.file_path);
        let cur = match std::fs::read(&abs) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("skip {}: {e}", row.file_path);
                skipped += 1;
                continue;
            }
        };
        let tag_start = row.tag_start as usize;
        let orig_size = row.orig_size as usize;
        let expected_stripped = orig_size.saturating_sub(row.ape_bytes.len());

        // Already consistent: the file still carries the recorded APE (a crash
        // before the strip, or it never ran). Just clear the stale row.
        if cur.len() == orig_size && locate_ape(&cur).is_some_and(|s| s.tag_start == tag_start) {
            let _ = worker.delete_ape_strip(row.file_path.clone()).await;
            skipped += 1;
            continue;
        }
        // Staleness guard: only restore a file still in the exact stripped state.
        if cur.len() != expected_stripped {
            eprintln!("skip {} (changed since strip)", row.file_path);
            skipped += 1;
            continue;
        }
        let Some(restored_bytes) = restore_bytes(&cur, &row.ape_bytes, tag_start) else {
            eprintln!("skip {} (offset out of range)", row.file_path);
            skipped += 1;
            continue;
        };
        match write_atomic_plain(&abs, &restored_bytes) {
            Ok(()) => {
                let _ = worker.delete_ape_strip(row.file_path.clone()).await;
                refresh_move_identity(&worker, &pool, &abs).await;
                println!("restored {}", row.file_path);
                restored += 1;
            }
            Err(e) => {
                eprintln!("FAILED {}: {e}", row.file_path);
                skipped += 1;
            }
        }
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("{restored} restored, {skipped} skipped");
    Ok(())
}
