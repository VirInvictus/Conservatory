//! SQLite worker, read pool, and schema migrations (spec §2.1, §4).

mod command;
mod connection;
pub mod facets;
pub mod fixtures;
pub mod migrations;
pub mod models;
pub mod pool;
mod probe;
pub mod reads;
mod worker;
pub(crate) mod writes;

#[cfg(test)]
mod fts_tests;

pub use facets::{
    FacetField, FacetFilter, FacetRow, TrackBrief, TrackSort, cmp_tracks, facet_rows,
    facet_track_ids, facet_tracks, sort_tracks,
};
pub use migrations::CURRENT_VERSION;
pub use models::{
    Album, ApeStripRow, Artist, AudioState, Book, BookChapter, BookPerson, BookPlayback, Chapter,
    CompSettings, DspState, EQ_BAND_COUNT, EQ_CENTRES, Episode, EqPreset, EqState, Genre,
    InboxPolicy, LevelerSettings, LimiterSettings, ListeningSession, MediaKind, ModuleState,
    NewScrobble, PEQ_FREQ_RANGE, PEQ_GAIN_RANGE, PEQ_MAX_BANDS, PEQ_Q_RANGE, PendingScrobble,
    PeqBand, Perspective, Playback, PlaybackCursor, PlayedState, Playlist, PlaylistKind,
    PlaylistOrder, QueueItem, ResamplerQuality, Series, Show, ShowSettings, Tag, Track,
    VerifyResultRow,
};
pub use pool::ReadPool;
pub use probe::probe_read;
pub use reads::{
    AuditAlbumRow, AuditTrackRow, BookListRow, BookState, DedupRow, EpisodeListRow, EpisodeSort,
    LibraryCounts, ListeningTotals, MatchedAlbum, NowPlaying, PlaybackStateRow, PlaylistRow,
    PodcastSidebarCounts, QueueDisplayRow, ScrobbleSource, SearchRow, ShelfSort, SqlParam,
    StatsGenreRow, StatsTrackRow, TrackCreditRow, TrackRenderRow, TriageBucket, WritebackRow,
    album_track_genres, album_tracks, ape_strips, artist_id_by_sort, audit_album_rows,
    audit_track_rows, book_authors, book_chapters, book_metadata, book_narrators, cmp_episodes,
    corrupt_or_suspect, count_pending_scrobbles, dedup_rows, episode_metadata, episodes_for_show,
    episodes_for_tag, episodes_in_bucket, file_state_at, file_states, fts_rank, get_album,
    get_artist, get_audio_state, get_book, get_book_playback, get_episode, get_episode_by_guid,
    get_eq_preset, get_eq_state, get_playback, get_playlist, get_show, get_show_settings,
    get_track, get_tracks, library_counts, list_albums, list_all_tags, list_book_rows, list_books,
    list_chapters, list_episodes_for_show, list_eq_presets, list_peq_bands, list_perspectives,
    list_playlists, list_shows, list_tags_for_show, listening_totals, load_playlist_display,
    load_queue, load_queue_display, matched_album, ordered_track_ids, pending_scrobbles,
    perspective_expression, playlist_rows, podcast_sidebar_counts, read_playback_state,
    read_verify_results, scrobble_source, search_rows, search_track_ids, series_for_book,
    show_settings_map, sort_shelf, sort_shelf_by, static_playlist_track_ids, stats_genre_rows,
    stats_track_rows, track_credits, track_id_by_path, track_metadata, track_render_rows,
    writeback_rows,
};
pub use worker::{WorkerHandle, spawn_worker};

/// Re-exported so consumers (e.g. the GUI's queue builders) can name the pooled
/// read connection type without depending on `rusqlite` directly.
pub use rusqlite::Connection;
