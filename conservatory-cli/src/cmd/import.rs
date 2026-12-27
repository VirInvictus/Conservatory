//! `import` and `set-cover`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, get_album, spawn_worker};
use conservatory_core::mover::MoveMode;
use conservatory_core::{
    ImportOptions, ImportReport, compute_accent, import_folder, mover, sync_album_cover,
};

use crate::args::Format;
use crate::block_on;

pub(crate) fn import(
    db: PathBuf,
    source: PathBuf,
    root: PathBuf,
    r#move: bool,
    format: Format,
) -> Result<()> {
    block_on(run_import(db, source, root, r#move, format))
}

async fn run_import(
    db: PathBuf,
    source: PathBuf,
    root: PathBuf,
    r#move: bool,
    format: Format,
) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    // Heal any job interrupted by a previous crash before starting a new one.
    mover::recover(&worker, &pool).await.context("recovery (a stuck job? `organize --jobs` lists it, `organize --cancel-job <ID>` clears it)")?;

    let opts = ImportOptions {
        library_root: root,
        mode: if r#move {
            MoveMode::Move
        } else {
            MoveMode::Copy
        },
    };
    let report = import_folder(&worker, &pool, &source, &opts)
        .await
        .context("import")?;
    worker.shutdown_ack().await.context("shutdown ack")?;

    print_import_report(&report, format);
    if !report.conflicts.is_empty() {
        anyhow::bail!(
            "import refused: {} conflict(s); nothing imported",
            report.conflicts.len()
        );
    }
    Ok(())
}

fn print_import_report(r: &ImportReport, format: Format) {
    let job = r.job_id.map(|j| j.to_string());
    match format {
        Format::Json => println!(
            "{{\"files_scanned\":{},\"skipped\":{},\"artists\":{},\"albums\":{},\"tracks\":{},\"job_id\":{},\"conflicts\":{}}}",
            r.files_scanned,
            r.skipped_unreadable,
            r.artists,
            r.albums,
            r.tracks,
            job.as_deref().unwrap_or("null"),
            r.conflicts.len(),
        ),
        Format::Tsv => {
            println!("files_scanned\tskipped\tartists\talbums\ttracks\tjob_id\tconflicts");
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                r.files_scanned,
                r.skipped_unreadable,
                r.artists,
                r.albums,
                r.tracks,
                job.as_deref().unwrap_or(""),
                r.conflicts.len(),
            );
        }
        Format::Human => {
            print!("scanned {} file(s)", r.files_scanned);
            if r.skipped_unreadable > 0 {
                print!(", {} unreadable", r.skipped_unreadable);
            }
            println!();
            match r.job_id {
                Some(j) => println!(
                    "imported {} track(s) across {} album(s) / {} artist(s) (job {j})",
                    r.tracks, r.albums, r.artists
                ),
                None if !r.conflicts.is_empty() => {
                    println!(
                        "refused: {} conflict(s); nothing imported",
                        r.conflicts.len()
                    );
                    for c in &r.conflicts {
                        println!("  {c:?}");
                    }
                }
                None => println!("nothing to import"),
            }
        }
    }
}

pub(crate) async fn run_set_cover(
    db: PathBuf,
    album_id: i64,
    image: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let album = {
        let conn = pool.open().context("opening pool connection")?;
        get_album(&conn, album_id)
            .context("reading album")?
            .ok_or_else(|| anyhow::anyhow!("no album with id {album_id}"))?
    };
    if album.folder_path.is_empty() {
        anyhow::bail!("album {album_id} has no managed folder yet; import/organize it first");
    }
    let bytes = std::fs::read(&image).with_context(|| format!("reading {image:?}"))?;
    let cover_path = sync_album_cover(
        &root,
        &album.folder_path,
        &bytes,
        album.cover_path.as_deref(),
    )?;
    let accent = compute_accent(&bytes).ok();
    worker
        .set_album_cover_path(album_id, Some(cover_path.clone()), accent)
        .await
        .context("recording the cover path")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("set cover for album {album_id}: {cover_path}");
    Ok(())
}
