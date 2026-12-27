//! Reconciling outside tag edits (issue #51), against real files.

use std::path::{Path, PathBuf};

use conservatory_core::db::{
    Album, Connection, ReadPool, Track, WorkerHandle, get_album, get_artist, get_track, get_tracks,
    library_counts, spawn_worker, track_render_rows, writeback_rows,
};
use conservatory_core::mover::{MoveMode, organize_ops};
use conservatory_core::rescan::{self, RescanPlan};
use conservatory_core::{
    Credit, CreditRole, ImportOptions, TagWrite, TrackEdit, import_folder, read_track,
    write_track_tags,
};
use tempfile::{TempDir, tempdir};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/audio")
        .join(name)
}

struct Lib {
    dir: TempDir,
    root: PathBuf,
    worker: WorkerHandle,
    pool: ReadPool,
}

fn tags(title: &str, n: u32) -> TagWrite {
    TagWrite {
        title: title.into(),
        track_artist: Some("Bjork".into()),
        album: Some("Homogenic".into()),
        year: Some(1997),
        track_no: Some(n),
        genres: vec!["Electronic".into()],
        ..Default::default()
    }
}

impl Lib {
    /// Import one file per entry, tagged as given.
    async fn new(ext: &str, files: &[TagWrite]) -> Self {
        let dir = tempdir().unwrap();
        let src = dir.path().join("in");
        std::fs::create_dir_all(&src).unwrap();
        for (i, t) in files.iter().enumerate() {
            let path = src.join(format!("{i}.{ext}"));
            std::fs::copy(fixture(&format!("sample.{ext}")), &path).unwrap();
            write_track_tags(&path, t).unwrap();
        }
        let db = dir.path().join("library.db");
        let worker = spawn_worker(db.clone()).unwrap();
        let pool = ReadPool::new(db, 2).unwrap();
        let root = dir.path().join("library");
        let report = import_folder(
            &worker,
            &pool,
            &src,
            &ImportOptions {
                library_root: root.clone(),
                mode: MoveMode::Copy,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.tracks, files.len(), "{report:?}");
        Self {
            dir,
            root,
            worker,
            pool,
        }
    }

    fn conn(&self) -> rusqlite::Connection {
        self.pool.open().unwrap()
    }

    /// The library's tracks in track-number order.
    fn tracks(&self) -> Vec<Track> {
        let conn = self.conn();
        let ids: Vec<i64> = track_render_rows(&conn)
            .unwrap()
            .iter()
            .map(|r| r.track_id)
            .collect();
        let mut tracks = get_tracks(&conn, &ids).unwrap();
        tracks.sort_by_key(|t| t.track_no);
        tracks
    }

    fn album(&self, track: &Track) -> Album {
        let id = self.track(track.id).album_id.unwrap();
        get_album(&self.conn(), id).unwrap().unwrap()
    }

    fn album_artist(&self, track: &Track) -> String {
        let id = self.album(track).album_artist_id.unwrap();
        get_artist(&self.conn(), id).unwrap().unwrap().name
    }

    fn track(&self, id: i64) -> Track {
        get_track(&self.conn(), id).unwrap().unwrap()
    }

    /// Rewrite a managed file's tags the way another program would.
    fn edit(&self, track: &Track, change: impl FnOnce(&mut TagWrite)) {
        let path = self.root.join(&track.file_path);
        let d = read_track(&path).unwrap();
        let mut t = TagWrite {
            title: d.title.unwrap_or_default(),
            track_artist: d.artist,
            album: d.album,
            album_artist: d.album_artist,
            year: d.year,
            track_no: d.track_no,
            disc_no: d.disc_no,
            genres: d.genres,
            credits: d.credits,
            ..Default::default()
        };
        change(&mut t);
        write_track_tags(&path, &t).unwrap();
    }

    fn plan(&self, force: bool) -> RescanPlan {
        let ids: Vec<i64> = self.tracks().iter().map(|t| t.id).collect();
        rescan::plan(&self.conn(), &self.root, &ids, force).unwrap()
    }

    async fn update(&self) -> RescanPlan {
        let plan = self.plan(false);
        self.worker.apply_rescan(&plan).await.unwrap();
        plan
    }
}

fn fields(plan: &RescanPlan) -> Vec<&'static str> {
    let mut f: Vec<_> = plan
        .changed
        .iter()
        .flat_map(|c| c.changes.iter().map(|x| x.field))
        .collect();
    f.sort_unstable();
    f.dedup();
    f
}

