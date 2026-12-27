//! The `queue` verbs.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, get_track, load_queue, spawn_worker};

use crate::args::QueueAction;
use crate::block_on;

pub(crate) fn queue(action: QueueAction) -> Result<()> {
    match action {
        QueueAction::Add { db, track_ids } => block_on(run_queue_add(db, track_ids)),
        QueueAction::List { db } => queue_list(db),
        QueueAction::Remove { db, position } => block_on(run_queue_remove(db, position)),
        QueueAction::Clear { db } => block_on(run_queue_clear(db)),
    }
}

async fn run_queue_add(db: PathBuf, track_ids: Vec<i64>) -> Result<()> {
    let worker = spawn_worker(db).context("spawning worker")?;
    let n = track_ids.len();
    worker
        .enqueue_tracks(track_ids)
        .await
        .context("enqueuing tracks")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("enqueued {n} track(s)");
    Ok(())
}

async fn run_queue_remove(db: PathBuf, position: i64) -> Result<()> {
    let worker = spawn_worker(db).context("spawning worker")?;
    worker
        .remove_queue_item(position)
        .await
        .context("removing queue item")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("removed position {position}");
    Ok(())
}

async fn run_queue_clear(db: PathBuf) -> Result<()> {
    let worker = spawn_worker(db).context("spawning worker")?;
    worker.clear_queue().await.context("clearing queue")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("queue cleared");
    Ok(())
}

fn queue_list(db: PathBuf) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let rows = load_queue(&conn).context("loading queue")?;
    if rows.is_empty() {
        println!("(queue empty)");
        return Ok(());
    }
    for row in &rows {
        let title = row
            .track_id
            .and_then(|id| get_track(&conn, id).ok().flatten())
            .map(|t| t.title)
            .unwrap_or_else(|| "-".to_string());
        println!("{}\t{}\t{}", row.position, row.kind, title);
    }
    Ok(())
}
