//! Phase 2c integration suite for the file mover. Release-blocking (spec §5.4,
//! AGENTS.md): moving the user's files is the headline risk, so the move/undo
//! round-trips, crash replay, conflict refusal, and tree↔DB consistency are
//! verified end to end against real files on disk.

use std::fs;
use std::path::Path;

use conservatory_core::db::{Album, ReadPool, Track, WorkerHandle, get_track, spawn_worker};
use conservatory_core::mover::journal::{self, JobState};
use conservatory_core::mover::{self, MoveKind, MoveMode, MoveOp, fsops};
use tempfile::{TempDir, tempdir};

/// A library root and a database, kept alive together for a test.
struct Fixture {
    _libdir: TempDir,
    _dbdir: TempDir,
    root: std::path::PathBuf,
    worker: WorkerHandle,
    pool: ReadPool,
}

async fn fixture() -> Fixture {
    let libdir = tempdir().unwrap();
    let dbdir = tempdir().unwrap();
    let db = dbdir.path().join("library.db");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();
    Fixture {
        root: libdir.path().to_path_buf(),
        _libdir: libdir,
        _dbdir: dbdir,
        worker,
        pool,
    }
}

fn track_row(album_id: i64, title: &str, file_path: &str) -> Track {
    Track {
        id: 0,
        album_id: Some(album_id),
        artist_id: None,
        title: title.to_string(),
        track_no: Some(1),
        disc_no: Some(1),
        duration: None,
        file_path: file_path.to_string(),
        format: Some("flac".to_string()),
        bitrate: None,
        sample_rate: None,
        replaygain_track: None,
        replaygain_album: None,
        rating: 0,
        play_count: 0,
        last_played: None,
        starred: false,
        musicbrainz_recording_id: None,
        added_at: None,
    }
}

