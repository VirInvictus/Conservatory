//! Verbs that decode audio: `replaygain scan`, `waveform`, and `verify`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{ReadPool, read_verify_results, spawn_worker, track_render_rows};
use conservatory_core::{
    Evidence, FileReport, Outcome, VerifyOptions, VerifyVerdict, envelope_for, ffmpeg_available,
    replaygain_from_file, rsgain_available, scan_album_files, verify_selection,
};
use serde_json::json;

use crate::cmd::{after_own_write, is_recorded};
use crate::format::{print_json, tsv};
use crate::select::resolve_selector;

pub(crate) async fn run_replaygain_scan(
    db: PathBuf,
    query: String,
    root: PathBuf,
    apply: bool,
    target_lufs: f64,
) -> Result<()> {
    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let ids = resolve_selector(&pool, &query)?;
    if ids.is_empty() {
        println!("no tracks match {query:?}");
        return Ok(());
    }

    // Group the matched tracks by album (rsgain computes album gain per set).
    let rows = {
        let conn = pool.open().context("opening pool connection")?;
        track_render_rows(&conn).context("reading render rows")?
    };
    let mut by_album: std::collections::BTreeMap<Option<i64>, Vec<(i64, String)>> =
        std::collections::BTreeMap::new();
    for r in &rows {
        if ids.contains(&r.track_id) {
            by_album
                .entry(r.album_id)
                .or_default()
                .push((r.track_id, r.file_path.clone()));
        }
    }

    if !apply {
        let albums = by_album.len();
        let tracks: usize = by_album.values().map(Vec::len).sum();
        for group in by_album.values() {
            let folder = group
                .first()
                .and_then(|(_, fp)| root.join(fp).parent().map(|p| p.display().to_string()))
                .unwrap_or_default();
            println!("{}\t{} track(s)", folder, group.len());
        }
        println!("{albums} album(s) / {tracks} track(s) would be scanned (dry-run; pass --apply)");
        return Ok(());
    }

    if !rsgain_available() {
        anyhow::bail!("rsgain not found on PATH; install it to scan ReplayGain");
    }
    let worker = spawn_worker(db).context("spawning worker")?;
    let mut scanned = 0usize;
    for group in by_album.values() {
        let files: Vec<PathBuf> = group.iter().map(|(_, fp)| root.join(fp)).collect();
        let recorded: Vec<bool> = group
            .iter()
            .map(|(_, fp)| is_recorded(&pool, &root, fp))
            .collect();
        scan_album_files(&files, target_lufs).context("running rsgain")?;
        for ((track_id, fp), recorded) in group.iter().zip(recorded) {
            let path = root.join(fp);
            after_own_write(&worker, &pool, &root, fp, recorded).await;
            let (track_gain, album_gain) = replaygain_from_file(&path)?;
            worker
                .set_track_replaygain(*track_id, track_gain, album_gain)
                .await
                .context("writing replaygain to the DB")?;
            scanned += 1;
        }
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!(
        "scanned {scanned} track(s) across {} album(s)",
        by_album.len()
    );
    Ok(())
}

/// Render an envelope's peaks as a fixed-width ASCII block sparkline, so the
/// terminal shows the waveform's shape at a glance.
fn sparkline(peak: &[f32], width: usize) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if peak.is_empty() {
        return String::new();
    }
    (0..width)
        .map(|col| {
            // Average the peaks falling in this column's span (downsample).
            let lo = col * peak.len() / width;
            let hi = ((col + 1) * peak.len() / width).max(lo + 1).min(peak.len());
            let v = peak[lo..hi].iter().copied().sum::<f32>() / (hi - lo) as f32;
            BLOCKS[((v * 7.0).round() as usize).min(7)]
        })
        .collect()
}

pub(crate) async fn run_waveform(
    db: PathBuf,
    query: String,
    root: PathBuf,
    buckets: usize,
    json: bool,
) -> Result<()> {
    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let ids = resolve_selector(&pool, &query)?;
    if ids.is_empty() {
        eprintln!("no tracks match {query:?}");
        if json {
            print_json(&json!([]));
        }
        return Ok(());
    }
    if !ffmpeg_available() {
        anyhow::bail!("ffmpeg not found on PATH; install it to compute waveforms");
    }

    // Matched tracks by relative path, sorted by id for deterministic output.
    let mut selected: Vec<(i64, String)> = {
        let conn = pool.open().context("opening pool connection")?;
        track_render_rows(&conn)
            .context("reading render rows")?
            .into_iter()
            .filter(|r| ids.contains(&r.track_id))
            .map(|r| (r.track_id, r.file_path))
            .collect()
    };
    selected.sort_by_key(|(id, _)| *id);

    // Four decimals are plenty for a drawn waveform.
    let round = |v: &[f32]| -> Vec<f64> {
        v.iter()
            .map(|x| (f64::from(*x) * 1e4).round() / 1e4)
            .collect()
    };
    let mut rows = Vec::new();
    for (track_id, rel) in &selected {
        let abs = root.join(rel);
        let env = match envelope_for(&abs, buckets) {
            Ok(env) => env,
            Err(e) => {
                eprintln!("warning: {rel}: {e}");
                continue;
            }
        };
        if json {
            rows.push(json!({
                "track_id": track_id,
                "path": rel,
                "buckets": env.buckets,
                "peak": round(&env.peak),
                "rms": round(&env.rms),
            }));
        } else {
            println!(
                "{track_id}\t{}\t{}\t{}",
                tsv(rel),
                env.buckets,
                sparkline(&env.peak, 72)
            );
        }
    }
    if json {
        print_json(&rows.into());
    }
    Ok(())
}

