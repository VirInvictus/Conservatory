//! Phase 7a-iii end-to-end import test. Imports the committed multi-file fixture
//! in copy mode into a temp root and asserts the resolved rows, the moved files
//! under the rendered `Audiobooks/...` folder, and that a second import (the
//! folder already exists) is refused with no partial writes. CI-hermetic: copy
//! mode never touches the committed fixtures.

use std::path::PathBuf;

use conservatory_audiobooks::{BookImportOptions, import_book, import_book_tree};
use conservatory_core::db::{
    ReadPool, book_authors, book_chapters, book_narrators, get_book, list_books, spawn_worker,
};
use conservatory_core::mover::MoveMode;
use tempfile::tempdir;

fn multi_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multi/Test Author/Test Book")
}

/// A consumable copy of the multi-file fixture plus a sidecar cover, so the
/// move-mode tests never touch the committed fixtures.
fn sidecar_source(dir: &std::path::Path) -> PathBuf {
    let src = dir.join("src/Test Book");
    std::fs::create_dir_all(&src).unwrap();
    for name in ["01.mp3", "02.mp3"] {
        std::fs::copy(multi_fixture().join(name), src.join(name)).unwrap();
    }
    std::fs::write(src.join("cover.jpg"), b"sidecar bytes").unwrap();
    src
}

#[tokio::test]
async fn an_author_folder_with_one_book_keeps_the_book_sidecars() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("library");
    let author = dir.path().join("Author");
    let source = author.join("Book");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::copy(multi_fixture().join("01.mp3"), source.join("01.mp3")).unwrap();
    std::fs::write(
        source.join("metadata.opf"),
        "<package><metadata><dc:title>Sidecar Title</dc:title></metadata></package>",
    )
    .unwrap();
    std::fs::write(source.join("cover.jpg"), b"cover fixture").unwrap();
    let db = dir.path().join("library.db");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();

    let reports = import_book_tree(
        &worker,
        &pool,
        &author,
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Move,
        },
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    let book = get_book(&pool.open().unwrap(), reports[0].book_id.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(book.title, "Sidecar Title");
    assert_eq!(
        std::fs::read(root.join(book.cover_path.unwrap())).unwrap(),
        b"cover fixture"
    );
    worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn multi_disc_book_keeps_both_files_across_import_and_reorganization() {
    use conservatory_audiobooks::BookEdit;
    use conservatory_audiobooks::reorg::{apply_book_edit, apply_book_reorg};
    let dir = tempdir().unwrap();
    let root = dir.path().join("library");
    let book_source = dir.path().join("Author/Book");
    for (disc, fixture) in [("CD1", "01.mp3"), ("CD2", "02.mp3")] {
        let folder = book_source.join(disc);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::copy(multi_fixture().join(fixture), folder.join("01.mp3")).unwrap();
    }
    let db = dir.path().join("library.db");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();

    let reports = import_book_tree(
        &worker,
        &pool,
        &book_source,
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Copy,
        },
    )
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].conflicts.is_empty());
    let book_id = reports[0].book_id.unwrap();
    apply_book_edit(
        &worker,
        book_id,
        &BookEdit {
            title: Some("Renamed".into()),
            ..BookEdit::default()
        },
    )
    .await
    .unwrap();
    assert!(
        apply_book_reorg(&worker, &pool, book_id, &root, MoveMode::Move)
            .await
            .unwrap()
            .is_some()
    );
    let chapters = book_chapters(&pool.open().unwrap(), book_id).unwrap();
    assert_eq!(chapters.len(), 2);
    assert_ne!(chapters[0].file_path, chapters[1].file_path);
    for (chapter, fixture) in chapters.iter().zip(["01.mp3", "02.mp3"]) {
        assert_eq!(
            std::fs::read(root.join(&chapter.file_path)).unwrap(),
            std::fs::read(multi_fixture().join(fixture)).unwrap()
        );
    }
    worker.shutdown_ack().await.unwrap();
}