fn stage(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn op(root: &Path, track_id: i64, album_id: i64, old: &str, new: &str) -> MoveOp {
    MoveOp {
        track_id: Some(track_id),
        album_id: Some(album_id),
        book_id: None,
        src: root.join(old),
        dst: root.join(new),
        db_old: Some(old.to_string()),
        db_new: Some(new.to_string()),
    }
}

/// Insert an album with `n` tracks at `old/NN.flac`, stage the files, and return
/// (album_id, [(track_id, old_rel, new_rel)]).
async fn seed(fx: &Fixture, n: usize) -> (i64, Vec<(i64, String, String)>) {
    let album = fx
        .worker
        .insert_album(Album {
            id: 0,
            title: "Album".into(),
            album_artist_id: None,
            shelf_genre: Some("Rock".into()),
            year: Some(2001),
            release_date: None,
            musicbrainz_release_id: None,
            cover_path: None,
            accent_rgb: None,
            folder_path: "old".into(),
            added_at: None,
        })
        .await
        .unwrap();

    let mut out = Vec::new();
    for i in 0..n {
        let old = format!("old/{i}.flac");
        let new = format!("new/{i}.flac");
        let id = fx
            .worker
            .insert_track(track_row(album, &format!("t{i}"), &old))
            .await
            .unwrap();
        stage(&fx.root, &old, format!("audio-{i}").as_bytes());
        out.push((id, old, new));
    }
    (album, out)
}

fn job_state(fx: &Fixture, job_id: i64) -> JobState {
    let conn = fx.pool.open().unwrap();
    journal::get_job(&conn, job_id).unwrap().unwrap().state
}

fn db_path(fx: &Fixture, track_id: i64) -> String {
    let conn = fx.pool.open().unwrap();
    get_track(&conn, track_id).unwrap().unwrap().file_path
}

#[tokio::test]
async fn move_round_trip_updates_tree_and_db() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 3).await;
    let ops = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();

    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();

    for (i, (id, old, new)) in tracks.iter().enumerate() {
        assert!(!fx.root.join(old).exists(), "source {old} should be gone");
        // seed() staged each file as "audio-{i}".
        assert_eq!(
            fs::read(fx.root.join(new)).unwrap(),
            format!("audio-{i}").as_bytes()
        );
        assert_eq!(&db_path(&fx, *id), new, "track {id} file_path");
    }
    // Album folder_path resynced to the new parent.
    let conn = fx.pool.open().unwrap();
    let album_row = conservatory_core::db::get_album(&conn, album)
        .unwrap()
        .unwrap();
    assert_eq!(album_row.folder_path, "new");
    assert_eq!(job_state(&fx, job), JobState::Completed);

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn undo_restores_tree_and_db() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 3).await;
    let ops = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();

    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();

    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();

    for (id, old, new) in &tracks {
        assert!(fx.root.join(old).exists(), "source {old} should be back");
        assert!(!fx.root.join(new).exists(), "target {new} should be gone");
        assert_eq!(&db_path(&fx, *id), old, "track {id} file_path reverted");
    }
    assert_eq!(job_state(&fx, job), JobState::Undone);

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn crash_mid_job_rolls_forward_on_recovery() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 4).await;
    let ops: Vec<MoveOp> = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();

    // Journal the job (the durable record), then simulate a crash: move the
    // first two files by hand (as the engine would) but never mark them done,
    // leaving the job in_progress with all ops still pending.
    let job = fx
        .worker
        .create_move_job(
            MoveKind::Organize,
            MoveMode::Move,
            fx.root.to_string_lossy().into_owned(),
            0,
            ops.clone(),
        )
        .await
        .unwrap();
    fsops::relocate(&ops[0].src, &ops[0].dst, MoveMode::Move).unwrap();
    fsops::relocate(&ops[1].src, &ops[1].dst, MoveMode::Move).unwrap();
    assert_eq!(job_state(&fx, job), JobState::InProgress);

    // Recovery rolls forward: the already-moved files are idempotent no-ops, the
    // rest move, and every op + the job is finalized.
    let recovered = mover::recover(&fx.worker, &fx.pool).await.unwrap();
    assert_eq!(recovered, 1);

    for (id, old, new) in &tracks {
        assert!(!fx.root.join(old).exists());
        assert!(fx.root.join(new).exists());
        assert_eq!(&db_path(&fx, *id), new);
    }
    assert_eq!(job_state(&fx, job), JobState::Completed);

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn reundo_leaves_a_later_move_in_place() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 1).await;
    let (id, original, first) = &tracks[0];
    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        vec![op(&fx.root, *id, album, original, first)],
    )
    .await
    .unwrap();
    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();

    let later = "later/0.flac";
    mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        vec![op(&fx.root, *id, album, original, later)],
    )
    .await
    .unwrap();
    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();
    assert_eq!(db_path(&fx, *id), later);
    assert!(fx.root.join(later).exists());
    assert!(!fx.root.join(original).exists());
    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn undo_of_partial_job_leaves_the_pending_tracks_alone() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let mut ops: Vec<_> = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();
    // A track already lives somewhere newer than this stale pending plan.
    ops[1].db_old = Some("stale/1.flac".into());
    fs::remove_file(&ops[1].src).unwrap();
    let job = fx
        .worker
        .create_move_job(
            MoveKind::Organize,
            MoveMode::Move,
            fx.root.to_str().unwrap().into(),
            0,
            ops,
        )
        .await
        .unwrap();
    assert!(mover::recover(&fx.worker, &fx.pool).await.is_err());
    mover::cancel(&fx.worker, &fx.pool, job).await.unwrap();
    assert_eq!(db_path(&fx, tracks[0].0), tracks[0].2);
    assert_eq!(db_path(&fx, tracks[1].0), tracks[1].1);

    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();
    assert_eq!(db_path(&fx, tracks[0].0), tracks[0].1);
    assert!(fx.root.join(&tracks[0].1).exists());
    assert!(!fx.root.join(&tracks[0].2).exists());
    assert_eq!(db_path(&fx, tracks[1].0), tracks[1].1);
    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn undo_after_an_undo_crash_completes_on_retry() {
    // The audit's undo crash window: a crash between the file move-back and
    // the DB reset leaves the op `done` while its file is already back at the
    // source. Recovery cannot help (it only drives in_progress jobs, and the
    // job stays completed across an undo), so the retry of `undo` itself must
    // treat the already-reverted file as a no-op and finish the job.
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 3).await;
    let ops = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();
    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();

    // Simulate the crash mid-undo: move the last op's file back by hand and
    // stop before its revert_operation lands (the op stays `done`).
    let (_, old, new) = tracks.last().unwrap();
    fsops::relocate(&fx.root.join(new), &fx.root.join(old), MoveMode::Move).unwrap();

    // The retry completes the undo with no NotFound and no lost file.
    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();

    for (id, old, new) in &tracks {
        assert!(fx.root.join(old).exists(), "source {old} should be back");
        assert!(!fx.root.join(new).exists(), "target {new} should be gone");
        assert_eq!(&db_path(&fx, *id), old, "track {id} file_path reverted");
    }
    assert_eq!(job_state(&fx, job), JobState::Undone);

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn apply_refuses_on_conflicts() {
    // Duplicate target: two tracks rendered to the same destination.
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let ops = vec![
        op(&fx.root, tracks[0].0, album, &tracks[0].1, "new/dup.flac"),
        op(&fx.root, tracks[1].0, album, &tracks[1].1, "new/dup.flac"),
    ];
    assert!(
        mover::apply(
            &fx.worker,
            &fx.pool,
            MoveKind::Organize,
            MoveMode::Move,
            &fx.root,
            0,
            ops,
        )
        .await
        .is_err()
    );
    // Nothing moved: sources intact.
    for (_, old, _) in &tracks {
        assert!(fx.root.join(old).exists());
    }

    // Missing source.
    let missing = vec![op(&fx.root, tracks[0].0, album, "nope.flac", "new/x.flac")];
    assert!(
        mover::apply(
            &fx.worker,
            &fx.pool,
            MoveKind::Organize,
            MoveMode::Move,
            &fx.root,
            0,
            missing,
        )
        .await
        .is_err()
    );

    // Existing target.
    stage(&fx.root, "new/taken.flac", b"already here");
    let taken = vec![op(
        &fx.root,
        tracks[0].0,
        album,
        &tracks[0].1,
        "new/taken.flac",
    )];
    assert!(
        mover::apply(
            &fx.worker,
            &fx.pool,
            MoveKind::Organize,
            MoveMode::Move,
            &fx.root,
            0,
            taken,
        )
        .await
        .is_err()
    );

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn apply_takes_the_actionable_subset_of_a_conflicted_batch() {
    // The GUI move-preview contract (window.rs): the dialog promises the
    // conflicted files are skipped while the clean remainder moves, so the
    // caller plans, drops the conflicts, and hands `apply` the subset. This
    // pins that the subset applies cleanly end to end.
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 3).await;
    stage(&fx.root, "new/taken.flac", b"already here");
    fs::remove_file(fx.root.join(&tracks[1].1)).unwrap();
    let ops = vec![
        op(&fx.root, tracks[0].0, album, &tracks[0].1, &tracks[0].2),
        op(&fx.root, tracks[1].0, album, &tracks[1].1, &tracks[1].2),
        op(&fx.root, tracks[2].0, album, &tracks[2].1, "new/taken.flac"),
    ];
    let plan = mover::plan(ops);
    assert_eq!(plan.ops.len(), 1, "only the clean op is actionable");
    assert_eq!(plan.conflicts.len(), 2, "missing source + taken target");

    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        plan.ops,
    )
    .await
    .unwrap();

    // The clean file moved, database updated with it; the conflicted tracks'
    // rows are untouched.
    assert!(fx.root.join(&tracks[0].2).exists());
    assert_eq!(db_path(&fx, tracks[0].0), tracks[0].2);
    assert_eq!(db_path(&fx, tracks[1].0), tracks[1].1);
    assert_eq!(db_path(&fx, tracks[2].0), tracks[2].1);
    assert_eq!(job_state(&fx, job), JobState::Completed);

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn copy_mode_keeps_sources_and_undo_removes_targets() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let ops = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();

    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Copy,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();

    for (_, old, new) in &tracks {
        assert!(fx.root.join(old).exists(), "copy keeps source {old}");
        assert!(fx.root.join(new).exists(), "copy creates target {new}");
    }

    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();
    for (_, old, new) in &tracks {
        assert!(
            fx.root.join(old).exists(),
            "source still present after undo"
        );
        assert!(!fx.root.join(new).exists(), "copy target removed by undo");
    }

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn tree_and_db_stay_consistent_after_move() {
    // The spec §5.6 rebuildable-subset invariant in miniature: every track's DB
    // file_path points to a file that actually exists under the root.
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 3).await;
    let ops = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();
    mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();

    for (id, _, _) in &tracks {
        let rel = db_path(&fx, *id);
        assert!(
            fx.root.join(&rel).exists(),
            "db path {rel} must exist on disk"
        );
    }

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn cancel_marks_a_stuck_job_failed_and_recovery_skips_it() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let ops: Vec<MoveOp> = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();

    // Journal the job, then wedge it: a source gone with no destination in
    // place can never roll forward, so every recovery attempt fails.
    let job = fx
        .worker
        .create_move_job(
            MoveKind::Organize,
            MoveMode::Move,
            fx.root.to_string_lossy().into_owned(),
            0,
            ops.clone(),
        )
        .await
        .unwrap();
    fs::remove_file(&ops[0].src).unwrap();
    assert!(mover::recover(&fx.worker, &fx.pool).await.is_err());
    assert_eq!(job_state(&fx, job), JobState::InProgress);

    // Cancel is the escape hatch: the job goes failed, recovery stops
    // retrying it, and the still-present source file is untouched.
    mover::cancel(&fx.worker, &fx.pool, job).await.unwrap();
    assert_eq!(job_state(&fx, job), JobState::Failed);
    assert_eq!(mover::recover(&fx.worker, &fx.pool).await.unwrap(), 0);
    assert!(fx.root.join(&tracks[1].1).exists());

    // Only a stuck in-progress job can be cancelled; a second cancel and an
    // unknown id both refuse.
    assert!(mover::cancel(&fx.worker, &fx.pool, job).await.is_err());
    assert!(mover::cancel(&fx.worker, &fx.pool, 9999).await.is_err());

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn list_jobs_reports_progress_newest_first() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let ops: Vec<MoveOp> = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();

    // Job 1 runs to completion; job 2 is journaled but never driven.
    let done_job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();
    let pending_ops: Vec<MoveOp> = tracks
        .iter()
        .map(|(id, _, new)| op(&fx.root, *id, album, new, &format!("third/{id}.flac")))
        .collect();
    let pending_job = fx
        .worker
        .create_move_job(
            MoveKind::Organize,
            MoveMode::Move,
            fx.root.to_string_lossy().into_owned(),
            1,
            pending_ops,
        )
        .await
        .unwrap();

    // Newest first, with per-job applied/total operation counts.
    let conn = fx.pool.open().unwrap();
    let summaries = journal::list_jobs(&conn).unwrap();
    drop(conn);
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].job.id, pending_job);
    assert_eq!(summaries[0].job.state, JobState::InProgress);
    assert_eq!((summaries[0].ops_done, summaries[0].ops_total), (0, 2));
    assert_eq!(summaries[1].job.id, done_job);
    assert_eq!(summaries[1].job.state, JobState::Completed);
    assert_eq!((summaries[1].ops_done, summaries[1].ops_total), (2, 2));

    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn multi_disc_album_lands_folder_at_album_root_not_a_disc() {
    let fx = fixture().await;
    // An album whose template renders a disc level: two tracks land in
    // sibling disc subfolders, so the ops' parents disagree. Regression for
    // the 2026-08-23 sweep: folder_path used to become whichever disc's
    // parent completed last, and covers then synced into a disc subfolder.
    let album = fx
        .worker
        .insert_album(Album {
            id: 0,
            title: "Album".into(),
            album_artist_id: None,
            shelf_genre: Some("Rock".into()),
            year: Some(2001),
            release_date: None,
            musicbrainz_release_id: None,
            cover_path: None,
            accent_rgb: None,
            folder_path: "old".into(),
            added_at: None,
        })
        .await
        .unwrap();

    let mut tracks = Vec::new();
    for (disc, i) in [(1, 0), (1, 1), (2, 0)] {
        let old = format!("old/CD{disc}/{i}.flac");
        let new = format!("new/CD{disc}/{i}.flac");
        let mut row = track_row(album, &format!("t{disc}-{i}"), &old);
        row.disc_no = Some(disc);
        let id = fx.worker.insert_track(row).await.unwrap();
        stage(&fx.root, &old, b"audio");
        tracks.push((id, old, new));
    }

    let ops: Vec<MoveOp> = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();
    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        MoveMode::Move,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap();

    let conn = fx.pool.open().unwrap();
    let album_row = conservatory_core::db::get_album(&conn, album)
        .unwrap()
        .unwrap();
    assert_eq!(
        album_row.folder_path, "new",
        "the album root above the disc subfolders, regardless of op order"
    );

    // Undo folds the from sides the same way: the folder returns to the old
    // album root above the old disc subfolders.
    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();
    let conn = fx.pool.open().unwrap();
    let album_row = conservatory_core::db::get_album(&conn, album)
        .unwrap()
        .unwrap();
    assert_eq!(album_row.folder_path, "old");

    fx.worker.shutdown_ack().await.unwrap();
}

