//! The read-only health reports: `duplicates`, `audit`, and `stats`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::{
    ReadPool, audit_album_rows, audit_track_rows, dedup_rows, library_counts, stats_genre_rows,
    stats_track_rows,
};
use conservatory_core::{
    AuditOptions, AuditReport, DedupOptions, DuplicateReport, LibraryStats, compute_stats,
    find_duplicates, format_size, run_audit,
};
use serde_json::json;

use crate::args::{AuditTier, DupeTier, Format};
use crate::format::{print_json, tsv};

/// Map the repeatable `--tier` flags to `DedupOptions` (empty = all tiers).
fn dedup_options(tiers: &[DupeTier]) -> DedupOptions {
    if tiers.is_empty() {
        return DedupOptions::default();
    }
    DedupOptions {
        exact: tiers.contains(&DupeTier::Exact),
        multiformat: tiers.contains(&DupeTier::Multiformat),
        similar: tiers.contains(&DupeTier::Similar),
        tracks: tiers.contains(&DupeTier::Tracks),
        ..DedupOptions::default()
    }
}

pub(crate) fn run_duplicates(db: PathBuf, tiers: Vec<DupeTier>, format: Format) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let rows = dedup_rows(&conn).context("reading dedup rows")?;
    let report = find_duplicates(&rows, &dedup_options(&tiers));

    match format {
        Format::Human => print_duplicates_human(&report),
        Format::Tsv => print_duplicates_tsv(&report),
        Format::Json => print_json(&json!({
            "exact_albums": report.exact_albums.len(),
            "multiformat": report.multiformat.len(),
            "similar_albums": report.similar_albums.len(),
            "track_dupes": report.track_dupes.len(),
        })),
    }
    Ok(())
}

fn print_duplicates_human(report: &DuplicateReport) {
    println!(
        "=== Exact-duplicate albums ({}) ===",
        report.exact_albums.len()
    );
    for d in &report.exact_albums {
        println!("{} / {}", d.artist, d.album);
        for f in &d.folders {
            println!("    {f}");
        }
    }
    println!(
        "\n=== Within-album multi-format ({}) ===",
        report.multiformat.len()
    );
    for d in &report.multiformat {
        let no = d
            .track_no
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into());
        println!("{}  (track {no}) {}", d.album_folder, d.title);
        for f in &d.files {
            println!("    {f}");
        }
    }
    println!(
        "\n=== Similar album names ({}) ===",
        report.similar_albums.len()
    );
    for d in &report.similar_albums {
        println!("{}  (ratio {:.2})", d.artist, d.ratio);
        println!("    {}  [{}]", d.a.title, d.a.folder);
        println!("    {}  [{}]", d.b.title, d.b.folder);
    }
    println!(
        "\n=== Same recording across albums ({}) ===",
        report.track_dupes.len()
    );
    for d in &report.track_dupes {
        println!("{} / {}", d.artist, d.title);
        for f in &d.files {
            println!("    {f}");
        }
    }

    let total = report.exact_albums.len()
        + report.multiformat.len()
        + report.similar_albums.len()
        + report.track_dupes.len();
    println!("\n{total} duplicate group(s) total");
}

fn print_duplicates_tsv(report: &DuplicateReport) {
    for d in &report.exact_albums {
        println!(
            "exact\t{}\t{}\t{}",
            tsv(&d.artist),
            tsv(&d.album),
            tsv(&d.folders.join(";"))
        );
    }
    for d in &report.multiformat {
        let no = d.track_no.map(|n| n.to_string()).unwrap_or_default();
        println!(
            "multiformat\t{}\t{no}\t{}\t{}",
            tsv(&d.album_folder),
            tsv(&d.title),
            tsv(&d.files.join(";"))
        );
    }
    for d in &report.similar_albums {
        println!(
            "similar\t{}\t{:.2}\t{}\t{}",
            tsv(&d.artist),
            d.ratio,
            tsv(&d.a.title),
            tsv(&d.b.title)
        );
    }
    for d in &report.track_dupes {
        println!(
            "track\t{}\t{}\t{}",
            tsv(&d.artist),
            tsv(&d.title),
            tsv(&d.files.join(";"))
        );
    }
}

/// Map the repeatable `--tier` flags to `AuditOptions` (empty = all tiers).
fn audit_options(tiers: &[AuditTier], bitrate_floor: u32, min_art_px: u32) -> AuditOptions {
    let all = tiers.is_empty();
    AuditOptions {
        tags: all || tiers.contains(&AuditTier::Tags),
        bitrate: all || tiers.contains(&AuditTier::Bitrate),
        replaygain: all || tiers.contains(&AuditTier::Replaygain),
        art: all || tiers.contains(&AuditTier::Art),
        artres: all || tiers.contains(&AuditTier::Artres),
        ape: all || tiers.contains(&AuditTier::Ape),
        bitrate_floor,
        min_art_px: (min_art_px, min_art_px),
    }
}

