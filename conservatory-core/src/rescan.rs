//! Bring tags edited outside Conservatory back into the database (issue #51,
//! spec §5.5): the `update` verb.
//!
//! [`plan`] is read-only. It stats each selected file, skips those that still
//! match the state recorded for their row, re-reads the rest, and lists what
//! differs. The worker applies a plan in one transaction.
//!
//! Three rules keep this from damaging curated data:
//!
//! - Ratings, play counts, stars, playlists, and shelf genres are never touched.
//!   An album split off another one inherits its shelf genre.
//! - A tag the file lacks changes nothing. Absence is common (an untagged album
//!   artist is derived at import) and is not a request to clear a value.
//! - A file with no recorded state is *held* when it differs, because nothing
//!   says which side is newer. `force` accepts the file's side.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::db::models::{Album, Track};
use crate::db::{
    ReadPool, TrackRenderRow, WorkerHandle, WritebackRow, album_tracks, artist_id_by_sort,
    file_state_at, file_states, get_album, get_artist, get_tracks, matched_album, track_id_by_path,
    writeback_rows, writes,
};
use crate::errors::{Error, Result};
use crate::import::resolve::{AlbumGroup, ArtistName, decide_album_artist, track_artist};
use crate::mover::identity::FileIdentity;
use crate::names::derive_sort_name;
use crate::tags::{Credit, CreditRole, TrackDraft, read_track};

/// The size and modification time a track row was last read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileState {
    pub size: i64,
    pub mtime_ns: i64,
}

impl FileState {
    pub fn of(path: &Path) -> io::Result<Self> {
        let id = FileIdentity::stat(path)?;
        Ok(Self {
            size: id.size,
            mtime_ns: id.mtime_ns,
        })
    }
}

/// One field that differs: the database's value and the file's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldChange {
    pub field: &'static str,
    pub old: String,
    pub new: String,
}

/// One file whose tags differ from its row.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub track_id: i64,
    pub file_path: String,
    pub changes: Vec<FieldChange>,
}

/// What a scan of the selected files found.
#[derive(Debug, Default)]
pub struct RescanPlan {
    /// Files that match their recorded state; their tags were not read.
    pub unchanged: usize,
    /// Files that were read and agree with the database.
    pub in_sync: usize,
    pub changed: Vec<FileChange>,
    /// Files that differ but have no recorded state. Never applied.
    pub held: Vec<FileChange>,
    pub missing: Vec<String>,
    pub unreadable: Vec<(String, String)>,
    pub(crate) batch: RescanBatch,
}

/// The writes behind a plan.
#[derive(Debug, Clone, Default)]
pub(crate) struct RescanBatch {
    albums: Vec<AlbumChange>,
    tracks: Vec<TrackUpdate>,
    /// `(track id, state)` for every file read and not held.
    states: Vec<(i64, FileState)>,
}

/// Track-level values to write; `None` leaves the column alone.
#[derive(Debug, Clone, Default)]
struct TrackUpdate {
    track_id: i64,
    title: Option<String>,
    artist: Option<ArtistName>,
    track_no: Option<u32>,
    disc_no: Option<u32>,
    duration: Option<f64>,
    bitrate: Option<u32>,
    sample_rate: Option<u32>,
    replaygain_track: Option<f64>,
    replaygain_album: Option<f64>,
    genres: Option<Vec<String>>,
    credits: Vec<(CreditRole, Vec<String>)>,
}

#[derive(Debug, Clone)]
enum AlbumChange {
    /// The album keeps its row, so everything curated on it stays.
    Edit {
        album_id: i64,
        title: Option<String>,
        artist: Option<ArtistName>,
        year: Option<i32>,
    },
    /// These tracks now belong to another album, existing or new.
    Move {
        from: i64,
        track_ids: Vec<i64>,
        title: String,
        artist: Option<ArtistName>,
        year: Option<i32>,
        shelf_genre: Option<String>,
    },
}

/// An album's identity: title and album-artist sort name.
type AlbumKey = (String, Option<String>);

/// A re-read file that is allowed to change the database.
struct Candidate {
    row: WritebackRow,
    album_id: Option<i64>,
    draft: TrackDraft,
    changes: Vec<FieldChange>,
    update: TrackUpdate,
}