/// The book-import twin of the music sidecar fix (roadmap 2026-09-13): a
/// move-mode import used to duplicate the sidecar into the managed tree and
/// leave the original behind in the otherwise-consumed source folder. Now the
/// sidecar rides the journal like the audio, and undo restores both.
#[tokio::test]
async fn move_mode_journals_the_sidecar_cover_and_undo_restores_both() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("lib.db");
    let root = dir.path().join("lib");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();
    let src = sidecar_source(dir.path());

    let report = import_book(
        &worker,
        &pool,
        &src,
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Move,
        },
    )
    .await
    .unwrap();

    assert!(report.conflicts.is_empty(), "clean import");
    let book_id = report.book_id.expect("a book was created");
    assert_eq!(report.files, 3, "two audio files + the journaled sidecar");

    // The source folder is consumed clean: no cover left behind.
    assert!(!src.join("01.mp3").exists(), "audio consumed by the move");
    assert!(
        !src.join("cover.jpg").exists(),
        "sidecar consumed by the move"
    );

    // The sidecar sits in the managed book folder and the book points at it.
    let conn = pool.open().unwrap();
    let book = get_book(&conn, book_id).unwrap().unwrap();
    let cover_rel = book.cover_path.clone().expect("cover recorded");
    assert_eq!(
        cover_rel,
        "Audiobooks/Author, Test/Standalone/Test Book (2021)/cover.jpg"
    );
    drop(conn);
    let managed = root.join(&cover_rel);
    assert!(managed.exists(), "the sidecar moved into the tree");
    assert_eq!(std::fs::read(&managed).unwrap(), b"sidecar bytes");

    // Undo restores both: the audio and the sidecar return to the source, and
    // the pointer is cleared rather than left dangling at a moved-back file.
    conservatory_core::mover::undo(&worker, &pool, report.job_id.unwrap())
        .await
        .unwrap();
    assert!(src.join("01.mp3").exists(), "audio restored by undo");
    assert!(src.join("cover.jpg").exists(), "sidecar restored by undo");
    assert!(!managed.exists(), "managed sidecar removed by undo");
    let conn = pool.open().unwrap();
    let book = get_book(&conn, book_id).unwrap().unwrap();
    assert!(
        book.cover_path.is_none(),
        "cover pointer cleared by undo, not left dangling"
    );
    let chapters = book_chapters(&conn, book_id).unwrap();
    assert!(
        chapters
            .iter()
            .all(|ch| ch.file_path.starts_with(src.to_string_lossy().as_ref())),
        "chapters point back at the source after undo: {:?}",
        chapters.iter().map(|c| &c.file_path).collect::<Vec<_>>()
    );
    drop(conn);

    worker.shutdown_ack().await.unwrap();
}

