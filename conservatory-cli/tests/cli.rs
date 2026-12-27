//! CLI entry points against a disposable library, using the tracked audio fixtures.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use conservatory_core::db::{ReadPool, spawn_worker, track_render_rows};
use conservatory_core::mover::{MoveKind, MoveMode, MoveOp};
use serde_json::Value;
use tempfile::{TempDir, tempdir};

const SELECT: &str = "title:\"Test Title\"";

struct Library {
    sandbox: TempDir,
    db: PathBuf,
    root: PathBuf,
    source: PathBuf,
}

impl Library {
    fn new() -> Self {
        let sandbox = tempdir().unwrap();
        let source = sandbox.path().join("sample.flac");
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../conservatory-core/tests/fixtures/audio/sample.flac"
            ),
            &source,
        )
        .unwrap();
        Self {
            db: sandbox.path().join("music.db"),
            root: sandbox.path().join("library"),
            source,
            sandbox,
        }
    }

    fn path<'a>(&self, path: &'a Path) -> &'a str {
        path.to_str().unwrap()
    }

    fn db(&self) -> &str {
        self.path(&self.db)
    }

    fn root(&self) -> &str {
        self.path(&self.root)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_conservatory-cli"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.sandbox.path())
            .env("XDG_CONFIG_HOME", self.sandbox.path().join("config"))
            .env("XDG_CACHE_HOME", self.sandbox.path().join("cache"))
            .env("XDG_DATA_HOME", self.sandbox.path().join("data"))
            .env("LANG", "C.UTF-8")
            .current_dir(self.sandbox.path())
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.ok(args);
        serde_json::from_str(&output).unwrap_or_else(|e| panic!("{args:?}: {e}: {output}"))
    }

    fn import(&self) {
        let report = self.json(&[
            "import",
            self.db(),
            self.path(&self.source),
            self.root(),
            "--format",
            "json",
        ]);
        assert_eq!(report["tracks"], 1);
        assert!(self.source.exists(), "copy import keeps the source");
    }

    fn track(&self) -> conservatory_core::db::TrackRenderRow {
        let pool = ReadPool::new(self.db.clone(), 1).unwrap();
        track_render_rows(&pool.open().unwrap())
            .unwrap()
            .pop()
            .unwrap()
    }
}

#[test]
fn tag_preview_preserves_the_database_and_matches_the_applied_paths() {
    let library = Library::new();
    library.import();
    let before = library.track();
    let data = fs::read(&library.db).unwrap();
    let preview = library.ok(&[
        "tag",
        "set",
        library.db(),
        SELECT,
        "album=Preview Album",
        "--root",
        library.root(),
    ]);
    assert!(preview.contains("Preview Album"));
    assert_eq!(library.track(), before);
    assert_eq!(fs::read(&library.db).unwrap(), data);

    library.ok(&[
        "tag",
        "set",
        library.db(),
        SELECT,
        "album=Preview Album",
        "--root",
        library.root(),
        "--apply",
    ]);
    let edited = library.track();
    assert!(preview.contains(library.path(&library.root.join(&edited.file_path))));
    assert!(library.root.join(&edited.file_path).exists());
    assert!(!library.root.join(&before.file_path).exists());

    let preview = library.ok(&[
        "tag",
        "replace",
        library.db(),
        SELECT,
        "album",
        "Preview",
        "Final",
        "--root",
        library.root(),
    ]);
    assert!(preview.contains("Final Album"));
    assert_eq!(library.track(), edited);
    library.ok(&[
        "tag",
        "replace",
        library.db(),
        SELECT,
        "album",
        "Preview",
        "Final",
        "--root",
        library.root(),
        "--apply",
    ]);
    let final_track = library.track();
    assert!(preview.contains(library.path(&library.root.join(&final_track.file_path))));
    assert!(library.root.join(&final_track.file_path).exists());
    assert!(!library.root.join(&edited.file_path).exists());
}