fn fts(conn: &Connection, word: &str) -> usize {
    conservatory_core::db::fts_rank(conn, word).unwrap().len()
}

#[tokio::test]
async fn an_outside_edit_updates_the_row_and_keeps_curated_fields() {
    let lib = Lib::new("flac", &[tags("Hunter", 1), tags("Joga", 2)]).await;
    let [one, two] = &lib.tracks()[..] else {
        panic!()
    };
    lib.worker
        .update_track(
            two.id,
            TrackEdit {
                rating: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    lib.worker
        .increment_play_count(two.id, 1_700_000_000)
        .await
        .unwrap();
    lib.worker
        .set_album_shelf_genre(one.album_id.unwrap(), "Curated".into())
        .await
        .unwrap();
    let list = lib
        .worker
        .create_playlist(
            "Mix".into(),
            conservatory_core::db::PlaylistKind::Static,
            None,
            None,
            None,
            0,
        )
        .await
        .unwrap();
    lib.worker
        .append_playlist_tracks(list, vec![two.id])
        .await
        .unwrap();

    // Nothing touched since the import: no tag is read.
    let idle = lib.plan(false);
    assert_eq!((idle.unchanged, idle.changed.len()), (2, 0));

    lib.edit(two, |t| {
        t.title = "Jóga".into();
        t.track_no = Some(7);
        t.genres = vec!["Art Pop".into(), "Electronic".into()];
        t.credits = vec![Credit {
            role: CreditRole::Composer,
            name: "Sjón".into(),
        }];
    });
    let dry = lib.plan(false);
    assert_eq!(fields(&dry), ["composer", "genres", "title", "track"]);
    assert_eq!(dry.unchanged, 1);
    assert_eq!(lib.track(two.id).title, "Joga", "a plan writes nothing");

    lib.update().await;
    let after = lib.track(two.id);
    assert_eq!((after.title.as_str(), after.track_no), ("Jóga", Some(7)));
    assert_eq!((after.rating, after.play_count), (4, 1));
    assert!(after.last_played.is_some());
    assert_eq!(after.album_id, two.album_id);
    assert_eq!(lib.album(two).shelf_genre.as_deref(), Some("Curated"));
    let conn = lib.conn();
    let row = writeback_rows(&conn, &[two.id]).unwrap().remove(0);
    assert_eq!(row.genres, ["Art Pop", "Electronic"]);
    assert_eq!(row.credits[0].name, "Sjón");
    assert_eq!(
        conservatory_core::db::static_playlist_track_ids(&conn, list).unwrap(),
        [two.id]
    );

    let again = lib.plan(false);
    assert_eq!((again.unchanged, again.changed.len()), (2, 0));
    let forced = lib.plan(true);
    assert_eq!((forced.in_sync, forced.unchanged), (2, 0), "{forced:?}");
}

#[tokio::test]
async fn full_text_search_finds_the_new_values() {
    let lib = Lib::new("flac", &[tags("Hunter", 1)]).await;
    let track = lib.tracks().remove(0);
    lib.edit(&track, |t| {
        t.title = "Unravel".into();
        t.album = Some("Vespertine".into());
    });
    lib.update().await;
    let conn = lib.conn();
    assert_eq!((fts(&conn, "unravel"), fts(&conn, "vespertine")), (1, 1));
    assert_eq!((fts(&conn, "hunter"), fts(&conn, "homogenic")), (0, 0));
}

#[tokio::test]
async fn retagging_a_whole_album_keeps_its_row() {
    let lib = Lib::new("flac", &[tags("Hunter", 1), tags("Joga", 2)]).await;
    let tracks = lib.tracks();
    // No album-artist tag: the album follows the artist its tracks share.
    for t in &tracks {
        lib.edit(t, |t| {
            t.track_artist = Some("Björk".into());
            t.album = Some("Homogenic (Remaster)".into());
            t.year = Some(2006);
        });
    }
    let plan = lib.update().await;
    assert_eq!(fields(&plan), ["album", "albumartist", "artist", "year"]);
    let album = lib.album(&tracks[0]);
    assert_eq!(Some(album.id), tracks[0].album_id, "edited in place");
    assert_eq!(lib.album(&tracks[1]).id, album.id);
    assert_eq!(album.title, "Homogenic (Remaster)");
    assert_eq!(album.year, Some(2006));
    assert_eq!(lib.album_artist(&tracks[0]), "Björk");
    assert_eq!(library_counts(&lib.conn()).unwrap().albums, 1);
    assert_eq!(lib.plan(true).in_sync, 2);
}

#[tokio::test]
async fn one_retagged_track_leaves_the_rest_of_the_album_alone() {
    let lib = Lib::new(
        "flac",
        &[tags("Hunter", 1), tags("Joga", 2), tags("Bachelorette", 3)],
    )
    .await;
    let tracks = lib.tracks();
    lib.worker
        .set_album_shelf_genre(tracks[0].album_id.unwrap(), "Curated".into())
        .await
        .unwrap();

    // A guest artist and a differing year say nothing about the album.
    lib.edit(&tracks[1], |t| {
        t.track_artist = Some("Bjork & Guest".into());
        t.year = Some(2020);
    });
    let plan = lib.update().await;
    assert_eq!(fields(&plan), ["artist"]);
    assert_eq!(lib.album(&tracks[1]).year, Some(1997));
    assert_eq!(lib.album_artist(&tracks[1]), "Bjork");

    // Another album title moves only that track, shelf genre included.
    lib.edit(&tracks[2], |t| t.album = Some("Singles".into()));
    lib.update().await;
    let moved = lib.album(&tracks[2]);
    assert_eq!(moved.title, "Singles");
    assert_eq!(moved.shelf_genre.as_deref(), Some("Curated"));
    assert_eq!(lib.album(&tracks[0]).title, "Homogenic");
    assert_eq!(lib.album(&tracks[1]).id, lib.album(&tracks[0]).id);

    // The others follow one at a time into the same album.
    for t in &tracks[..2] {
        lib.edit(t, |t| t.album = Some("Singles".into()));
        lib.update().await;
        assert_eq!(lib.album(t).id, moved.id);
    }
    assert_eq!(lib.plan(true).changed.len(), 0);
}

#[tokio::test]
async fn an_absent_tag_clears_nothing() {
    let lib = Lib::new("flac", &[tags("Hunter", 1)]).await;
    let track = lib.tracks().remove(0);
    lib.edit(&track, |t| {
        *t = TagWrite {
            title: "Hunter".into(),
            ..Default::default()
        }
    });
    let plan = lib.update().await;
    assert_eq!((plan.in_sync, plan.changed.len()), (1, 0), "{plan:?}");
    assert_eq!(lib.track(track.id).track_no, Some(1));
    assert_eq!(lib.album(&track).year, Some(1997));
}

#[tokio::test]
async fn a_shortened_mp3_list_is_not_an_edit() {
    let lib = Lib::new("mp3", &[tags("Hunter", 1)]).await;
    let track = lib.tracks().remove(0);
    lib.worker
        .set_track_genres(track.id, vec!["Electronic".into(), "Art Pop".into()])
        .await
        .unwrap();
    assert_eq!(lib.plan(true).changed.len(), 0);
    lib.edit(&track, |t| t.genres = vec!["Trip Hop".into()]);
    assert_eq!(fields(&lib.plan(false)), ["genres"]);
}

#[tokio::test]
async fn without_a_recorded_state_a_difference_is_held() {
    let lib = Lib::new("flac", &[tags("Hunter", 1), tags("Joga", 2)]).await;
    let tracks = lib.tracks();
    // As a library from before migration 0025, with an edit never embedded.
    rusqlite::Connection::open(lib.dir.path().join("library.db"))
        .unwrap()
        .execute(
            "UPDATE tracks SET file_size = NULL, file_mtime_ns = NULL",
            [],
        )
        .unwrap();
    lib.worker
        .update_track(
            tracks[0].id,
            TrackEdit {
                title: Some("Curated title".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let plan = lib.update().await;
    assert_eq!(
        (plan.held.len(), plan.in_sync, plan.changed.len()),
        (1, 1, 0)
    );
    assert_eq!(lib.track(tracks[0].id).title, "Curated title");

    // The agreeing file is recorded now; the held one stays held until forced.
    let next = lib.plan(false);
    assert_eq!((next.held.len(), next.unchanged), (1, 1));
    let forced = lib.plan(true);
    lib.worker.apply_rescan(&forced).await.unwrap();
    assert_eq!(lib.track(tracks[0].id).title, "Hunter");
    assert_eq!(lib.plan(false).unchanged, 2);
}

#[tokio::test]
async fn our_own_writes_are_not_outside_edits_and_never_hide_one() {
    let lib = Lib::new("flac", &[tags("Hunter", 1)]).await;
    let track = lib.tracks().remove(0);
    let path = &track.file_path;

    let recorded = rescan::is_recorded(&lib.pool, &lib.root, path).unwrap();
    assert!(recorded);
    lib.edit(&track, |t| t.disc_no = Some(1));
    rescan::record_own_write(&lib.worker, &lib.pool, &lib.root, path, recorded)
        .await
        .unwrap();
    assert_eq!(lib.plan(false).unchanged, 1);

    lib.edit(&track, |t| t.title = "Outside".into());
    let recorded = rescan::is_recorded(&lib.pool, &lib.root, path).unwrap();
    assert!(!recorded);
    lib.edit(&track, |t| t.disc_no = Some(2));
    rescan::record_own_write(&lib.worker, &lib.pool, &lib.root, path, recorded)
        .await
        .unwrap();
    assert_eq!(fields(&lib.plan(false)), ["disc", "title"]);
}

#[tokio::test]
async fn missing_and_unreadable_files_are_reported_and_kept() {
    let lib = Lib::new("flac", &[tags("Hunter", 1), tags("Joga", 2)]).await;
    let tracks = lib.tracks();
    std::fs::remove_file(lib.root.join(&tracks[0].file_path)).unwrap();
    std::fs::write(lib.root.join(&tracks[1].file_path), b"not audio").unwrap();
    let plan = lib.update().await;
    assert_eq!(plan.missing, [tracks[0].file_path.clone()]);
    assert_eq!(plan.unreadable.len(), 1);
    assert_eq!(library_counts(&lib.conn()).unwrap().tracks, 2);

    let ids = [tracks[0].id];
    let unmounted = rescan::plan(&lib.conn(), &lib.dir.path().join("gone"), &ids, false);
    assert!(unmounted.is_err(), "an absent root is not a missing file");
}

#[tokio::test]
async fn the_projected_paths_are_the_ones_the_update_renders() {
    let lib = Lib::new(
        "flac",
        &[tags("Hunter", 1), tags("Joga", 2), tags("Pluto", 3)],
    )
    .await;
    let tracks = lib.tracks();
    lib.edit(&tracks[0], |t| t.title = "Hunter (Live)".into());
    lib.edit(&tracks[1], |t| t.album = Some("Singles".into()));
    let render = |rows: &[_]| -> Vec<_> {
        organize_ops(rows, &lib.root, None)
            .into_iter()
            .map(|op| (op.track_id, op.dst))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .collect()
    };
    let plan = lib.plan(false);
    let mut projected = track_render_rows(&lib.conn()).unwrap();
    assert_eq!(plan.affected_tracks(&projected).len(), 2);
    plan.project(&mut projected);
    let projected = render(&projected);
    lib.worker.apply_rescan(&plan).await.unwrap();
    assert_eq!(render(&track_render_rows(&lib.conn()).unwrap()), projected);
}
