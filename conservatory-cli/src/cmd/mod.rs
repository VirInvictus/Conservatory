//! One module per group of verbs. Each parses nothing and owns its output.

pub(crate) mod analysis;
pub(crate) mod apestrip;
#[cfg(feature = "audiobooks")]
pub(crate) mod audiobooks;
pub(crate) mod backup;
pub(crate) mod config;
pub(crate) mod debug;
pub(crate) mod import;
pub(crate) mod maint;
pub(crate) mod organize;
pub(crate) mod play;
pub(crate) mod playlist;
#[cfg(feature = "podcasts")]
pub(crate) mod podcasts;
pub(crate) mod queue;
pub(crate) mod scrobble;
pub(crate) mod search;
pub(crate) mod sound;
pub(crate) mod tag;
pub(crate) mod update;

use std::path::Path;

use conservatory_core::db::ReadPool;
use conservatory_core::{mover, rescan};

/// Whether a file is still as its row last saw it. Ask before rewriting it and
/// hand the answer to [`after_own_write`].
pub(crate) fn is_recorded(pool: &ReadPool, root: &Path, file_path: &str) -> bool {
    rescan::is_recorded(pool, root, file_path).unwrap_or(false)
}

/// Bookkeeping after Conservatory rewrote a managed file itself: the move
/// journal still recognises it, and `update` does not take it for an outside
/// edit.
pub(crate) async fn after_own_write(
    worker: &conservatory_core::db::WorkerHandle,
    pool: &ReadPool,
    root: &Path,
    file_path: &str,
    was_recorded: bool,
) {
    refresh_move_identity(worker, pool, &root.join(file_path)).await;
    if let Err(e) = rescan::record_own_write(worker, pool, root, file_path, was_recorded).await {
        eprintln!("warning: {file_path}: file state not recorded: {e}");
    }
}

/// Tell the move journal that we just rewrote a managed file. The rewrite has
/// already succeeded, so a failure only costs a later undo and is a warning.
async fn refresh_move_identity(
    worker: &conservatory_core::db::WorkerHandle,
    pool: &ReadPool,
    path: &Path,
) {
    if let Err(e) = mover::refresh_identity(worker, pool, path).await {
        eprintln!("warning: {}: move journal not updated: {e}", path.display());
    }
}