pub(crate) async fn run_verify(
    db: PathBuf,
    query: String,
    root: PathBuf,
    verbose: bool,
    opts: VerifyOptions,
    manifest: Option<PathBuf>,
) -> Result<()> {
    if let Some(path) = &manifest
        && path.exists()
    {
        anyhow::bail!("{} already exists", path.display());
    }
    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let ids = resolve_selector(&pool, &query)?;
    if ids.is_empty() && manifest.is_none() {
        println!("no tracks match {query:?}");
        return Ok(());
    }

    // The matched tracks' relative paths + format (format picks flac vs ffmpeg).
    let (selected, stored) = {
        let conn = pool.open().context("opening pool connection")?;
        let selected: Vec<(String, Option<String>)> = track_render_rows(&conn)
            .context("reading render rows")?
            .into_iter()
            .filter(|r| ids.contains(&r.track_id))
            .map(|r| (r.file_path, r.format))
            .collect();
        let paths: Vec<String> = selected.iter().map(|(p, _)| p.clone()).collect();
        let stored = read_verify_results(&conn, &paths).context("reading verify cache")?;
        (selected, stored)
    };

    let now = Utc::now().timestamp();
    let mut report = verify_selection(&root, &selected, &stored, opts, now);

    let rows = std::mem::take(&mut report.rows);
    if !rows.is_empty() {
        let worker = spawn_worker(db).context("spawning worker")?;
        worker
            .upsert_verify_results(rows)
            .await
            .context("writing verify results")?;
        worker.shutdown_ack().await.context("shutdown ack")?;
    }

    if let Some(path) = &manifest {
        use std::io::Write;
        let mut file = std::fs::File::create_new(path)
            .with_context(|| format!("creating {}", path.display()))?;
        writeln!(file, "{:#}", report.manifest(&query, now))
            .with_context(|| format!("writing {}", path.display()))?;
        file.sync_all()?;
    }

    if verbose {
        let mut flagged: Vec<_> = report
            .files
            .iter()
            .filter(|f| matches!(f.outcome, Outcome::Checked(v) if v != VerifyVerdict::Ok))
            .collect();
        flagged.sort_by(|a, b| {
            let tier = |f: &FileReport| std::cmp::Reverse(f.outcome.as_str());
            (tier(a), &a.path).cmp(&(tier(b), &b.path))
        });
        for f in flagged {
            let tier = f.outcome.as_str().to_uppercase();
            match &f.detail {
                Some(d) => println!("{tier}\t{}\t{d}", f.path),
                None => println!("{tier}\t{}", f.path),
            }
        }
    }
    for f in &report.files {
        if matches!(f.outcome, Outcome::Checked(_)) {
            continue;
        }
        let what = f.outcome.as_str().replace('_', " ");
        match &f.detail {
            Some(d) => eprintln!("warning: not verified ({what}): {}: {d}", f.path),
            None => eprintln!("warning: not verified ({what}): {}", f.path),
        }
    }

    let tier = |v| report.count(Outcome::Checked(v));
    let stored_evidence = report
        .files
        .iter()
        .filter(|f| matches!(f.evidence, Evidence::Cache | Evidence::Receipt))
        .count();
    println!(
        "verified {} file(s): {} ok, {} metadata, {} suspect, {} corrupt ({stored_evidence} {}, {} missing)",
        report.verified(),
        tier(VerifyVerdict::Ok),
        tier(VerifyVerdict::Metadata),
        tier(VerifyVerdict::Suspect),
        report.corrupt(),
        if opts.receipts {
            "by receipt"
        } else {
            "cached"
        },
        report.count(Outcome::Missing),
    );
    if !report.complete() {
        println!(
            "partial: {} of {} selected file(s) could not be checked",
            report.files.len() - report.verified(),
            report.files.len(),
        );
    }

    let code = match (report.corrupt(), report.complete()) {
        (0, true) => return Ok(()),
        (0, false) => 3,
        _ => 1,
    };
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}
