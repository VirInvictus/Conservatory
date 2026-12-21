//! Building a play queue from the browse list (Phase 4b-ii-a), kept out of the
//! GTK widgets so it stays headless-testable (the `query.rs` precedent).
//!
//! Double-clicking a track plays the *visible* leaf list from that row (the
//! deadbeef/foobar idiom): the GUI hands the ordered track ids, the activated
//! index, and the `Track` rows it batch-read, and gets back the resolved
//! `PlayableItem`s plus the start index, adjusted for any track that vanished
//! between the read and the build.

use std::collections::HashMap;
use std::path::Path;

use conservatory_core::db::{MediaKind, ShowSettings, Track};
use conservatory_core::{PlayableItem, PlaybackConfig, resolve_music_profile, shuffle_order};

/// Build the play queue and start index from the visible list.
///
/// `ordered_ids` is the leaf in display order; `activated` is the row the user
/// double-clicked; `tracks` are the rows fetched for those ids (any order, may
/// be missing some). Items come back in display order with their profile
/// resolved and an absolute `source` (`root` + the relative `file_path`); the
/// returned start points at the activated track's item, or 0 if it vanished.
pub fn build_play_queue(
    ordered_ids: &[i64],
    activated: usize,
    tracks: &[Track],
    root: &Path,
    cfg: &PlaybackConfig,
) -> (Vec<PlayableItem>, usize) {
    let by_id: HashMap<i64, &Track> = tracks.iter().map(|t| (t.id, t)).collect();
    let activated_id = ordered_ids.get(activated).copied();

    let items: Vec<PlayableItem> = ordered_ids
        .iter()
        .filter_map(|id| by_id.get(id))
        .map(|track| PlayableItem {
            track_id: track.id,
            source: root.join(&track.file_path),
            profile: resolve_music_profile(track, cfg),
            album_id: track.album_id,
            kind: MediaKind::Track,
            streaming: false,
            chapters: [].into(),
            segments: [].into(),
        })
        .collect();

    let start = activated_id
        .and_then(|id| items.iter().position(|i| i.track_id == id))
        .unwrap_or(0);

    (items, start)
}

/// A play-order permutation for shuffle-on playback (Phase 17b): the activated
/// item (`start`) comes first, the rest follow in shuffled order. Returns
/// `perm[new] = old` over a queue of `len` items, so applying it to the built
/// `PlayableItem`s (and, identically, to the DB queue) makes both agree by
/// construction — the double-click Play with shuffle on. Pure (seeded).
pub fn shuffle_play_order(len: usize, start: usize, seed: u64) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let start = start.min(len - 1);
    // The activated item first, then every other index in natural order.
    let mut order: Vec<usize> = Vec::with_capacity(len);
    order.push(start);
    order.extend((0..len).filter(|&i| i != start));
    // Shuffle everything after the activated head, then read `order` back through
    // that permutation (so index 0 stays `start`).
    shuffle_order(len, 1, seed)
        .into_iter()
        .map(|p| order[p])
        .collect()
}

/// A queued episode's playable source (Phase 6b-ii-c). Either a downloaded file
/// (relative to the library root) or a stream URL; `build_episode_queue` picks
/// the local file when present, else the URL. Podcast-only.
#[cfg(feature = "podcasts")]
#[derive(Debug, Clone)]
pub struct EpisodeSource {
    pub id: i64,
    pub show_id: i64,
    pub audio_path: Option<String>,
    pub audio_url: Option<String>,
}