/// Copy mode never claims the sidecar: the source folder keeps it and the
/// import writes the canonical copy from its bytes, as before the fix.
#[tokio::test]
async fn copy_mode_keeps_the_sidecar_and_writes_the_canonical_copy() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("lib.db");
    let root = dir.path().join("lib");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();
    let src = sidecar_source(dir.path());

    let report = import_book(
        &worker,
        &pool,
        &src,
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Copy,
        },
    )
    .await
    .unwrap();

    assert!(report.conflicts.is_empty(), "clean import");
    assert_eq!(report.files, 2, "audio only; the sidecar is not consumed");
    assert!(
        src.join("cover.jpg").exists(),
        "copy leaves the source sidecar"
    );
    assert!(src.join("01.mp3").exists(), "copy leaves the source audio");

    let book_id = report.book_id.expect("a book was created");
    let conn = pool.open().unwrap();
    let book = get_book(&conn, book_id).unwrap().unwrap();
    let cover_rel = book.cover_path.clone().expect("cover recorded");
    assert_eq!(
        cover_rel,
        "Audiobooks/Author, Test/Standalone/Test Book (2021)/cover.jpg"
    );
    drop(conn);
    assert_eq!(
        std::fs::read(root.join(&cover_rel)).unwrap(),
        b"sidecar bytes",
        "the canonical copy is written from the sidecar bytes"
    );

    worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn import_multi_file_book_copies_and_records_rows() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("lib.db");
    let root = dir.path().join("lib");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();

    let report = import_book(
        &worker,
        &pool,
        &multi_fixture(),
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Copy,
        },
    )
    .await
    .unwrap();

    assert!(report.conflicts.is_empty(), "clean import");
    let book_id = report.book_id.expect("a book was created");
    assert_eq!(report.chapters, 2);
    assert_eq!(report.files, 2);

    let conn = pool.open().unwrap();

    // The book row, under the rendered standalone folder (sort-name author).
    let book = get_book(&conn, book_id).unwrap().unwrap();
    assert_eq!(book.title, "Test Book");
    assert_eq!(book.year, Some(2021));
    assert_eq!(
        book.folder_path,
        "Audiobooks/Author, Test/Standalone/Test Book (2021)"
    );
    assert_eq!(book.cover_path, None, "fixture has no cover");

    // People, by role.
    let authors = book_authors(&conn, book_id).unwrap();
    assert_eq!(
        authors
            .iter()
            .map(|p| p.sort_name.as_str())
            .collect::<Vec<_>>(),
        vec!["Author, Test"]
    );
    let narrators = book_narrators(&conn, book_id).unwrap();
    assert_eq!(
        narrators
            .iter()
            .map(|p| p.sort_name.as_str())
            .collect::<Vec<_>>(),
        vec!["Reader, Test"]
    );

    // Ordered chapter rows, file_path flipped to the managed tree.
    let chapters = book_chapters(&conn, book_id).unwrap();
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0].idx, 0);
    assert_eq!(chapters[1].idx, 1);
    for ch in &chapters {
        assert!(
            ch.file_path
                .starts_with("Audiobooks/Author, Test/Standalone/Test Book (2021)/"),
            "chapter managed: {}",
            ch.file_path
        );
        assert!(
            root.join(&ch.file_path).exists(),
            "file on disk: {}",
            ch.file_path
        );
    }
    drop(conn);

    // The committed fixture is untouched by a copy import.
    assert!(
        multi_fixture().join("01.mp3").exists(),
        "copy leaves source"
    );

    worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn second_import_is_refused_without_partial_writes() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("lib.db");
    let root = dir.path().join("lib");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();
    let opts = BookImportOptions {
        library_root: root.clone(),
        mode: MoveMode::Copy,
    };

    import_book(&worker, &pool, &multi_fixture(), &opts)
        .await
        .unwrap();

    // The book folder now exists: a re-import collides and is refused.
    let again = import_book(&worker, &pool, &multi_fixture(), &opts)
        .await
        .unwrap();
    assert!(!again.conflicts.is_empty(), "re-import is blocked");
    assert_eq!(again.book_id, None, "no second book row");

    let conn = pool.open().unwrap();
    assert_eq!(
        list_books(&conn).unwrap().len(),
        1,
        "no partial second book"
    );

    worker.shutdown_ack().await.unwrap();
}

fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