/// Compare the files behind `ids` with their rows. Reads only.
pub fn plan(conn: &Connection, root: &Path, ids: &[i64], force: bool) -> Result<RescanPlan> {
    // An unmounted library must not read as every file missing.
    if !root.is_dir() {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("library root {} is not a directory", root.display()),
        )));
    }
    let mut rows = writeback_rows(conn, ids)?;
    rows.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    let tracks: HashMap<i64, Track> = get_tracks(conn, ids)?
        .into_iter()
        .map(|t| (t.id, t))
        .collect();
    let states = file_states(conn)?;

    let mut out = RescanPlan::default();
    let mut candidates = Vec::new();
    for row in rows {
        let path = root.join(&row.file_path);
        // Stat before reading: a write in between leaves a state that does not
        // match, so the next run reads the file again.
        let state = match FileState::of(&path) {
            Ok(state) => state,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                out.missing.push(row.file_path);
                continue;
            }
            Err(e) => {
                out.unreadable.push((row.file_path, e.to_string()));
                continue;
            }
        };
        let recorded = states.get(&row.track_id);
        if !force && recorded == Some(&state) {
            out.unchanged += 1;
            continue;
        }
        let draft = match read_track(&path) {
            Ok(draft) => draft,
            Err(e) => {
                out.unreadable.push((row.file_path, e.to_string()));
                continue;
            }
        };
        let Some(track) = tracks.get(&row.track_id) else {
            continue;
        };
        let (changes, update) = compare_track(&row, track, &draft);
        if !force && recorded.is_none() {
            let changes = [changes.clone(), album_differences(&row, &draft)].concat();
            if !changes.is_empty() {
                out.held.push(FileChange {
                    track_id: row.track_id,
                    file_path: row.file_path,
                    changes,
                });
                continue;
            }
        }
        out.batch.states.push((row.track_id, state));
        candidates.push(Candidate {
            album_id: track.album_id,
            row,
            draft,
            changes,
            update,
        });
    }

    let mut by_album: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (i, c) in candidates.iter().enumerate() {
        if let Some(album_id) = c.album_id
            && (c.update.artist.is_some() || !album_differences(&c.row, &c.draft).is_empty())
        {
            by_album.entry(album_id).or_default().push(i);
        }
    }
    for (album_id, members) in by_album {
        plan_album(
            conn,
            root,
            album_id,
            &members,
            &mut candidates,
            &mut out.batch.albums,
        )?;
    }

    for c in candidates {
        if c.changes.is_empty() {
            out.in_sync += 1;
            continue;
        }
        out.batch.tracks.push(c.update);
        out.changed.push(FileChange {
            track_id: c.row.track_id,
            file_path: c.row.file_path,
            changes: c.changes,
        });
    }
    Ok(out)
}