/// Build a play queue from a list of episodes (the deadbeef idiom, episode
/// flavour). Each episode's `source` is its downloaded file (`root` + the
/// relative `audio_path`) when present, else the stream URL (libmpv's
/// `loadfile` takes a URL as-is). Episodes with neither are skipped; `start`
/// re-indexes past any skip, pointing at the activated episode (or 0). Each
/// episode's profile resolves the per-show playback speed from `settings`
/// (show_id → overrides; absent = the default speed), Phase 6b-ii-c-3-a.
#[cfg(feature = "podcasts")]
pub fn build_episode_queue(
    ordered: &[EpisodeSource],
    activated: usize,
    root: Option<&Path>,
    settings: &HashMap<i64, ShowSettings>,
) -> (Vec<PlayableItem>, usize) {
    let activated_id = ordered.get(activated).map(|e| e.id);

    let items: Vec<PlayableItem> = ordered
        .iter()
        .filter_map(|e| {
            let path = e.audio_path.as_deref().filter(|path| !path.is_empty());
            let url = e.audio_url.as_deref().filter(|url| !url.is_empty());
            let (source, streaming) = match (root.zip(path), url) {
                (Some((root, path)), _) => (root.join(path), false),
                (None, Some(url)) => (std::path::PathBuf::from(url), true),
                (None, None) => return None,
            };
            Some(PlayableItem {
                track_id: e.id,
                source,
                profile: conservatory_core::resolve_episode_profile(settings.get(&e.show_id)),
                album_id: None,
                kind: MediaKind::Episode,
                streaming,
                chapters: [].into(),
                segments: [].into(),
            })
        })
        .collect();

    let start = activated_id
        .and_then(|id| items.iter().position(|i| i.track_id == id))
        .unwrap_or(0);

    (items, start)
}

/// One saved-queue row resolved enough to rebuild a `PlayableItem` on resume
/// (Phase 6b-ii-c-2): the kind, the track row (for a track) or the episode
/// source (for an episode). Mirrors a `QueueDisplayRow` after the GUI has
/// batch-read the tracks.
#[derive(Debug, Clone)]
pub struct MixedQueueRow {
    pub kind: MediaKind,
    pub track_id: Option<i64>,
    pub episode_id: Option<i64>,
    pub book_id: Option<i64>,
    pub show_id: Option<i64>,
    pub audio_path: Option<String>,
    pub audio_url: Option<String>,
}

/// Rebuild a mixed (track + episode) play queue from the saved unified queue, in
/// order, for launch-resume (Phase 6b-ii-c-2). Tracks resolve through `tracks`
/// (root-joined `file_path` + music profile); episodes resolve to their
/// downloaded file (`root` + `audio_path`) else their stream URL, with the
/// per-show speed from `settings` (show_id → overrides, Phase 6b-ii-c-3-a). Rows
/// whose source cannot be resolved (a vanished track, a source-less episode) are
/// skipped. `start` re-indexes onto the item matching the saved cursor
/// `(cursor_kind, cursor_id)`, falling back to 0 if it vanished. Pure.
pub fn build_mixed_queue(
    rows: &[MixedQueueRow],
    tracks: &[Track],
    cursor_kind: MediaKind,
    cursor_id: Option<i64>,
    root: &Path,
    cfg: &PlaybackConfig,
    settings: &HashMap<i64, ShowSettings>,
) -> (Vec<PlayableItem>, usize) {
    let by_id: HashMap<i64, &Track> = tracks.iter().map(|t| (t.id, t)).collect();
    let mut items = Vec::new();
    for row in rows {
        match row.kind {
            MediaKind::Track => {
                let Some(track) = row.track_id.and_then(|id| by_id.get(&id)) else {
                    continue;
                };
                items.push(PlayableItem {
                    track_id: track.id,
                    source: root.join(&track.file_path),
                    profile: resolve_music_profile(track, cfg),
                    album_id: track.album_id,
                    kind: MediaKind::Track,
                    streaming: false,
                    chapters: [].into(),
                    segments: [].into(),
                });
            }
            MediaKind::Episode => {
                let Some(episode_id) = row.episode_id else {
                    continue;
                };
                let (source, streaming) =
                    match (row.audio_path.as_deref(), row.audio_url.as_deref()) {
                        (Some(p), _) => (root.join(p), false),
                        (None, Some(url)) => (std::path::PathBuf::from(url), true),
                        (None, None) => continue,
                    };
                let show_settings = row.show_id.and_then(|sid| settings.get(&sid));
                items.push(PlayableItem {
                    track_id: episode_id,
                    source,
                    profile: conservatory_core::resolve_episode_profile(show_settings),
                    album_id: None,
                    kind: MediaKind::Episode,
                    streaming,
                    chapters: [].into(),
                    segments: [].into(),
                });
            }
            MediaKind::Audiobook => {
                let Some(book_id) = row.book_id else {
                    continue;
                };
                // A placeholder resolved by `attach_book_chapters` (which reads
                // the chapters → segments + source + the per-book profile). Kept
                // out of `build_mixed_queue` so this stays pure (no pool).
                items.push(PlayableItem {
                    track_id: book_id,
                    source: std::path::PathBuf::new(),
                    profile: conservatory_core::resolve_book_profile(None),
                    album_id: None,
                    kind: MediaKind::Audiobook,
                    streaming: false,
                    chapters: [].into(),
                    segments: [].into(),
                });
            }
        }
    }

    let start = cursor_id
        .and_then(|id| {
            items
                .iter()
                .position(|i| i.kind == cursor_kind && i.track_id == id)
        })
        .unwrap_or(0);

    (items, start)
}