#[tokio::test]
async fn organize_preview_leaves_an_interrupted_move_for_apply() {
    let library = Library::new();
    library.import();
    let track = library.track();
    let worker = spawn_worker(library.db.clone()).unwrap();
    let pending = "Music/interrupted.flac";
    let job = worker
        .create_move_job(
            MoveKind::Organize,
            MoveMode::Move,
            library.root().into(),
            0,
            vec![MoveOp {
                track_id: Some(track.track_id),
                album_id: track.album_id,
                book_id: None,
                src: library.root.join(&track.file_path),
                dst: library.root.join(pending),
                db_old: Some(track.file_path.clone()),
                db_new: Some(pending.into()),
            }],
        )
        .await
        .unwrap();
    worker.shutdown_ack().await.unwrap();

    let preview = library.json(&["organize", library.db(), library.root(), "--format", "json"]);
    assert_eq!(preview["in_place"], 1);
    assert!(library.root.join(&track.file_path).exists());
    assert!(!library.root.join(pending).exists());
    let jobs = library.json(&[
        "organize",
        library.db(),
        library.root(),
        "--jobs",
        "--format",
        "json",
    ]);
    assert!(
        jobs.as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == job && item["state"] == "in_progress")
    );

    let output = library.run(&[
        "organize",
        library.db(),
        library.root(),
        "--apply",
        "--format",
        "json",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("recovered 1 interrupted job(s)"));
    let applied: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(applied["tracks"], 1);
    assert!(library.root.join(&track.file_path).exists());

    library.ok(&[
        "organize",
        library.db(),
        library.root(),
        "--undo",
        &applied["job_id"].to_string(),
    ]);
    assert!(library.root.join(pending).exists());
    assert_eq!(library.track().file_path, pending);
}

#[tokio::test]
async fn search_resolves_saved_perspectives_and_reports_valid_formats() {
    let library = Library::new();
    library.import();
    let worker = spawn_worker(library.db.clone()).unwrap();
    let before = library.track();
    let mut other = {
        let pool = ReadPool::new(library.db.clone(), 1).unwrap();
        conservatory_core::db::get_track(&pool.open().unwrap(), before.track_id)
            .unwrap()
            .unwrap()
    };
    other.title = "Different Track".into();
    other.file_path = "Music/other.flac".into();
    fs::copy(
        library.root.join(before.file_path),
        library.root.join(&other.file_path),
    )
    .unwrap();
    worker.insert_track(other).await.unwrap();
    worker
        .save_perspective("Selected".into(), SELECT.into(), "music".into(), 0)
        .await
        .unwrap();
    worker.shutdown_ack().await.unwrap();
    let report = library.json(&["search", library.db(), "vl:Selected", "--format", "json"]);
    assert_eq!(report["matches"], 1);
    let direct = library.json(&["search", library.db(), SELECT, "--format", "json"]);
    assert_eq!(report, direct);
    let tsv = library.ok(&["search", library.db(), "vl:Selected", "--format", "tsv"]);
    assert!(
        tsv.lines()
            .any(|line| line.split('\t').any(|field| field == "Test Title"))
    );

    assert!(
        library
            .json(&["stats", library.db(), "--format", "json"])
            .is_object()
    );
    assert!(
        library
            .json(&["duplicates", library.db(), "--format", "json"])
            .is_object()
    );
    assert!(
        library
            .json(&["audit", library.db(), "--format", "json"])
            .is_object()
    );
}