/// Swap in a different file at `path` with a new inode.
fn replace(path: &Path, bytes: &[u8]) {
    let temp = path.with_extension("replacement");
    fs::write(&temp, bytes).unwrap();
    fs::rename(&temp, path).unwrap();
}

async fn apply_all(
    fx: &Fixture,
    album: i64,
    tracks: &[(i64, String, String)],
    mode: MoveMode,
) -> i64 {
    let ops = tracks
        .iter()
        .map(|(id, old, new)| op(&fx.root, *id, album, old, new))
        .collect();
    mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Organize,
        mode,
        &fx.root,
        0,
        ops,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn recovery_refuses_a_foreign_file_of_the_same_length() {
    // The source vanished and something else sits at the destination. Its
    // length matches; its identity does not, so the DB must not adopt it.
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 1).await;
    let (id, old, new) = &tracks[0];
    let job = fx
        .worker
        .create_move_job(
            MoveKind::Organize,
            MoveMode::Move,
            fx.root.to_string_lossy().into_owned(),
            0,
            vec![op(&fx.root, *id, album, old, new)],
        )
        .await
        .unwrap();
    fs::remove_file(fx.root.join(old)).unwrap();
    stage(&fx.root, new, b"foreign");

    assert!(mover::recover(&fx.worker, &fx.pool).await.is_err());
    assert_eq!(job_state(&fx, job), JobState::InProgress);
    assert_eq!(&db_path(&fx, *id), old);
    assert_eq!(fs::read(fx.root.join(new)).unwrap(), b"foreign");
    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn undo_holds_replaced_files_and_reverts_the_rest() {
    for mode in [MoveMode::Move, MoveMode::Copy] {
        let fx = fixture().await;
        let (album, tracks) = seed(&fx, 3).await;
        let job = apply_all(&fx, album, &tracks, mode).await;
        let (id, old, new) = &tracks[1];
        replace(&fx.root.join(new), b"audio-X");

        let err = mover::undo(&fx.worker, &fx.pool, job).await.unwrap_err();
        let conservatory_core::errors::Error::UndoHeld(held) = &err else {
            panic!("expected held files, got {err:?}");
        };
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].0, fx.root.join(new));
        assert!(err.to_string().contains(new.as_str()), "{err}");

        // The replacement survives with its DB path; the others went home.
        assert_eq!(fs::read(fx.root.join(new)).unwrap(), b"audio-X");
        assert_eq!(&db_path(&fx, *id), new);
        for (id, old, new) in [&tracks[0], &tracks[2]] {
            assert!(fx.root.join(old).exists());
            assert!(!fx.root.join(new).exists());
            assert_eq!(&db_path(&fx, *id), old);
        }
        assert_eq!(job_state(&fx, job), JobState::Completed);

        // With the replacement out of the way the same undo finishes.
        fs::remove_file(fx.root.join(new)).unwrap();
        stage(&fx.root, old, b"audio-1");
        if mode == MoveMode::Copy {
            mover::undo(&fx.worker, &fx.pool, job).await.unwrap();
            assert_eq!(job_state(&fx, job), JobState::Undone);
        }
        fx.worker.shutdown_ack().await.unwrap();
    }
}