/// Compare the fields a track owns by itself.
fn compare_track(
    row: &WritebackRow,
    track: &Track,
    draft: &TrackDraft,
) -> (Vec<FieldChange>, TrackUpdate) {
    let mut changes = Vec::new();
    let mut update = TrackUpdate {
        track_id: row.track_id,
        ..Default::default()
    };
    let mut note = |field, old: String, new: String| changes.push(FieldChange { field, old, new });

    if let Some(title) = draft.title.as_ref().filter(|t| **t != row.title) {
        note("title", row.title.clone(), title.clone());
        update.title = Some(title.clone());
    }
    if let Some(artist) = track_artist(draft).filter(|a| {
        !same_artist(
            a,
            row.track_artist.as_deref(),
            row.track_artist_sort.as_deref(),
        )
    }) {
        note(
            "artist",
            row.track_artist.clone().unwrap_or_default(),
            artist.name.clone(),
        );
        update.artist = Some(artist);
    }
    macro_rules! number {
        ($field:literal, $slot:ident, $old:expr) => {
            if let Some(new) = draft.$slot
                && $old != Some(new)
            {
                note($field, show($old), new.to_string());
                update.$slot = Some(new);
            }
        };
    }
    number!("track", track_no, row.track_no);
    number!("disc", disc_no, row.disc_no);

    // Single-valued ID3v2 frames cannot carry a longer list, so a file holding
    // one of the database's several values is the write-back's own shortening.
    let shortened = |file: &BTreeSet<String>, db: &BTreeSet<String>| {
        matches!(row.format.as_deref(), Some("mp3" | "aac"))
            && file.len() == 1
            && file.is_subset(db)
    };
    let genres: BTreeSet<String> = draft.genres.iter().cloned().collect();
    let db_genres: BTreeSet<String> = row.genres.iter().cloned().collect();
    if !genres.is_empty() && genres != db_genres && !shortened(&genres, &db_genres) {
        note("genres", join(&db_genres), join(&genres));
        update.genres = Some(genres.into_iter().collect());
    }
    for (role, field) in [
        (CreditRole::Composer, "composer"),
        (CreditRole::Performer, "performer"),
        (CreditRole::Producer, "producer"),
    ] {
        let sorts = |credits: &[Credit]| -> BTreeSet<String> {
            names(credits, role).map(|n| derive_sort_name(n)).collect()
        };
        let (file, db) = (sorts(&draft.credits), sorts(&row.credits));
        if !file.is_empty() && file != db && !shortened(&file, &db) {
            let list = |credits: &[Credit]| names(credits, role).cloned().collect::<BTreeSet<_>>();
            note(
                field,
                join(&list(&row.credits)),
                join(&list(&draft.credits)),
            );
            update
                .credits
                .push((role, names(&draft.credits, role).cloned().collect()));
        }
    }

    // Stored values came from the same reader; the margin only absorbs a tag
    // written with fewer decimals.
    macro_rules! float {
        ($field:literal, $slot:ident, $margin:literal) => {
            if let Some(new) = draft.$slot
                && track.$slot.is_none_or(|old| (old - new).abs() > $margin)
            {
                note($field, show(track.$slot), new.to_string());
                update.$slot = Some(new);
            }
        };
    }
    float!("replaygain_track", replaygain_track, 0.005);
    float!("replaygain_album", replaygain_album, 0.005);
    float!("duration", duration, 0.01);
    // The reader divides the whole file by its duration, so a tag edit alone
    // shifts the bitrate a little. Only a real difference is the audio's.
    let bitrate = track.bitrate.map(|b| b as u32);
    if let Some(new) = draft.bitrate
        && bitrate.is_none_or(|old| new.abs_diff(old) * 10 > old)
    {
        note("bitrate", show(bitrate), new.to_string());
        update.bitrate = Some(new);
    }
    number!(
        "samplerate",
        sample_rate,
        track.sample_rate.map(|s| s as u32)
    );
    (changes, update)
}

/// Compare the album fields one file carries. Whether they change the album
/// depends on its other files ([`plan_album`]).
fn album_differences(row: &WritebackRow, draft: &TrackDraft) -> Vec<FieldChange> {
    let mut changes = Vec::new();
    if let Some(album) = draft.album.as_ref()
        && row.album.as_ref() != Some(album)
    {
        changes.push(FieldChange {
            field: "album",
            old: row.album.clone().unwrap_or_default(),
            new: album.clone(),
        });
    }
    if let Some(artist) = tagged_album_artist(draft)
        && !same_artist(
            &artist,
            row.album_artist.as_deref(),
            row.album_artist_sort.as_deref(),
        )
    {
        changes.push(FieldChange {
            field: "albumartist",
            old: row.album_artist.clone().unwrap_or_default(),
            new: artist.name,
        });
    }
    if let Some(year) = draft.year
        && row.year != Some(year)
    {
        changes.push(FieldChange {
            field: "year",
            old: show(row.year),
            new: year.to_string(),
        });
    }
    changes
}