/// Build a play queue from a list of book ids (the deadbeef idiom, audiobook
/// flavour, Phase 7c-iii). Each book is read into its single [`PlayableItem`]
/// (its chapters planned into segments under `root`, its profile resolved from
/// `book_playback`); books with no chapters are skipped. `start` re-indexes past
/// any skip onto the activated book (or 0). Only the audiobooks plugin plays
/// from the shelf; the music-only build never calls this (the launch-resume path
/// uses `attach_book_chapters`, which stays compiled).
#[cfg(feature = "audiobooks")]
pub fn build_audiobook_queue(
    pool: &conservatory_core::db::ReadPool,
    ordered_ids: &[i64],
    activated: usize,
    root: &Path,
) -> (Vec<PlayableItem>, usize) {
    let Ok(conn) = pool.open() else {
        return (Vec::new(), 0);
    };
    let activated_id = ordered_ids.get(activated).copied();
    let items: Vec<PlayableItem> = ordered_ids
        .iter()
        .filter_map(|&id| resolve_book_item(&conn, id, root))
        .collect();
    let start = activated_id
        .and_then(|id| items.iter().position(|i| i.track_id == id))
        .unwrap_or(0);
    (items, start)
}

/// Resolve one book id into its `PlayableItem`: read its chapters (→ segments +
/// absolute marks + source under `root`) and its per-book playback profile.
/// `None` when the book has no chapters / no playable file.
fn resolve_book_item(
    conn: &conservatory_core::db::Connection,
    book_id: i64,
    root: &Path,
) -> Option<PlayableItem> {
    use conservatory_core::db::{book_chapters, get_book_playback};
    use conservatory_core::player::build_book_item;
    use conservatory_core::resolve_book_profile;
    let chapters = book_chapters(conn, book_id).ok()?;
    let playback = get_book_playback(conn, book_id).ok().flatten();
    let profile = resolve_book_profile(playback.as_ref());
    build_book_item(book_id, &chapters, root, profile)
}

/// Attach each episode item's stored chapter marks (Phase 6c-iii-b), read from
/// the `chapters` table, so the engine can navigate them in-item. Tracks and
/// chapter-less episodes keep their empty set. Called after a queue is built,
/// before handing it to the player. Core-only (no podcast feature needed): a
/// music-only queue simply has no episode items to touch.
pub fn attach_episode_chapters(items: &mut [PlayableItem], pool: &conservatory_core::db::ReadPool) {
    use conservatory_core::ChapterMark;
    use conservatory_core::db::list_chapters;
    let Ok(conn) = pool.open() else {
        return;
    };
    for item in items.iter_mut().filter(|i| i.kind == MediaKind::Episode) {
        let marks: Vec<ChapterMark> = list_chapters(&conn, item.track_id)
            .unwrap_or_default()
            .into_iter()
            .map(|c| ChapterMark {
                start_time: c.start_time,
                title: c.title,
            })
            .collect();
        item.chapters = marks.into();
    }
}