#[test]
fn verify_separates_unchecked_files_from_corrupt_ones() {
    let library = Library::new();
    library.import();
    let base = ["verify", library.db(), SELECT, "--root", library.root()];
    let verify = |extra: &[&str]| library.run(&[&base[..], extra].concat());
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let manifest = library.sandbox.path().join("manifest.json");
    let manifest_arg = library.path(&manifest);

    let first = verify(&["--strict", "--manifest", manifest_arg]);
    let written: Value = serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    assert_eq!(written["scope"]["selected"], 1);
    let refused = verify(&["--manifest", manifest_arg]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(text(&refused.stderr).contains("already exists"));

    let file = library.root.join(library.track().file_path);
    if Command::new("flac").arg("--version").output().is_ok() {
        assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
        assert_eq!(written["files"][0]["outcome"], "ok");
        assert!(text(&verify(&["--strict"]).stdout).contains("1 by receipt"));

        let data = fs::read(&file).unwrap();
        fs::write(&file, &data[..data.len() / 2]).unwrap();
        let corrupt = verify(&["--verbose"]);
        assert_eq!(corrupt.status.code(), Some(1));
        assert!(text(&corrupt.stdout).contains("CORRUPT\t"));
    } else {
        assert_eq!(first.status.code(), Some(3));
        assert!(text(&first.stderr).contains("flac not found"));
    }

    fs::remove_file(&file).unwrap();
    let missing = verify(&[]);
    assert_eq!(missing.status.code(), Some(3));
    assert!(text(&missing.stdout).contains("0 corrupt"));
    assert!(text(&missing.stdout).contains("partial: 1 of 1"));
    assert!(text(&missing.stderr).contains("not verified (missing)"));
}

#[test]
fn backup_and_restore_recover_the_original_metadata() {
    let library = Library::new();
    library.import();
    let backup = library.sandbox.path().join("snapshot.db");
    library.ok(&["backup", library.db(), library.path(&backup)]);
    assert!(
        !library
            .run(&["backup", library.db(), library.path(&backup)])
            .status
            .success()
    );
    library.ok(&["tag", "set", library.db(), SELECT, "rating=2", "--apply"]);
    library.ok(&["restore", library.db(), library.path(&backup)]);
    let report = library.json(&["search", library.db(), "rating:4", "--format", "json"]);
    assert_eq!(report["matches"], 1);
}

#[cfg(feature = "audiobooks")]
#[tokio::test]
async fn play_uses_the_queued_audiobook_and_its_saved_cursor() {
    use conservatory_core::db::{MediaKind, PlaybackCursor, get_audio_state};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let library = Library::new();
    library.import();
    let source = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conservatory-audiobooks/tests/fixtures/single/book.m4b"
    ));
    let report = library.json(&[
        "audiobook",
        "import",
        library.db(),
        library.path(source),
        library.root(),
        "--format",
        "json",
    ]);
    let id = report[0]["book_id"].as_i64().unwrap();
    let worker = spawn_worker(library.db.clone()).unwrap();
    let mut audio = {
        let pool = ReadPool::new(library.db.clone(), 1).unwrap();
        get_audio_state(&pool.open().unwrap()).unwrap()
    };
    audio.output_backend = "null".into();
    worker.set_audio_state(audio).await.unwrap();
    worker
        .replace_queue_mixed(vec![
            (MediaKind::Track, library.track().track_id),
            (MediaKind::Audiobook, id),
        ])
        .await
        .unwrap();
    worker
        .save_playback_state(PlaybackCursor {
            kind: MediaKind::Audiobook,
            track_id: None,
            episode_id: None,
            book_id: Some(id),
            position: 0.1,
            paused: false,
            volume: 100,
            updated_at: 0,
        })
        .await
        .unwrap();
    worker.shutdown_ack().await.unwrap();

    let mut child = library
        .command(&["play", library.db(), library.root(), "--sleep", "item"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            assert!(child.wait().is_ok());
            panic!("CLI playback did not finish");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Playing 2 item(s), starting at #1."),
        "{stdout}"
    );
    assert!(stdout.contains("Resuming at 0.1s."), "{stdout}");
}

/// Quotes, a backslash, a tab, and non-ASCII text: what broke the hand-written
/// JSON and split TSV rows.
const NASTY: &str = "It's \"5\\6\"\tBjörk 日本";

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn json_and_tsv_survive_awkward_titles() {
    let library = Library::new();
    library.import();
    let title = format!("title={NASTY}");
    library.ok(&[
        "tag",
        "set",
        library.db(),
        SELECT,
        &title,
        "--root",
        library.root(),
        "--apply",
    ]);
    assert_eq!(library.track().title, NASTY);
    library.ok(&["organize", library.db(), library.root(), "--apply"]);

    let tsv = library.ok(&["search", library.db(), "format:flac"]);
    let rows: Vec<&str> = tsv.lines().collect();
    assert_eq!(rows.len(), 2, "{tsv}");
    assert_eq!(rows[1].split('\t').count(), 4, "{tsv}");
    assert!(rows[1].contains("It's \"5\\\\6\"\\tBjörk 日本"), "{tsv}");

    let base = ["waveform", library.db(), "--root", library.root(), "--json"];
    let none = library.json(&[&base[..2], &["title:absent"], &base[2..]].concat());
    assert_eq!(none, serde_json::json!([]), "no match is an empty array");
    if Command::new("ffmpeg").arg("-version").output().is_ok() {
        let all = library.json(&[&base[..2], &["format:flac"], &base[2..]].concat());
        assert_eq!(all[0]["path"], library.track().file_path);
        assert!(all[0]["path"].as_str().unwrap().contains("Björk 日本"));
        assert!(!all[0]["peak"].as_array().unwrap().is_empty());
    }
}