/// Decide what the re-read files `members` mean for their album, reading the
/// album's other files where the answer depends on them.
fn plan_album(
    conn: &Connection,
    root: &Path,
    album_id: i64,
    members: &[usize],
    candidates: &mut [Candidate],
    out: &mut Vec<AlbumChange>,
) -> Result<()> {
    let Some(album) = get_album(conn, album_id)? else {
        return Ok(());
    };
    let artist = match album.album_artist_id {
        Some(id) => get_artist(conn, id)?.map(|a| ArtistName {
            name: a.name,
            sort: a.sort_name,
        }),
        None => None,
    };

    // Every file of the album in path order, the order an import reads them.
    let all = album_tracks(conn, album_id)?;
    let read: HashMap<i64, TrackDraft> = candidates
        .iter()
        .map(|c| (c.row.track_id, c.draft.clone()))
        .collect();
    let drafts: Vec<(i64, TrackDraft)> = all
        .iter()
        .filter_map(|(id, path)| {
            let draft = read
                .get(id)
                .cloned()
                .or_else(|| read_track(&root.join(path)).ok())?;
            Some((*id, draft))
        })
        .collect();
    let complete = drafts.len() == all.len();

    // Without album-artist tags the import took the artist all tracks share.
    // When that shared artist was corrected, the album follows.
    let untagged = drafts.iter().all(|(_, d)| d.album_artist.is_none());
    let followed = (complete && untagged && artist.is_some())
        .then(|| {
            decide_album_artist(&AlbumGroup {
                title: None,
                drafts: drafts.iter().map(|(_, d)| d.clone()).collect(),
            })
        })
        .flatten()
        .filter(|_| {
            members.iter().any(|&i| {
                candidates[i].row.track_artist_sort.as_deref()
                    == artist.as_ref().map(|a| a.sort.as_str())
            })
        });

    // A difference in case alone is a correction only when the whole album
    // agrees; the import files mixed spellings under one of them.
    let agreed = |new: &str, old: &str, field: fn(&TrackDraft) -> Option<&str>| {
        new.to_lowercase() != old.to_lowercase()
            || (complete && drafts.iter().all(|(_, d)| field(d) == Some(new)))
    };

    let mut targets: BTreeMap<AlbumKey, (Option<ArtistName>, Vec<usize>)> = BTreeMap::new();
    for &i in members {
        let draft = &candidates[i].draft;
        let title = draft
            .album
            .clone()
            .filter(|t| agreed(t, &album.title, |d| d.album.as_deref()))
            .unwrap_or_else(|| album.title.clone());
        let old_name = artist.as_ref().map(|a| a.name.as_str());
        let old_sort = artist.as_ref().map(|a| a.sort.as_str());
        let new_artist = tagged_album_artist(draft)
            .filter(|a| {
                agreed(&a.name, old_name.unwrap_or_default(), |d| {
                    d.album_artist.as_deref()
                })
            })
            .or_else(|| followed.clone())
            .filter(|a| !same_artist(a, old_name, old_sort))
            .or_else(|| artist.clone());
        if title != album.title || new_artist != artist {
            targets
                .entry((title, new_artist.as_ref().map(|a| a.sort.clone())))
                .or_insert_with(|| (new_artist, Vec::new()))
                .1
                .push(i);
        }
    }

    let leaving: HashSet<i64> = targets
        .values()
        .flat_map(|(_, m)| m.iter().map(|&i| candidates[i].row.track_id))
        .collect();
    let mut in_place = (None, None);
    let whole = targets.len() == 1 && leaving.len() == all.len();
    for ((title, sort), (new_artist, group)) in targets {
        for &i in &group {
            let c = &mut candidates[i];
            if title != album.title {
                c.changes.push(FieldChange {
                    field: "album",
                    old: album.title.clone(),
                    new: title.clone(),
                });
            }
            if new_artist != artist {
                c.changes.push(FieldChange {
                    field: "albumartist",
                    old: artist.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
                    new: new_artist
                        .as_ref()
                        .map(|a| a.name.clone())
                        .unwrap_or_default(),
                });
            }
        }
        let artist_id = match &sort {
            Some(sort) => artist_id_by_sort(conn, sort)?,
            None => None,
        };
        let existing = if sort.is_some() && artist_id.is_none() {
            None
        } else {
            matched_album(conn, &title, artist_id)?
        };
        if whole && existing.is_none() {
            in_place = (
                (title != album.title).then_some(title),
                new_artist.filter(|a| Some(a) != artist.as_ref()),
            );
            continue;
        }
        let year = group.iter().find_map(|&i| candidates[i].draft.year);
        out.push(AlbumChange::Move {
            from: album_id,
            track_ids: group.iter().map(|&i| candidates[i].row.track_id).collect(),
            title,
            artist: new_artist,
            year: existing
                .as_ref()
                .and_then(|m| m.year)
                .or(year)
                .or(album.year),
            shelf_genre: existing
                .and_then(|m| m.shelf_genre)
                .or_else(|| album.shelf_genre.clone()),
        });
    }

    // The album's year is its first file's, as at import. It changes only when
    // a re-read file says so.
    let stays = |id: &i64| in_place != (None, None) || !leaving.contains(id);
    let year = drafts
        .iter()
        .filter(|(id, _)| stays(id))
        .find_map(|(_, d)| d.year)
        .filter(|y| album.year != Some(*y));
    let mut new_year = None;
    if let Some(year) = year {
        for &i in members {
            let c = &mut candidates[i];
            if c.draft.year == Some(year) && stays(&c.row.track_id) {
                new_year = Some(year);
                c.changes.push(FieldChange {
                    field: "year",
                    old: show(album.year),
                    new: year.to_string(),
                });
            }
        }
    }
    let (title, artist) = in_place;
    if title.is_some() || artist.is_some() || new_year.is_some() {
        out.push(AlbumChange::Edit {
            album_id,
            title,
            artist,
            year: new_year,
        });
    }
    Ok(())
}