/// A directory tree imports as many books (the 2026-08-23 sweep's recursive
/// importer): a direct multi-file book, a single-M4B book, and a multi-disc
/// book whose chapters live in CD subfolders land as three books, the disc
/// book carrying all of its chapters under one folder.
#[tokio::test]
async fn tree_import_discovers_books_and_merges_discs() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("lib.db");
    let root = dir.path().join("lib");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();

    let tree = dir.path().join("tree");
    let direct = tree.join("Test Author/Test Book");
    let single = tree.join("Other Author/Chaptered");
    let disc = tree.join("Third Author/Disc Book");
    for d in [&direct, &single, &disc.join("CD1"), &disc.join("CD2")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::copy(
        fixture("multi/Test Author/Test Book/01.mp3"),
        direct.join("01.mp3"),
    )
    .unwrap();
    std::fs::copy(
        fixture("multi/Test Author/Test Book/02.mp3"),
        direct.join("02.mp3"),
    )
    .unwrap();
    std::fs::copy(fixture("single/book.m4b"), single.join("book.m4b")).unwrap();
    // The disc book's files are retagged copies: their embedded album tag
    // would otherwise render the same managed folder as the direct book's.
    for (rel, title) in [("01.mp3", "Part One"), ("02.mp3", "Part Two")] {
        let src = fixture("multi/Test Author/Test Book").join(rel);
        let dst = disc.join(if rel == "01.mp3" {
            "CD1/01.mp3"
        } else {
            "CD2/02.mp3"
        });
        std::fs::copy(&src, &dst).unwrap();
        conservatory_core::write_track_tags(
            &dst,
            &conservatory_core::TagWrite {
                title: title.into(),
                track_artist: Some("Third Author".into()),
                track_artist_sort: Some("Author, Third".into()),
                album: Some("Disc Novel".into()),
                album_artist: Some("Third Author".into()),
                album_artist_sort: Some("Author, Third".into()),
                year: Some(2020),
                track_no: None,
                disc_no: None,
                genres: vec![],
                credits: Vec::new(),
            },
        )
        .unwrap();
    }

    let reports = import_book_tree(
        &worker,
        &pool,
        &tree,
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Copy,
        },
    )
    .await
    .unwrap();

    assert_eq!(reports.len(), 3, "three book folders discovered");
    assert!(
        reports.iter().all(|r| r.conflicts.is_empty()),
        "every book imported clean: {:?}",
        reports
            .iter()
            .flat_map(|r| &r.conflicts)
            .collect::<Vec<_>>()
    );

    let conn = pool.open().unwrap();
    assert_eq!(list_books(&conn).unwrap().len(), 3);

    // The disc book is one book: both CD subfolders' chapters under one row.
    let disc_book = list_books(&conn)
        .unwrap()
        .into_iter()
        .find(|b| b.title == "Disc Novel")
        .expect("the disc book imported");
    let chapters = book_chapters(&conn, disc_book.id).unwrap();
    assert_eq!(chapters.len(), 2, "CD1 + CD2 merged into one book");
    assert!(
        disc_book
            .folder_path
            .starts_with("Audiobooks/Author, Third/Standalone/Disc Novel"),
        "disc book under its own folder: {}",
        disc_book.folder_path
    );
    for ch in &chapters {
        assert!(
            root.join(&ch.file_path).exists(),
            "disc chapter on disk: {}",
            ch.file_path
        );
    }
    drop(conn);

    worker.shutdown_ack().await.unwrap();
}

#[tokio::test]
async fn a_doomed_recovery_refuses_before_any_rows_are_written() {
    // The partial-commit window the final audit flagged: recovery used to run
    // after the book rows were written, so a recovery failure mid-import left
    // a persisted book with no files moved. Recovery now heals (or fails)
    // before the pre-check, i.e. before any DB write.
    let dir = tempdir().unwrap();
    let db = dir.path().join("lib.db");
    let root = dir.path().join("lib");
    let worker = spawn_worker(db.clone()).unwrap();
    let pool = ReadPool::new(db, 3).unwrap();

    // A stuck in-progress job whose single op can never roll forward: source
    // and destination are both gone, so `relocate` fails and recovery errors.
    let doomed = conservatory_core::mover::MoveOp {
        track_id: None,
        album_id: None,
        book_id: None,
        src: dir.path().join("gone.flac"),
        dst: dir.path().join("also-gone.flac"),
        db_old: None,
        db_new: None,
    };
    worker
        .create_move_job(
            conservatory_core::mover::MoveKind::Import,
            MoveMode::Move,
            dir.path().to_string_lossy().into_owned(),
            0,
            vec![doomed],
        )
        .await
        .unwrap();

    // A perfectly importable book (copy mode; the committed fixture stays
    // untouched either way, since the import must die in recovery).
    let result = import_book(
        &worker,
        &pool,
        &multi_fixture(),
        &BookImportOptions {
            library_root: root.clone(),
            mode: MoveMode::Copy,
        },
    )
    .await;

    assert!(result.is_err(), "recovery must fail the import");
    let conn = pool.open().unwrap();
    assert_eq!(
        list_books(&conn).unwrap().len(),
        0,
        "no book rows before recovery succeeds"
    );
    drop(conn);

    worker.shutdown_ack().await.unwrap();
}