pub(crate) fn run_audit_verb(
    db: PathBuf,
    tiers: Vec<AuditTier>,
    root: Option<PathBuf>,
    bitrate_floor: u32,
    min_art_px: u32,
    format: Format,
) -> Result<()> {
    let opts = audit_options(&tiers, bitrate_floor, min_art_px);
    // The filesystem tiers degrade without a root; warn once so the absence of
    // findings is not mistaken for a clean library.
    if root.is_none() && (opts.artres || opts.replaygain || opts.art || opts.ape) {
        eprintln!(
            "note: without --root, cover files / art resolution / Opus R128 / stray APE are not checked"
        );
    }

    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let tracks = audit_track_rows(&conn).context("reading audit track rows")?;
    let albums = audit_album_rows(&conn).context("reading audit album rows")?;
    let report = run_audit(tracks, &albums, &opts, root.as_deref());

    match format {
        Format::Human => print_audit_human(&report, &opts),
        Format::Tsv => print_audit_tsv(&report),
        Format::Json => print_json(&json!({
            "missing_tags": report.missing_tags.len(),
            "low_bitrate": report.low_bitrate.len(),
            "replaygain": report.replaygain.len(),
            "missing_art": report.missing_art.len(),
            "low_res_art": report.low_res_art.len(),
            "stray_ape": report.stray_ape.len(),
        })),
    }
    Ok(())
}

fn print_audit_human(report: &AuditReport, opts: &AuditOptions) {
    // Only print a section for a tier that actually ran, so a skipped tier is
    // not mistaken for a clean one.
    if opts.tags {
        println!(
            "=== Missing critical tags ({}) ===",
            report.missing_tags.len()
        );
        for d in &report.missing_tags {
            println!("{}  [{}]", d.file_path, d.missing.labels().join(", "));
        }
    }
    if opts.bitrate {
        println!("\n=== Low bitrate ({}) ===", report.low_bitrate.len());
        for d in &report.low_bitrate {
            let br = d.bitrate.map(|b| format!("{b} kbps")).unwrap_or_default();
            println!("{}  {br}", d.file_path);
        }
    }
    if opts.replaygain {
        println!(
            "\n=== ReplayGain coverage ({}) ===",
            report.replaygain.len()
        );
        for d in &report.replaygain {
            println!("{} / {}  [{}]", d.artist, d.title, d.bucket.as_str());
        }
    }
    if opts.art {
        println!("\n=== Missing cover art ({}) ===", report.missing_art.len());
        for d in &report.missing_art {
            println!("{} / {}  [{}]", d.artist, d.title, d.folder_path);
        }
    }
    if opts.artres {
        println!(
            "\n=== Low-resolution cover art ({}) ===",
            report.low_res_art.len()
        );
        for d in &report.low_res_art {
            println!("{} / {}  ({}x{})", d.artist, d.title, d.width, d.height);
        }
    }
    if opts.ape {
        println!("\n=== Stray APEv2 tags ({}) ===", report.stray_ape.len());
        for d in &report.stray_ape {
            println!("{}", d.file_path);
        }
    }

    let total = report.missing_tags.len()
        + report.low_bitrate.len()
        + report.replaygain.len()
        + report.missing_art.len()
        + report.low_res_art.len()
        + report.stray_ape.len();
    println!("\n{total} finding(s) total");
}

fn print_audit_tsv(report: &AuditReport) {
    for d in &report.missing_tags {
        println!(
            "tags\t{}\t{}",
            tsv(&d.file_path),
            d.missing.labels().join(",")
        );
    }
    for d in &report.low_bitrate {
        let br = d.bitrate.map(|b| b.to_string()).unwrap_or_default();
        println!(
            "bitrate\t{}\t{}\t{br}",
            tsv(&d.file_path),
            d.format.as_deref().unwrap_or("")
        );
    }
    for d in &report.replaygain {
        println!(
            "replaygain\t{}\t{}\t{}",
            tsv(&d.artist),
            tsv(&d.title),
            d.bucket.as_str()
        );
    }
    for d in &report.missing_art {
        println!(
            "art\t{}\t{}\t{}",
            tsv(&d.artist),
            tsv(&d.title),
            tsv(&d.folder_path)
        );
    }
    for d in &report.low_res_art {
        println!(
            "artres\t{}\t{}\t{}x{}",
            tsv(&d.artist),
            tsv(&d.title),
            d.width,
            d.height
        );
    }
    for d in &report.stray_ape {
        println!("ape\t{}", tsv(&d.file_path));
    }
}

pub(crate) fn run_stats_verb(
    db: PathBuf,
    root: Option<PathBuf>,
    top: usize,
    format: Format,
) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let tracks = stats_track_rows(&conn).context("reading stats track rows")?;
    let genre_rows = stats_genre_rows(&conn).context("reading stats genre rows")?;
    let counts = library_counts(&conn).context("reading library counts")?;
    let stats = compute_stats(&tracks, &genre_rows, counts, root.as_deref());

    match format {
        Format::Human => print_stats_human(&stats, top, root.is_some()),
        Format::Tsv => print_stats_tsv(&stats, top),
        Format::Json => print_stats_json(&stats),
    }
    Ok(())
}

const RATING_LABELS: [&str; 5] = ["★☆☆☆☆", "★★☆☆☆", "★★★☆☆", "★★★★☆", "★★★★★"];