/// Resolve the placeholder audiobook items a `build_mixed_queue` launch-resume
/// produced (Phase 7c-iii): read each book's chapters → segments + source under
/// `root` + absolute marks, and its per-book playback profile. The book twin of
/// [`attach_episode_chapters`]; called after the mixed queue is built, before the
/// player resumes. A book whose files vanished stays an empty placeholder (the
/// engine then skips it on a load error).
pub fn attach_book_chapters(
    items: &mut [PlayableItem],
    pool: &conservatory_core::db::ReadPool,
    root: &Path,
) {
    let Ok(conn) = pool.open() else {
        return;
    };
    for item in items.iter_mut().filter(|i| i.kind == MediaKind::Audiobook) {
        if let Some(built) = resolve_book_item(&conn, item.track_id, root) {
            item.source = built.source;
            item.segments = built.segments;
            item.chapters = built.chapters;
            item.profile = built.profile;
        }
    }
}

/// The selection reader a media tab registers for the mixed-entry (1003)
/// add-to-playlist actions: the current selection ids, empty when none.
pub type PlaylistIdsFn = std::rc::Rc<dyn Fn() -> Vec<i64>>;

/// The shared cell the tab module fills with its [`PlaylistIdsFn`].
#[cfg(any(feature = "podcasts", feature = "audiobooks"))]
pub type PlaylistIdsCell = std::rc::Rc<std::cell::RefCell<Option<PlaylistIdsFn>>>;

/// Which side of the drop-target row the dragged row lands on (from the cursor
/// Y vs the row's mid-height, the GNOME/macOS reorder idiom).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropBias {
    Above,
    Below,
}

/// The final queue position for a drag-and-drop reorder: the item at `from`
/// dropped onto the row at `dest` with `bias`, in a queue of `count` items. The
/// result is the `to` index for `reorder_queue`/`move_item` (which both apply
/// `remove(from)` then `insert(to)`), clamped into range. Pure.
pub fn drop_target_position(from: usize, dest: usize, bias: DropBias, count: usize) -> usize {
    // After removing `from`, the dest row sits one slot earlier iff it was after
    // `from`; insert above it at that slot, below it one past.
    let dest_prime = if from < dest { dest - 1 } else { dest };
    let to = match bias {
        DropBias::Above => dest_prime,
        DropBias::Below => dest_prime + 1,
    };
    to.min(count.saturating_sub(1))
}

/// Engine-queue indexes of the DB queue rows matching `pred`, in ascending
/// order. The engine mirrors the DB queue row-for-row (the Phase 16a lock-step
/// invariant), so a row's index in the position-ordered read *is* its engine
/// index. Read this *before* a library delete cascades the rows away, then
/// hand the result to [`remove_engine_items`] after, so the live engine queue
/// drops the same entries the DB just lost.
pub fn engine_indexes_where(
    pool: &conservatory_core::db::ReadPool,
    pred: impl Fn(&conservatory_core::db::QueueDisplayRow) -> bool,
) -> Vec<usize> {
    pool.open()
        .ok()
        .and_then(|conn| conservatory_core::db::load_queue_display(&conn).ok())
        .map(|rows| {
            rows.iter()
                .enumerate()
                .filter(|(_, r)| pred(r))
                .map(|(i, _)| i)
                .collect()
        })
        .unwrap_or_default()
}

/// Remove `indexes` (ascending, as [`engine_indexes_where`] returns them) from
/// the live engine queue, applied highest-first so the earlier removals don't
/// shift the later targets. Removing the playing item advances playback to
/// whatever falls into its slot (the engine's `RemoveItem` semantics).
pub fn remove_engine_items(player: &conservatory_core::PlayerHandle, indexes: &[usize]) {
    for &idx in indexes.iter().rev() {
        player.remove_item(idx);
    }
}

