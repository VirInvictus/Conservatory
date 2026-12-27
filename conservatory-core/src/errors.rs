//! Error types for `conservatory-core`.
//!
//! Mirrors the `belfry-core` shape: a single `thiserror` enum, with the
//! channel-failure conversions that let `WorkerHandle` methods use `?` on the
//! `mpsc` send and `oneshot` receive that bracket every worker dispatch.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("tag error: {0}")]
    Tag(#[from] lofty::error::LoftyError),

    #[error("image error: {0}")]
    Image(#[from] image::ImageError),

    #[error("worker channel closed")]
    WorkerChannelClosed,

    #[error("invalid enum value: {field} = {value:?}")]
    InvalidEnum { field: &'static str, value: String },

    #[error("path template: {0}")]
    Template(String),

    #[error("move: {0}")]
    Move(String),

    /// A move `apply` refused: the re-plan over the live filesystem found
    /// conflicts, so nothing was journaled and no file was touched. Structured
    /// (rather than a `Move` string) so an importer that wrote its rows before
    /// calling `apply` can recognise the refusal and undo them.
    #[error("move refused: {} conflict(s); refusing to move (run a dry-run plan to inspect)", .0.len())]
    MoveRefused(Vec<crate::mover::Conflict>),

    /// An undo reverted what it could prove was its own and left these files
    /// (path, reason) in place. The job stays undoable.
    #[error("undo left {} file(s) in place:{}", .0.len(), held_lines(.0))]
    UndoHeld(Vec<(std::path::PathBuf, String)>),

    #[error("backup: {0}")]
    Backup(String),

    #[error("player: {0}")]
    Player(String),

    #[error("edit: {0}")]
    Edit(String),

    #[error("replaygain: {0}")]
    ReplayGain(String),

    #[error("verify: {0}")]
    Verify(String),

    #[error("waveform: {0}")]
    Waveform(String),

    #[error("dbus: {0}")]
    Dbus(#[from] zbus::Error),

    #[error("config: {0}")]
    Config(String),

    #[error("credential store error: {0}")]
    Credentials(String),
}

fn held_lines(held: &[(std::path::PathBuf, String)]) -> String {
    held.iter().map(|(_, why)| format!("\n  {why}")).collect()
}

pub type Result<T> = std::result::Result<T, Error>;

impl<T> From<tokio::sync::mpsc::error::SendError<T>> for Error {
    fn from(_: tokio::sync::mpsc::error::SendError<T>) -> Self {
        Self::WorkerChannelClosed
    }
}

impl From<tokio::sync::oneshot::error::RecvError> for Error {
    fn from(_: tokio::sync::oneshot::error::RecvError) -> Self {
        Self::WorkerChannelClosed
    }
}