#[test]
fn organize_jobs_need_no_root_and_report_in_fields() {
    let library = Library::new();
    library.import();
    let jobs = library.json(&["organize", library.db(), "--jobs", "--format", "json"]);
    assert_eq!(jobs[0]["state"], "completed");
    library.ok(&["organize", library.db(), library.root(), "--jobs"]);
    // Reaches the job itself, which is not in progress.
    let cancel = library.run(&["organize", library.db(), "--cancel-job", "1"]);
    assert!(!cancel.status.success());
    assert!(stderr(&cancel).contains("cancelling job 1"));
    let plain = library.run(&["organize", library.db()]);
    assert_eq!(
        plain.status.code(),
        Some(2),
        "a plain organize needs a root"
    );

    let applied = library.ok(&["organize", library.db(), library.root(), "--apply"]);
    assert_eq!(applied, "job_id\ttracks\tcovers\n2\t0\t0\n");
    let undone = library.ok(&["organize", library.db(), library.root(), "--undo", "2"]);
    assert_eq!(undone, "undid\tcovers\n2\t0\n");
}

#[test]
fn shelf_genre_set_refuses_an_unknown_album() {
    let library = Library::new();
    library.import();
    let missing = library.run(&["shelf-genre-set", library.db(), "999", "Jazz"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("no album with id 999"));
    assert!(missing.stdout.is_empty());
    library.ok(&["shelf-genre-set", library.db(), "1", "Jazz"]);
}

#[test]
fn failed_file_writes_fail_the_command() {
    let mut library = Library::new();
    library.source = library.sandbox.path().join("sample.mp3");
    fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../conservatory-core/tests/fixtures/audio/sample.mp3"
        ),
        &library.source,
    )
    .unwrap();
    library.import();
    let root = ["--root", library.root()];
    let embed = [
        &["embed-tags", library.db(), "format:mp3", "--apply"],
        &root[..],
    ]
    .concat();
    let strip = [&["apestrip", library.db(), "--apply"], &root[..]].concat();
    library.ok(&embed);
    library.ok(&strip);

    fs::remove_file(library.root.join(library.track().file_path)).unwrap();
    let embed = library.run(&embed);
    assert_eq!(embed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&embed.stdout).contains("1 error(s)"));
    let strip = library.run(&[&strip[..], &["--format", "json"]].concat());
    assert_eq!(strip.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&strip.stdout).trim(), "[]");
    assert!(stderr(&strip).contains("1 failed"));
}

#[cfg(feature = "podcasts")]
#[test]
fn a_failed_feed_fails_the_refresh() {
    let library = Library::new();
    library.import();
    let none = library.json(&["podcast", "refresh", library.db(), "--format", "json"]);
    assert_eq!(none, serde_json::json!([]));
    let opml = library.sandbox.path().join("feeds.opml");
    // Port 9 on loopback refuses the connection; nothing leaves the machine.
    fs::write(
        &opml,
        r#"<opml version="2.0"><body><outline type="rss" text="It's down"
            xmlUrl="http://127.0.0.1:9/feed.xml"/></body></opml>"#,
    )
    .unwrap();
    library.ok(&["import-opml", library.db(), library.path(&opml)]);
    let result = library.run(&["podcast", "refresh", library.db(), "--format", "json"]);
    assert_eq!(result.status.code(), Some(1), "{}", stderr(&result));
    let shows: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(shows[0]["title"], "It's down");
    assert_eq!(shows[0]["status"], "failed");
    assert!(!shows[0]["error"].as_str().unwrap().is_empty());
}