/// Format a number of seconds as `m:ss` (e.g. `3:07`); negatives clamp to 0.
pub fn fmt_secs(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// `position / duration` for the Now-bar, e.g. `1:12 / 3:40`; an unknown
/// duration shows just the position.
pub fn fmt_position(position: f64, duration: Option<f64>) -> String {
    match duration {
        Some(d) => format!("{} / {}", fmt_secs(position), fmt_secs(d)),
        None => fmt_secs(position),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn track(id: i64, path: &str) -> Track {
        Track {
            id,
            album_id: Some(1),
            artist_id: Some(1),
            title: format!("t{id}"),
            track_no: Some(1),
            disc_no: Some(1),
            duration: Some(120.0),
            file_path: path.to_string(),
            format: Some("flac".into()),
            bitrate: Some(1000),
            sample_rate: Some(44100),
            replaygain_track: None,
            replaygain_album: None,
            rating: 0,
            play_count: 0,
            last_played: None,
            starred: false,
            musicbrainz_recording_id: None,
            added_at: Some(Utc::now()),
        }
    }

    #[test]
    fn preserves_display_order_and_joins_root() {
        let ids = vec![3, 1, 2];
        let tracks = vec![track(1, "a.flac"), track(2, "b.flac"), track(3, "c.flac")];
        let (items, start) = build_play_queue(
            &ids,
            0,
            &tracks,
            Path::new("/lib"),
            &PlaybackConfig::default(),
        );
        assert_eq!(
            items.iter().map(|i| i.track_id).collect::<Vec<_>>(),
            vec![3, 1, 2]
        );
        assert_eq!(items[0].source, Path::new("/lib/c.flac"));
        assert_eq!(start, 0); // activated id 3 is first
    }

    #[test]
    fn start_points_at_the_activated_track() {
        let ids = vec![10, 20, 30];
        let tracks = vec![track(10, "a"), track(20, "b"), track(30, "c")];
        let (_items, start) = build_play_queue(
            &ids,
            2,
            &tracks,
            Path::new("/m"),
            &PlaybackConfig::default(),
        );
        assert_eq!(start, 2);
    }

    #[test]
    fn missing_track_is_skipped_and_start_reindexes() {
        // id 20 vanished between the read and the build; the activated row was 30.
        let ids = vec![10, 20, 30];
        let tracks = vec![track(10, "a"), track(30, "c")];
        let (items, start) = build_play_queue(
            &ids,
            2,
            &tracks,
            Path::new("/m"),
            &PlaybackConfig::default(),
        );
        assert_eq!(
            items.iter().map(|i| i.track_id).collect::<Vec<_>>(),
            vec![10, 30]
        );
        assert_eq!(start, 1); // 30 is now at index 1
    }

    #[test]
    fn vanished_activated_track_falls_back_to_start() {
        let ids = vec![10, 20, 30];
        let tracks = vec![track(10, "a"), track(30, "c")];
        let (_items, start) = build_play_queue(
            &ids,
            1,
            &tracks,
            Path::new("/m"),
            &PlaybackConfig::default(),
        );
        assert_eq!(start, 0); // activated id 20 is gone
    }

    #[test]
    fn drop_position_dragging_down() {
        // Drag item 0 onto item 3, below it: ends at index 3.
        assert_eq!(drop_target_position(0, 3, DropBias::Below, 5), 3);
        // Above item 3: ends at index 2.
        assert_eq!(drop_target_position(0, 3, DropBias::Above, 5), 2);
    }

    #[test]
    fn drop_position_dragging_up() {
        // Drag item 4 onto item 1, above it: ends at index 1.
        assert_eq!(drop_target_position(4, 1, DropBias::Above, 5), 1);
        // Below item 1: ends at index 2.
        assert_eq!(drop_target_position(4, 1, DropBias::Below, 5), 2);
    }

    #[test]
    fn drop_position_clamps_at_the_end() {
        // Below the last row never exceeds the final index.
        assert_eq!(drop_target_position(0, 4, DropBias::Below, 5), 4);
    }

    #[test]
    fn shuffle_play_order_puts_activated_first() {
        use std::collections::HashSet;
        let perm = shuffle_play_order(6, 3, 4242);
        assert_eq!(perm[0], 3, "the activated item leads the shuffled queue");
        assert_eq!(perm.len(), 6);
        assert_eq!(
            perm.iter().copied().collect::<HashSet<_>>().len(),
            6,
            "the result is a permutation"
        );
        // Deterministic per seed; an out-of-range start clamps to the last item.
        assert_eq!(shuffle_play_order(6, 3, 4242), perm);
        assert_eq!(shuffle_play_order(4, 99, 1)[0], 3);
        // A single item (or none) is trivially itself.
        assert_eq!(shuffle_play_order(1, 0, 7), vec![0]);
        assert!(shuffle_play_order(0, 0, 7).is_empty());
    }

    #[test]
    fn formats_times() {
        assert_eq!(fmt_secs(0.0), "0:00");
        assert_eq!(fmt_secs(7.0), "0:07");
        assert_eq!(fmt_secs(187.0), "3:07");
        assert_eq!(fmt_secs(-5.0), "0:00");
        assert_eq!(fmt_position(72.0, Some(220.0)), "1:12 / 3:40");
        assert_eq!(fmt_position(5.0, None), "0:05");
    }

    fn track_row(id: i64) -> MixedQueueRow {
        MixedQueueRow {
            kind: MediaKind::Track,
            track_id: Some(id),
            episode_id: None,
            book_id: None,
            show_id: None,
            audio_path: None,
            audio_url: None,
        }
    }

    fn episode_row(
        id: i64,
        show_id: i64,
        audio_path: Option<&str>,
        audio_url: Option<&str>,
    ) -> MixedQueueRow {
        MixedQueueRow {
            kind: MediaKind::Episode,
            track_id: None,
            episode_id: Some(id),
            book_id: None,
            show_id: Some(show_id),
            audio_path: audio_path.map(str::to_string),
            audio_url: audio_url.map(str::to_string),
        }
    }

    fn show_settings(show_id: i64, speed: f64) -> ShowSettings {
        ShowSettings {
            show_id,
            playback_speed: speed,
            smart_speed: true,
            voice_boost: false,
            skip_intro: 0,
            skip_outro: 0,
            skip_forward: None,
            skip_back: None,
            inbox_policy: conservatory_core::db::InboxPolicy::Inbox,
        }
    }

    #[test]
    fn mixed_queue_preserves_order_and_resolves_each_kind() {
        use std::path::PathBuf;
        let rows = vec![
            track_row(1),
            episode_row(
                7,
                100,
                Some("Podcasts/s/e/a.mp3"),
                Some("https://cdn/a.mp3"),
            ),
            track_row(2),
            episode_row(8, 100, None, Some("https://cdn/b.mp3")),
        ];
        let tracks = vec![track(1, "a.flac"), track(2, "b.flac")];
        // Cursor is the streamed episode (id 8): the start re-indexes onto it.
        let (items, start) = build_mixed_queue(
            &rows,
            &tracks,
            MediaKind::Episode,
            Some(8),
            Path::new("/lib"),
            &PlaybackConfig::default(),
            &HashMap::new(),
        );
        assert_eq!(items.len(), 4);
        // Order preserved across kinds.
        assert_eq!(items[0].kind, MediaKind::Track);
        assert_eq!(items[0].source, Path::new("/lib/a.flac"));
        // Downloaded episode: local file wins over the URL.
        assert_eq!(items[1].kind, MediaKind::Episode);
        assert_eq!(items[1].track_id, 7);
        assert_eq!(items[1].source, Path::new("/lib/Podcasts/s/e/a.mp3"));
        assert_eq!(items[2].track_id, 2);
        // Undownloaded episode: stream the URL as-is.
        assert_eq!(items[3].source, PathBuf::from("https://cdn/b.mp3"));
        assert_eq!(start, 3, "cursor (Episode, 8) lands on index 3");
    }

    #[test]
    fn mixed_queue_applies_per_show_speed() {
        let rows = vec![episode_row(7, 100, None, Some("https://cdn/a.mp3"))];
        let settings = HashMap::from([(100, show_settings(100, 1.5))]);
        let (items, _) = build_mixed_queue(
            &rows,
            &[],
            MediaKind::Episode,
            Some(7),
            Path::new("/lib"),
            &PlaybackConfig::default(),
            &settings,
        );
        assert_eq!(items[0].profile.speed, 1.5);
        assert!(items[0].profile.pitch_correction);
    }

    #[test]
    fn mixed_queue_skips_sourceless_and_vanished_then_reindexes() {
        // Track 1 vanished (not in `tracks`); episode 9 has no source: both drop.
        let rows = vec![track_row(1), episode_row(9, 100, None, None), track_row(2)];
        let tracks = vec![track(2, "b.flac")];
        let (items, start) = build_mixed_queue(
            &rows,
            &tracks,
            MediaKind::Track,
            Some(2),
            Path::new("/m"),
            &PlaybackConfig::default(),
            &HashMap::new(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].track_id, 2);
        assert_eq!(start, 0);
    }

    #[test]
    fn mixed_queue_cursor_absent_falls_back_to_zero() {
        let rows = vec![track_row(2)];
        let tracks = vec![track(2, "b.flac")];
        // Cursor points at an episode no longer in the queue: fall back to 0.
        let (items, start) = build_mixed_queue(
            &rows,
            &tracks,
            MediaKind::Episode,
            Some(99),
            Path::new("/m"),
            &PlaybackConfig::default(),
            &HashMap::new(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(start, 0);
    }

    #[cfg(feature = "podcasts")]
    #[test]
    fn build_episode_queue_prefers_local_streams_else_and_skips_sourceless() {
        use std::path::PathBuf;
        let root = Path::new("/lib");
        let episodes = vec![
            // Downloaded: the local file wins even with a URL present.
            EpisodeSource {
                id: 1,
                show_id: 100,
                audio_path: Some("Podcasts/s/2024-01-01--e/a.mp3".to_string()),
                audio_url: Some("https://cdn/a.mp3".to_string()),
            },
            // Not downloaded: stream the URL.
            EpisodeSource {
                id: 2,
                show_id: 100,
                audio_path: None,
                audio_url: Some("https://cdn/b.mp3".to_string()),
            },
            // Neither: skipped.
            EpisodeSource {
                id: 3,
                show_id: 100,
                audio_path: None,
                audio_url: None,
            },
        ];
        let (items, start) = build_episode_queue(&episodes, 1, Some(root), &HashMap::new());
        assert_eq!(items.len(), 2, "the source-less episode is skipped");
        assert_eq!(
            items[0].source,
            PathBuf::from("/lib/Podcasts/s/2024-01-01--e/a.mp3")
        );
        assert_eq!(items[1].source, PathBuf::from("https://cdn/b.mp3"));
        assert_eq!(items[0].kind, MediaKind::Episode);
        // Default speed without settings.
        assert_eq!(items[0].profile.speed, 1.0);
        assert_eq!(start, 1, "activated episode id 2 is item index 1");
        let (without_root, start) = build_episode_queue(&episodes, 0, None, &HashMap::new());
        assert_eq!(
            without_root
                .iter()
                .map(|item| item.track_id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(without_root.iter().all(|item| item.streaming));
        assert_eq!(start, 0);
    }

    #[cfg(feature = "podcasts")]
    #[test]
    fn build_episode_queue_applies_per_show_speed() {
        let episodes = vec![EpisodeSource {
            id: 1,
            show_id: 100,
            audio_path: None,
            audio_url: Some("https://cdn/a.mp3".to_string()),
        }];
        let settings = HashMap::from([(100, show_settings(100, 2.0))]);
        let (items, _) = build_episode_queue(&episodes, 0, Some(Path::new("/lib")), &settings);
        assert_eq!(items[0].profile.speed, 2.0);
    }
}