impl RescanPlan {
    /// The tracks whose folder or file name the plan can affect: the changed
    /// files, and every track of an album edited in place.
    pub fn affected_tracks(&self, rows: &[TrackRenderRow]) -> HashSet<i64> {
        let edited: HashSet<i64> = self
            .batch
            .albums
            .iter()
            .filter_map(|a| match a {
                AlbumChange::Edit { album_id, .. } => Some(*album_id),
                AlbumChange::Move { .. } => None,
            })
            .collect();
        let changed: HashSet<i64> = self.changed.iter().map(|c| c.track_id).collect();
        rows.iter()
            .filter(|r| {
                changed.contains(&r.track_id) || r.album_id.is_some_and(|id| edited.contains(&id))
            })
            .map(|r| r.track_id)
            .collect()
    }

    /// Rewrite `rows` to what they will be once the plan is applied, so a dry
    /// run can preview the moves.
    pub fn project(&self, rows: &mut [TrackRenderRow]) {
        let updates: HashMap<i64, &TrackUpdate> =
            self.batch.tracks.iter().map(|u| (u.track_id, u)).collect();
        for row in rows {
            if let Some(u) = updates.get(&row.track_id) {
                if let Some(title) = &u.title {
                    row.title.clone_from(title);
                }
                if let Some(artist) = &u.artist {
                    row.track_artist = Some(artist.name.clone());
                }
                row.track_no = u.track_no.or(row.track_no);
                row.disc_no = u.disc_no.or(row.disc_no);
            }
            for change in &self.batch.albums {
                match change {
                    AlbumChange::Edit {
                        album_id,
                        title,
                        artist,
                        year,
                    } if row.album_id == Some(*album_id) => {
                        if let Some(title) = title {
                            row.album = Some(title.clone());
                        }
                        if let Some(artist) = artist {
                            row.album_artist_sort = Some(artist.sort.clone());
                        }
                        row.year = year.or(row.year);
                    }
                    AlbumChange::Move {
                        track_ids,
                        title,
                        artist,
                        year,
                        shelf_genre,
                        ..
                    } if track_ids.contains(&row.track_id) => {
                        row.album = Some(title.clone());
                        row.album_artist_sort = artist.as_ref().map(|a| a.sort.clone());
                        row.year = *year;
                        row.shelf_genre.clone_from(shelf_genre);
                    }
                    _ => {}
                }
            }
        }
    }
}

