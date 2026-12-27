//! Integrity verification against real `flac` / `ffmpeg` (availability-gated)
//! and the path-keyed results table through the single-writer worker.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use conservatory_core::db::{
    ReadPool, VerifyResultRow, corrupt_or_suspect, read_verify_results, spawn_worker,
};
use conservatory_core::verify::{
    Decoder, Outcome, VerifyVerdict, check_file, ffmpeg_available, flac_available,
};
use conservatory_core::verify_run::{Evidence, VerifyOptions, VerifyReport, verify_selection};
use conservatory_core::{TagWrite, write_track_tags};
use tempfile::{TempDir, tempdir};

const LIMIT: Duration = Duration::from_secs(60);
const STRICT: VerifyOptions = VerifyOptions {
    force: false,
    receipts: true,
    timeout: None,
};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/audio")
        .join(name)
}

fn have(tool: bool) -> bool {
    if !tool {
        eprintln!("skipping: the decoder is not on PATH");
    }
    tool
}

/// A library of files with the results table held in memory.
struct Files {
    dir: TempDir,
    items: Vec<(String, Option<String>)>,
    stored: HashMap<String, VerifyResultRow>,
}

impl Files {
    fn new(names: &[&str]) -> Self {
        let dir = tempdir().unwrap();
        for n in names {
            fs::copy(fixture(n), dir.path().join(n)).unwrap();
        }
        Self {
            dir,
            items: names.iter().map(|n| (n.to_string(), None)).collect(),
            stored: HashMap::new(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn verify(&mut self, opts: VerifyOptions) -> VerifyReport {
        let r = verify_selection(self.dir.path(), &self.items, &self.stored, opts, 1_000);
        for row in &r.rows {
            self.stored.insert(row.file_path.clone(), row.clone());
        }
        r
    }

    fn one(&mut self, opts: VerifyOptions) -> (Outcome, Evidence) {
        let r = self.verify(opts);
        (r.files[0].outcome, r.files[0].evidence)
    }
}

/// Damage the audio in place, keeping the size and the mtime.
fn corrupt_quietly(path: &Path) {
    let mtime = fs::metadata(path).unwrap().modified().unwrap();
    let mut data = fs::read(path).unwrap();
    // The fixture is mostly padding; the audio frames are at the very end.
    let at = data.len() - 40;
    for b in &mut data[at..at + 32] {
        *b ^= 0xff;
    }
    fs::write(path, data).unwrap();
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(mtime).unwrap();
}

const OK: Outcome = Outcome::Checked(VerifyVerdict::Ok);
const CORRUPT: Outcome = Outcome::Checked(VerifyVerdict::Corrupt);

#[test]
fn flac_clean_passes_and_truncated_is_corrupt() {
    if !have(flac_available()) {
        return;
    }
    let dir = tempdir().unwrap();
    let src = fixture("sample.flac");
    assert_eq!(check_file(&src, Decoder::Flac, LIMIT).0, OK);

    let data = fs::read(&src).unwrap();
    let bad = dir.path().join("bad.flac");
    fs::write(&bad, &data[..data.len() / 2]).unwrap();
    let (outcome, detail) = check_file(&bad, Decoder::Flac, LIMIT);
    assert_eq!(outcome, CORRUPT);
    assert!(detail.is_some(), "a corrupt verdict carries a detail line");
}

#[test]
fn ffmpeg_clean_mp3_passes() {
    if have(ffmpeg_available()) {
        assert_eq!(
            check_file(&fixture("sample.mp3"), Decoder::Ffmpeg, LIMIT).0,
            OK
        );
    }
}

#[test]
fn files_that_cannot_be_read_are_not_corrupt() {
    let mut lib = Files::new(&["sample.flac", "sample.mp3"]);
    fs::remove_file(lib.path("sample.flac")).unwrap();
    fs::remove_file(lib.path("sample.mp3")).unwrap();
    fs::create_dir(lib.path("sample.mp3")).unwrap();
    let r = lib.verify(VerifyOptions::default());
    assert_eq!(r.files[0].outcome, Outcome::Missing);
    assert_eq!(r.files[1].outcome, Outcome::Unreadable);
    assert_eq!((r.corrupt(), r.verified(), r.complete()), (0, 0, false));
    assert!(r.rows.is_empty(), "an unknown result is never stored");
}

#[test]
fn a_permission_error_is_unreadable() {
    let mut lib = Files::new(&["sample.flac"]);
    let path = lib.path("sample.flac");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&path).is_ok() {
        return; // running as root
    }
    if have(flac_available()) {
        assert_eq!(lib.one(VerifyOptions::default()).0, Outcome::Unreadable);
    }
    assert_eq!(lib.one(STRICT).0, Outcome::Unreadable);
}

#[test]
fn an_edit_that_keeps_size_and_mtime_is_checked_again() {
    if !have(flac_available()) {
        return;
    }
    let mut lib = Files::new(&["sample.flac"]);
    let plain = VerifyOptions::default();
    assert_eq!(lib.one(plain), (OK, Evidence::Decoded));
    assert_eq!(lib.one(plain), (OK, Evidence::Cache));

    corrupt_quietly(&lib.path("sample.flac"));
    let r = lib.verify(plain);
    assert_eq!(r.files[0].outcome, CORRUPT);
    assert_eq!((r.files[0].evidence, r.stale), (Evidence::Decoded, 1));
}

#[test]
fn strict_accepts_only_a_matching_digest() {
    if !have(flac_available()) {
        return;
    }
    let mut lib = Files::new(&["sample.flac"]);
    // A cached verdict has no digest, so strict decodes.
    lib.verify(VerifyOptions::default());
    assert_eq!(lib.one(STRICT), (OK, Evidence::Decoded));
    // The same bytes under new times: only strict can still vouch for them.
    let path = lib.path("sample.flac");
    fs::write(&path, fs::read(&path).unwrap()).unwrap();
    assert_eq!(lib.one(STRICT), (OK, Evidence::Receipt));
    assert_eq!(
        lib.one(VerifyOptions {
            force: true,
            ..STRICT
        }),
        (OK, Evidence::Decoded)
    );

    // A forged row that matches every timestamp but not the bytes.
    corrupt_quietly(&path);
    let digest = lib.stored["sample.flac"].sha256.clone();
    lib.verify(VerifyOptions::default());
    let row = lib.stored.get_mut("sample.flac").unwrap();
    row.verdict = VerifyVerdict::Ok;
    row.sha256 = digest;
    assert_eq!(lib.one(VerifyOptions::default()), (OK, Evidence::Cache));
    assert_eq!(lib.one(STRICT), (CORRUPT, Evidence::Decoded));
}

#[test]
fn a_retag_is_stale_but_clean() {
    if !have(flac_available()) {
        return;
    }
    let mut lib = Files::new(&["sample.flac"]);
    lib.verify(STRICT);
    let path = lib.path("sample.flac");
    let tags = TagWrite {
        title: "Another Title".into(),
        ..Default::default()
    };
    write_track_tags(&path, &tags).unwrap();
    let r = lib.verify(STRICT);
    assert_eq!(r.files[0].outcome, OK);
    assert_eq!((r.files[0].evidence, r.stale), (Evidence::Decoded, 1));
}

#[test]
fn another_decoder_version_or_profile_or_an_old_row_is_stale() {
    if !have(flac_available()) {
        return;
    }
    let mut lib = Files::new(&["sample.flac"]);
    for opts in [VerifyOptions::default(), STRICT] {
        lib.verify(opts);
        let good = lib.stored["sample.flac"].clone();
        let version = VerifyResultRow {
            tool_version: Some("flac 0.1".into()),
            ..good.clone()
        };
        let profile = VerifyResultRow {
            profile: Some("flac-test/0".into()),
            ..good.clone()
        };
        let before_0024 = VerifyResultRow {
            file_mtime_ns: None,
            file_ctime_ns: None,
            tool: None,
            tool_version: None,
            profile: None,
            sha256: None,
            ..good
        };
        for row in [version, profile, before_0024] {
            lib.stored.insert("sample.flac".into(), row);
            let r = lib.verify(opts);
            assert_eq!((r.files[0].evidence, r.stale), (Evidence::Decoded, 1));
        }
    }
}

/// The scenarios that need a different `PATH` rerun this binary as a child, so
/// no other test sees the change.
#[test]
fn decoder_failures_are_not_corruption() {
    let bin = tempdir().unwrap();
    let script = |body: &str| {
        let path = bin.path().join("flac");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let run = |expect: &str| {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_with_a_fake_decoder", "--ignored"])
            .env("PATH", bin.path())
            .env("EXPECT", expect)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{expect}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    run("decoder_unavailable");
    // Answers the version check, then disappears before the first file.
    script("[ \"$1\" = --version ] && { echo flac 9; exec /bin/rm \"$0\"; }");
    run("decoder_unavailable");
    script("[ \"$1\" = --version ] && { echo flac 9; exit; }; exec /bin/sleep 30");
    run("timeout");
    script("[ \"$1\" = --version ] && { echo flac 9; exit; }; kill -SEGV $$");
    run("decoder_error");
    script("[ \"$1\" = --version ] && { echo flac 9; exit; }; echo x >> \"$4\"");
    run("changed");
    script("[ \"$1\" = --version ] && { echo flac 9; exit; }; echo 'MD5 mismatch' >&2; exit 1");
    run("corrupt");
}

#[test]
#[ignore = "run by decoder_failures_are_not_corruption with a fake PATH"]
fn child_with_a_fake_decoder() {
    let Ok(expect) = std::env::var("EXPECT") else {
        return;
    };
    let mut lib = Files::new(&["sample.flac"]);
    let r = lib.verify(VerifyOptions {
        timeout: Some(Duration::from_secs(1)),
        ..STRICT
    });
    assert_eq!(r.files[0].outcome.as_str(), expect);
    assert_eq!(r.rows.len(), usize::from(expect == "corrupt"));
}

#[test]
fn the_manifest_states_scope_evidence_and_limits() {
    let mut lib = Files::new(&["sample.flac"]);
    lib.items.push(("gone.flac".into(), None));
    let m = lib.verify(STRICT).manifest("album:x", 0);
    assert_eq!(m["schema"], "conservatory.verification/1");
    assert_eq!(m["created_at"], "1970-01-01T00:00:00+00:00");
    assert_eq!(m["scope"]["query"], "album:x");
    assert_eq!(m["scope"]["selected"], 2);
    assert_eq!(m["scope"]["complete"], false);
    assert_eq!(m["checks"][0]["profile"], "flac-test/1");
    assert!(!m["limits"].as_array().unwrap().is_empty());
    assert_eq!(m["files"][1]["path"], "gone.flac");
    assert_eq!(m["files"][1]["outcome"], "missing");
    assert!(m["files"][1]["sha256"].is_null());
    if flac_available() {
        assert_eq!(m["files"][0]["evidence"], "decoded");
        assert_eq!(m["files"][0]["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(m["scope"]["verified"], 1);
    }
}

#[tokio::test]
async fn results_round_trip_and_overwrite() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("library.db");
    let worker = spawn_worker(db.clone()).unwrap();
    let row = VerifyResultRow {
        file_path: "Music/X/Album/01.flac".to_string(),
        file_size: 100,
        file_mtime: 5,
        file_mtime_ns: Some(5_000_000_001),
        file_ctime_ns: Some(5_000_000_002),
        verdict: VerifyVerdict::Corrupt,
        detail: Some("ERROR while decoding".to_string()),
        checked_at: 9,
        tool: Some("flac".into()),
        tool_version: Some("flac 1.5.0".into()),
        profile: Some("flac-test/1".into()),
        sha256: Some("ab".repeat(32)),
    };
    let pool = ReadPool::new(db, 2).unwrap();
    let read = || {
        let conn = pool.open().unwrap();
        let mut map = read_verify_results(&conn, std::slice::from_ref(&row.file_path)).unwrap();
        (
            map.remove(&row.file_path).unwrap(),
            corrupt_or_suspect(&conn).unwrap().len(),
        )
    };
    worker
        .upsert_verify_results(vec![row.clone()])
        .await
        .unwrap();
    assert_eq!(read(), (row.clone(), 1));

    // Checked again after a fix: every column is replaced, the digest included.
    let fixed = VerifyResultRow {
        file_size: 200,
        file_mtime_ns: Some(6_000_000_000),
        file_ctime_ns: Some(6_000_000_000),
        verdict: VerifyVerdict::Ok,
        detail: None,
        checked_at: 10,
        tool_version: Some("flac 2".into()),
        profile: Some("flac-test/2".into()),
        sha256: None,
        ..row.clone()
    };
    worker
        .upsert_verify_results(vec![fixed.clone()])
        .await
        .unwrap();
    assert_eq!(read(), (fixed, 0));
    worker.shutdown_ack().await.unwrap();
}
