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

use std::path::Path;

use conservatory_core::db::ReadPool;
use conservatory_core::mover;

/// Tell the move journal that we just rewrote a managed file. The rewrite has
/// already succeeded, so a failure only costs a later undo and is a warning.
pub(crate) async fn refresh_move_identity(
    worker: &conservatory_core::db::WorkerHandle,
    pool: &ReadPool,
    path: &Path,
) {
    if let Err(e) = mover::refresh_identity(worker, pool, path).await {
        eprintln!("warning: {}: move journal not updated: {e}", path.display());
    }
}