impl RescanBatch {
    /// Write the whole plan in one transaction, on the worker's connection.
    pub(crate) fn apply(self, conn: &mut Connection) -> Result<()> {
        let tx = conn.transaction()?;
        let artist_id = |artist: &Option<ArtistName>| -> Result<Option<i64>> {
            artist
                .as_ref()
                .map(|a| writes::get_or_create_artist(&tx, &a.name, &a.sort, None))
                .transpose()
        };
        for change in &self.albums {
            match change {
                AlbumChange::Edit {
                    album_id,
                    title,
                    artist,
                    year,
                } => {
                    tx.execute(
                        "UPDATE albums SET title = COALESCE(?2, title),
                                album_artist_id = COALESCE(?3, album_artist_id),
                                year = COALESCE(?4, year)
                         WHERE id = ?1",
                        rusqlite::params![album_id, title, artist_id(artist)?, year],
                    )?;
                }
                AlbumChange::Move {
                    from,
                    track_ids,
                    title,
                    artist,
                    year,
                    shelf_genre,
                } => {
                    let Some(source) = get_album(&tx, *from)? else {
                        continue;
                    };
                    // The files still sit in the old folder until an organize.
                    let id = writes::get_or_create_album(
                        &tx,
                        &Album {
                            id: 0,
                            title: title.clone(),
                            album_artist_id: artist_id(artist)?,
                            shelf_genre: shelf_genre.clone(),
                            year: *year,
                            release_date: None,
                            musicbrainz_release_id: None,
                            cover_path: None,
                            accent_rgb: source.accent_rgb,
                            folder_path: source.folder_path,
                            added_at: source.added_at,
                        },
                    )?;
                    for track_id in track_ids {
                        tx.execute(
                            "UPDATE tracks SET album_id = ?2 WHERE id = ?1",
                            [track_id, &id],
                        )?;
                    }
                }
            }
        }
        for u in &self.tracks {
            tx.execute(
                "UPDATE tracks SET title = COALESCE(?2, title),
                        artist_id = COALESCE(?3, artist_id),
                        track_no = COALESCE(?4, track_no),
                        disc_no = COALESCE(?5, disc_no),
                        duration = COALESCE(?6, duration),
                        bitrate = COALESCE(?7, bitrate),
                        sample_rate = COALESCE(?8, sample_rate),
                        replaygain_track = COALESCE(?9, replaygain_track),
                        replaygain_album = COALESCE(?10, replaygain_album)
                 WHERE id = ?1",
                rusqlite::params![
                    u.track_id,
                    u.title,
                    artist_id(&u.artist)?,
                    u.track_no,
                    u.disc_no,
                    u.duration,
                    u.bitrate,
                    u.sample_rate,
                    u.replaygain_track,
                    u.replaygain_album,
                ],
            )?;
            if let Some(genres) = &u.genres {
                writes::set_track_genres_in(&tx, u.track_id, genres)?;
            }
            for (role, names) in &u.credits {
                tx.execute(
                    "DELETE FROM track_credits WHERE track_id = ?1 AND role = ?2",
                    rusqlite::params![u.track_id, role.as_str()],
                )?;
                for name in names {
                    let id =
                        writes::get_or_create_artist(&tx, name, &derive_sort_name(name), None)?;
                    writes::link_track_credit(&tx, u.track_id, id, *role)?;
                }
            }
        }
        writes::set_file_states(&tx, &self.states)?;
        tx.commit()?;
        Ok(())
    }
}

/// Whether the file at `path` still matches the state recorded for its row.
/// Ask before rewriting it, then call [`record_own_write`] with the answer.
pub fn is_recorded(pool: &ReadPool, root: &Path, file_path: &str) -> Result<bool> {
    let conn = pool.open()?;
    let recorded = file_state_at(&conn, file_path)?;
    Ok(recorded.is_some() && recorded == FileState::of(&root.join(file_path)).ok())
}

/// After Conservatory rewrote a file itself, move its recorded state along.
/// Only when it was current before: otherwise an outside edit is still waiting
/// for `update`, and recording the new state would hide it.
pub async fn record_own_write(
    worker: &WorkerHandle,
    pool: &ReadPool,
    root: &Path,
    file_path: &str,
    was_recorded: bool,
) -> Result<()> {
    if !was_recorded {
        return Ok(());
    }
    let id = {
        let conn = pool.open()?;
        track_id_by_path(&conn, file_path)?
    };
    if let Some(id) = id {
        let state = FileState::of(&root.join(file_path))?;
        worker.set_file_states(vec![(id, state)]).await?;
    }
    Ok(())
}

/// Record the state of freshly imported files. A file that cannot be stat'ed is
/// left without one, which only costs a later re-read.
pub(crate) async fn record_imported(
    worker: &WorkerHandle,
    files: Vec<(i64, PathBuf)>,
) -> Result<()> {
    let states = files
        .into_iter()
        .filter_map(|(id, path)| Some((id, FileState::of(&path).ok()?)))
        .collect();
    worker.set_file_states(states).await
}

fn tagged_album_artist(draft: &TrackDraft) -> Option<ArtistName> {
    let name = draft.album_artist.clone()?;
    let sort = draft
        .album_artist_sort
        .clone()
        .unwrap_or_else(|| derive_sort_name(&name));
    Some(ArtistName { name, sort })
}

/// Artists are unique by sort name, and a sort name may be curated: either one
/// matching means the row already names this artist.
fn same_artist(file: &ArtistName, name: Option<&str>, sort: Option<&str>) -> bool {
    name == Some(file.name.as_str()) || sort == Some(file.sort.as_str())
}

fn names(credits: &[Credit], role: CreditRole) -> impl Iterator<Item = &String> {
    credits
        .iter()
        .filter(move |c| c.role == role)
        .map(|c| &c.name)
}

fn join(values: &BTreeSet<String>) -> String {
    values.iter().cloned().collect::<Vec<_>>().join("; ")
}

fn show<T: ToString>(value: Option<T>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}