#[test]
fn developer_verbs_are_hidden_and_read_the_real_settings() {
    let library = Library::new();
    let help = library.ok(&["--help"]);
    assert!(!help.contains("debug-"), "{help}");
    assert!(!help.lines().any(|l| l.trim_start().starts_with("debug ")));
    library.ok(&["debug", "fixture", library.db()]);
    for verb in ["facets", "paths", "shelf-genre"] {
        library.ok(&["debug", verb, library.db()]);
    }
    let dsp = || library.ok(&["debug", "dsp", library.db()]);
    assert!(dsp().contains("mode=album"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let worker = spawn_worker(library.db.clone()).unwrap();
        let pool = ReadPool::new(library.db.clone(), 1).unwrap();
        let mut state = conservatory_core::db::get_audio_state(&pool.open().unwrap()).unwrap();
        state.replaygain_mode = "track".into();
        state.gapless = false;
        worker.set_audio_state(state).await.unwrap();
        worker.shutdown_ack().await.unwrap();
    });
    let changed = dsp();
    assert!(changed.contains("mode=track"), "{changed}");
    assert!(changed.contains("gapless:      no"), "{changed}");
}

#[cfg(feature = "audiobooks")]
#[test]
fn audiobook_json_is_one_document() {
    let library = Library::new();
    library.import();
    let books = library.sandbox.path().join("books/An Author");
    let m4b = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conservatory-audiobooks/tests/fixtures/single/book.m4b"
    ));
    for (dir, file) in [("One", library.source.as_path()), ("Two", m4b)] {
        fs::create_dir_all(books.join(dir)).unwrap();
        fs::copy(file, books.join(dir).join(file.file_name().unwrap())).unwrap();
    }
    let report = library.json(&[
        "audiobook",
        "import",
        library.db(),
        library.path(books.parent().unwrap()),
        library.root(),
        "--format",
        "json",
    ]);
    assert_eq!(report.as_array().unwrap().len(), 2, "{report}");
    let list = library.json(&["audiobook", "list", library.db(), "--format", "json"]);
    assert_eq!(list.as_array().unwrap().len(), 2, "{list}");
}

#[test]
fn update_previews_applies_and_moves_outside_edits() {
    use conservatory_core::{TagWrite, write_track_tags};

    let library = Library::new();
    library.import();
    let before = library.track();
    let file = library.root.join(&before.file_path);
    let update = |extra: &[&'static str]| -> Vec<&str> {
        let base = [
            "update",
            library.db(),
            "format:flac",
            "--root",
            library.root(),
        ];
        [&base[..], extra].concat()
    };
    let idle = library.json(&update(&["--format", "json"]));
    assert_eq!(idle["unchanged"], 1);

    write_track_tags(
        &file,
        &TagWrite {
            title: "It's new".into(),
            album: Some("Elsewhere".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let dry = library.json(&update(&["--organize", "--format", "json"]));
    let titles: Vec<_> = dry["changed"][0]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .collect();
    assert!(
        titles
            .iter()
            .any(|c| c["field"] == "title" && c["new"] == "It's new")
    );
    let to = dry["moves"][0]["to"].as_str().unwrap().to_string();
    assert!(to.contains("Elsewhere"), "{to}");
    assert_eq!(library.track().title, before.title);
    assert!(file.exists());

    library.ok(&update(&["--apply", "--organize"]));
    let after = library.track();
    assert_eq!(after.title, "It's new");
    assert_eq!(library.root.join(&after.file_path), Path::new(&to));
    assert!(!file.exists() && Path::new(&to).is_file());
    // The move kept the file's state, so nothing is read again.
    assert_eq!(library.json(&update(&["--format", "json"]))["unchanged"], 1);

    // The database's own write-back is not an outside edit either.
    library.ok(&[
        "tag",
        "set",
        library.db(),
        "format:flac",
        "title=Curated",
        "--apply",
    ]);
    library.ok(&[
        "embed-tags",
        library.db(),
        "format:flac",
        "--root",
        library.root(),
        "--apply",
    ]);
    assert_eq!(library.json(&update(&["--format", "json"]))["unchanged"], 1);

    fs::remove_file(&to).unwrap();
    let gone = library.ok(&update(&["--apply"]));
    assert!(gone.contains("missing: "), "{gone}");
    assert_eq!(library.track().title, "Curated");
}
