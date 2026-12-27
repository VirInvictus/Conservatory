//! `backup` and `restore`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::backup;
use conservatory_core::db::{ReadPool, spawn_worker};

/// Snapshot the database (spec §9): `VACUUM INTO` through the worker.
pub(crate) async fn run_backup(db: PathBuf, out: PathBuf) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    backup::backup(&worker, &out)
        .await
        .context("backup (does the target already exist?)")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("backed up {} to {}", db.display(), out.display());
    Ok(())
}

/// Replace the database from a snapshot, then reopen it so migrations run and
/// the restored file is proven to open (spec §9's replace path).
pub(crate) async fn run_restore(db: PathBuf, backup_path: PathBuf, force: bool) -> Result<()> {
    backup::restore_with_options(&db, &backup_path, force).context("restore")?;
    let worker = spawn_worker(db.clone()).context("reopening restored database")?;
    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let version: i32 = {
        let conn = pool.open().context("opening pool connection")?;
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .context("reading schema version")
    }?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!(
        "restored {} from {} (schema v{version})",
        db.display(),
        backup_path.display()
    );
    Ok(())
}
