//! `apestrip` and its undo.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{ApeStripRow, ReadPool, ape_strips, audit_track_rows, spawn_worker};
use conservatory_core::{
    StripPlan, commit_strip, locate_ape, plan_strip, restore_bytes, write_atomic_plain,
};
use serde_json::json;

use crate::args::Format;
use crate::cmd::{after_own_write, is_recorded};
use crate::format::{print_json, tsv};

pub(crate) async fn run_apestrip(
    db: PathBuf,
    root: PathBuf,
    apply: bool,
    undo: bool,
    format: Format,
) -> Result<()> {
    if undo {
        return run_apestrip_undo(db, root, format).await;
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
    let mut unreadable = 0usize;
    for fp in &candidates {
        match plan_strip(&root.join(fp)) {
            Ok(Some(plan)) => planned.push((fp.clone(), plan)),
            Ok(None) => {}
            Err(e) => {
                eprintln!("skip {fp}: {e}");
                unreadable += 1;
            }
        }
    }

    if !apply {
        match format {
            Format::Json => {
                let rows = planned.iter().map(|(fp, plan)| {
                    json!({
                        "path": fp,
                        "items": plan.item_count,
                        "bytes": plan.ape_bytes.len(),
                    })
                });
                print_json(&rows.collect());
            }
            Format::Tsv => {
                for (fp, plan) in &planned {
                    println!("{}\t{}\t{}", tsv(fp), plan.item_count, plan.ape_bytes.len());
                }
            }
            Format::Human => {
                for (fp, plan) in &planned {
                    println!(
                        "{fp}  ({} item(s), {} bytes)",
                        plan.item_count,
                        plan.ape_bytes.len()
                    );
                }
            }
        }
        summary(
            format,
            &format!(
                "{} file(s) carry a stray APE; pass --apply to strip (dry-run)",
                planned.len()
            ),
        );
        return Ok(());
    }

    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let worker = spawn_worker(db).context("spawning worker")?;
    let now = Utc::now().timestamp();
    let mut results = Vec::new();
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
            results.push((fp.as_str(), "failed"));
            continue;
        }
        let recorded = is_recorded(&pool, &root, fp);
        match commit_strip(&root.join(fp), &plan.stripped) {
            Ok(()) => {
                after_own_write(&worker, &pool, &root, fp, recorded).await;
                results.push((fp.as_str(), "stripped"));
            }
            Err(e) => {
                // The strip did not happen; drop the now-stale undo row.
                eprintln!("FAILED {fp}: {e}");
                let _ = worker.delete_ape_strip(fp.clone()).await;
                results.push((fp.as_str(), "failed"));
            }
        }
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    print_results(&results, format);
    let stripped = count(&results, "stripped");
    let failed = count(&results, "failed") + unreadable;
    summary(format, &format!("{stripped} stripped, {failed} failed"));
    anyhow::ensure!(failed == 0, "{failed} file(s) could not be stripped");
    Ok(())
}

async fn run_apestrip_undo(db: PathBuf, root: PathBuf, format: Format) -> Result<()> {
    let rows = {
        let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
        let conn = pool.open().context("opening pool connection")?;
        ape_strips(&conn).context("reading ape_strips")?
    };
    if rows.is_empty() {
        print_results(&[], format);
        summary(format, "nothing to undo");
        return Ok(());
    }

    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let worker = spawn_worker(db).context("spawning worker")?;
    let mut results = Vec::new();
    for row in &rows {
        let abs = root.join(&row.file_path);
        let cur = match std::fs::read(&abs) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("FAILED {}: {e}", row.file_path);
                results.push((row.file_path.as_str(), "failed"));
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
            results.push((row.file_path.as_str(), "skipped"));
            continue;
        }
        // Staleness guard: only restore a file still in the exact stripped state.
        if cur.len() != expected_stripped {
            eprintln!("skip {} (changed since strip)", row.file_path);
            results.push((row.file_path.as_str(), "skipped"));
            continue;
        }
        let Some(restored_bytes) = restore_bytes(&cur, &row.ape_bytes, tag_start) else {
            eprintln!("skip {} (offset out of range)", row.file_path);
            results.push((row.file_path.as_str(), "skipped"));
            continue;
        };
        let recorded = is_recorded(&pool, &root, &row.file_path);
        match write_atomic_plain(&abs, &restored_bytes) {
            Ok(()) => {
                let _ = worker.delete_ape_strip(row.file_path.clone()).await;
                after_own_write(&worker, &pool, &root, &row.file_path, recorded).await;
                results.push((row.file_path.as_str(), "restored"));
            }
            Err(e) => {
                eprintln!("FAILED {}: {e}", row.file_path);
                results.push((row.file_path.as_str(), "failed"));
            }
        }
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    print_results(&results, format);
    let failed = count(&results, "failed");
    summary(
        format,
        &format!(
            "{} restored, {} skipped, {failed} failed",
            count(&results, "restored"),
            count(&results, "skipped"),
        ),
    );
    anyhow::ensure!(failed == 0, "{failed} file(s) could not be restored");
    Ok(())
}

fn count(results: &[(&str, &str)], outcome: &str) -> usize {
    results.iter().filter(|(_, o)| *o == outcome).count()
}

/// One line or object per file: what happened to it.
fn print_results(results: &[(&str, &str)], format: Format) {
    match format {
        Format::Json => {
            let rows = results
                .iter()
                .map(|(path, result)| json!({ "path": path, "result": result }));
            print_json(&rows.collect());
        }
        Format::Tsv => {
            for (path, result) in results {
                println!("{result}\t{}", tsv(path));
            }
        }
        Format::Human => {
            for (path, result) in results {
                println!("{result} {path}");
            }
        }
    }
}

/// The closing sentence, kept out of the machine formats.
fn summary(format: Format, text: &str) {
    match format {
        Format::Human => println!("{text}"),
        Format::Tsv | Format::Json => eprintln!("{text}"),
    }
}