fn print_stats_human(s: &LibraryStats, top: usize, has_root: bool) {
    let size = s
        .total_size_bytes
        .map(format_size)
        .unwrap_or_else(|| "n/a (pass --root)".to_string());
    let hours = (s.total_duration_secs / 3600.0) as u64;
    let mins = ((s.total_duration_secs % 3600.0) / 60.0) as u64;
    let pct_tagged = if s.total_tracks > 0 {
        s.fully_tagged as f64 / s.total_tracks as f64 * 100.0
    } else {
        0.0
    };

    println!("LIBRARY STATISTICS");
    println!("==================");
    println!("\nOVERVIEW");
    println!("  Total tracks:   {}", s.total_tracks);
    println!("  Total size:     {size}");
    if s.total_duration_secs > 0.0 {
        println!("  Total duration: {hours}h {mins}m");
    }
    println!("  Artists:        {}", s.total_artists);
    println!("  Albums:         {}", s.total_albums);
    println!(
        "  Fully tagged:   {}/{} ({:.0}%)",
        s.fully_tagged, s.total_tracks, pct_tagged
    );

    println!("\nFORMAT BREAKDOWN");
    for f in &s.formats {
        let pct = if s.total_tracks > 0 {
            f.count as f64 / s.total_tracks as f64 * 100.0
        } else {
            0.0
        };
        let size = f
            .size_bytes
            .map(format_size)
            .unwrap_or_else(|| "n/a".to_string());
        println!(
            "  {:<8} {:>6} files  ({:>5.1}%)  {:>10}",
            f.format, f.count, pct, size
        );
    }

    if let Some(b) = &s.bitrate {
        println!("\nBITRATE");
        println!("  Average: {:.0} kbps", b.avg);
        println!("  Range:   {}–{} kbps", b.min, b.max);
        if b.below_floor > 0 {
            println!("  Below 192 kbps: {} files", b.below_floor);
        }
    }

    println!(
        "\nRATINGS ({} rated, {} unrated)",
        s.ratings.rated(),
        s.ratings.unrated
    );
    for stars in (1..=5).rev() {
        let count = s.ratings.stars[stars - 1];
        if count > 0 {
            let bar_len =
                ((count as f64 / s.total_tracks.max(1) as f64) * 150.0).min(30.0) as usize;
            println!(
                "  {}  {:>5}  {}",
                RATING_LABELS[stars - 1],
                count,
                "█".repeat(bar_len)
            );
        }
    }

    if !s.genres.is_empty() {
        println!(
            "\nGENRES (top {} of {})",
            top.min(s.genres.len()),
            s.genres.len()
        );
        for g in s.genres.iter().take(top) {
            let pct = if s.total_tracks > 0 {
                g.count as f64 / s.total_tracks as f64 * 100.0
            } else {
                0.0
            };
            println!("  {:<30} {:>5}  ({:.1}%)", g.genre, g.count, pct);
        }
    }

    if !s.top_artists.is_empty() {
        println!(
            "\nTOP ARTISTS (by track count, top {} of {})",
            top.min(s.top_artists.len()),
            s.top_artists.len()
        );
        for a in s.top_artists.iter().take(top) {
            println!("  {:<35} {:>5} tracks", a.artist, a.count);
        }
    }

    if !has_root {
        println!("\nnote: file sizes are unavailable without --root");
    }
}

fn print_stats_tsv(s: &LibraryStats, top: usize) {
    println!("total_tracks\t{}", s.total_tracks);
    println!("total_albums\t{}", s.total_albums);
    println!("total_artists\t{}", s.total_artists);
    if let Some(sz) = s.total_size_bytes {
        println!("total_size_bytes\t{sz}");
    }
    println!("total_duration_secs\t{:.0}", s.total_duration_secs);
    println!("fully_tagged\t{}", s.fully_tagged);
    for f in &s.formats {
        let sz = f.size_bytes.map(|b| b.to_string()).unwrap_or_default();
        println!("format\t{}\t{}\t{sz}", f.format, f.count);
    }
    if let Some(b) = &s.bitrate {
        println!(
            "bitrate\t{:.0}\t{}\t{}\t{}",
            b.avg, b.min, b.max, b.below_floor
        );
    }
    for stars in 1..=5 {
        println!("rating\t{stars}\t{}", s.ratings.stars[stars - 1]);
    }
    println!("rating\t0\t{}", s.ratings.unrated);
    for g in s.genres.iter().take(top) {
        println!("genre\t{}\t{}", g.genre, g.count);
    }
    for a in s.top_artists.iter().take(top) {
        println!("artist\t{}\t{}", a.artist, a.count);
    }
}

fn print_stats_json(s: &LibraryStats) {
    print_json(&json!({
        "total_tracks": s.total_tracks,
        "total_albums": s.total_albums,
        "total_artists": s.total_artists,
        "total_size_bytes": s.total_size_bytes,
        "total_duration_secs": s.total_duration_secs.round() as i64,
        "fully_tagged": s.fully_tagged,
        "formats": s.formats.len(),
        "genres": s.genres.len(),
        "artists": s.top_artists.len(),
    }));
}