#[tokio::test]
async fn undo_of_a_copy_accepts_our_own_rewrite_but_not_an_outside_one() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let job = apply_all(&fx, album, &tracks, MoveMode::Copy).await;
    let (ours, theirs) = (fx.root.join(&tracks[0].2), fx.root.join(&tracks[1].2));
    fs::write(&ours, b"tagged by us").unwrap();
    mover::refresh_identity(&fx.worker, &fx.pool, &ours)
        .await
        .unwrap();
    fs::write(&theirs, b"edited elsewhere").unwrap();

    assert!(mover::undo(&fx.worker, &fx.pool, job).await.is_err());
    assert!(!ours.exists());
    assert_eq!(fs::read(&theirs).unwrap(), b"edited elsewhere");
    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn jobs_journaled_before_identities_still_undo_without_guessing() {
    let fx = fixture().await;
    let (album, tracks) = seed(&fx, 2).await;
    let job = apply_all(&fx, album, &tracks, MoveMode::Copy).await;
    let db = rusqlite::Connection::open(fx._dbdir.path().join("library.db")).unwrap();
    db.execute(
        "UPDATE move_operations SET file_size = NULL, file_mtime_ns = NULL,
             file_ino = NULL, file_btime_ns = NULL, file_sha256 = NULL",
        [],
    )
    .unwrap();
    // One copy still matches its source; the other was edited since.
    fs::write(fx.root.join(&tracks[1].2), b"audio-Y").unwrap();

    assert!(mover::undo(&fx.worker, &fx.pool, job).await.is_err());
    assert!(!fx.root.join(&tracks[0].2).exists());
    assert_eq!(fs::read(fx.root.join(&tracks[1].2)).unwrap(), b"audio-Y");
    fx.worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn a_cross_filesystem_job_records_its_digest_and_undoes() {
    let fx = fixture().await;
    let far = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let source = far.path().join("in.flac");
    fs::write(&source, b"audio-0").unwrap();
    let (album, tracks) = seed(&fx, 1).await;
    let mut import = op(&fx.root, tracks[0].0, album, &tracks[0].1, "new/in.flac");
    import.src = source.clone();
    let job = mover::apply(
        &fx.worker,
        &fx.pool,
        MoveKind::Import,
        MoveMode::Move,
        &fx.root,
        0,
        vec![import],
    )
    .await
    .unwrap();
    assert!(!source.exists());

    use std::os::unix::fs::MetadataExt;
    let crossed = fs::metadata(far.path()).unwrap().dev() != fs::metadata(&fx.root).unwrap().dev();
    let row = journal::job_operations(&fx.pool.open().unwrap(), job)
        .unwrap()
        .remove(0);
    assert_eq!(row.identity.unwrap().sha256.is_some(), crossed);

    mover::undo(&fx.worker, &fx.pool, job).await.unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"audio-0");
    fx.worker.shutdown_ack().await.unwrap();
}
