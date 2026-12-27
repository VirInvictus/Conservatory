//! The command line: every verb, flag, and value enum.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use conservatory_core::DEFAULT_TARGET_LUFS;
use conservatory_core::db::ResamplerQuality;

/// Output format for the report-producing verbs (spec §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Format {
    /// Tab-separated (the default; pipe-friendly).
    Tsv,
    /// A compact JSON summary object.
    Json,
    /// Human-readable lines.
    Human,
}

/// The duplicate-report tiers (Phase 8b), for `duplicates --tier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DupeTier {
    /// Exact-duplicate albums (same artist+album in >1 folder).
    Exact,
    /// Within-album multi-format tracks (same track in flac + mp3, …).
    Multiformat,
    /// Similar album names (fuzzy, per artist).
    Similar,
    /// Same recording across albums.
    Tracks,
}

/// The health-audit tiers (Phase 8c), for `audit --tier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AuditTier {
    /// Missing critical tags (title / artist / track# / genre).
    Tags,
    /// Lossy tracks below the bitrate floor.
    Bitrate,
    /// Per-album ReplayGain coverage.
    Replaygain,
    /// Missing cover art.
    Art,
    /// Low-resolution cover art (needs --root).
    Artres,
    /// MP3s carrying a stray APEv2 tag (needs --root).
    Ape,
}

#[derive(Parser)]
#[command(
    name = "conservatory-cli",
    version,
    about = "Conservatory headless CLI"
)]
pub(crate) struct Cli {
    /// Verbose debug output: SQL, IO, network, and memory to stderr (Phase 14).
    #[arg(long, short = 'd', global = true)]
    pub(crate) debug: bool,
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Import a folder (or file) into the library: scan, read tags, resolve, and
    /// move/copy into the managed tree (spec §5.4). Copies by default.
    Import {
        /// Path to the SQLite database (created if absent).
        db: PathBuf,
        /// Folder or file to import.
        source: PathBuf,
        /// Library root the managed tree is rendered under.
        root: PathBuf,
        /// Consume the originals (move) instead of copying them.
        #[arg(long)]
        r#move: bool,
        #[arg(long, value_enum, default_value_t = Format::Tsv)]
        format: Format,
    },

    /// Re-render the managed tree from the database and move files to match
    /// (after a shelf-genre or metadata change). Dry-run by default.
    Organize {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Library root the relative DB paths hang off. Only `--jobs` and
        /// `--cancel-job` work without it.
        #[arg(required_unless_present_any = ["jobs", "cancel_job"])]
        root: Option<PathBuf>,
        /// Execute the move (default is a dry-run preview).
        #[arg(long)]
        apply: bool,
        /// Copy instead of move (leave the source files in place).
        #[arg(long)]
        copy: bool,
        /// Undo a previously-applied job by id instead of organizing.
        #[arg(long, value_name = "JOB_ID")]
        undo: Option<i64>,
        /// List move jobs (id, state, progress) instead of organizing.
        #[arg(long, conflicts_with_all = ["apply", "copy", "undo", "cancel_job"])]
        jobs: bool,
        /// Mark a stuck in-progress job as failed so recovery stops retrying
        /// it (the escape hatch when a job's files can never roll forward).
        #[arg(long, value_name = "JOB_ID", conflicts_with_all = ["apply", "copy", "undo"])]
        cancel_job: Option<i64>,
        #[arg(long, value_enum, default_value_t = Format::Tsv)]
        format: Format,
    },

    /// Play the unified queue through the libmpv engine (spec §6, Phase 4b):
    /// gapless + ReplayGain, advancing item to item, position persisted so a
    /// restart resumes. With a track id, replaces the queue with that one track
    /// ("play this now"); with none, plays the existing queue from the cursor.
    Play {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Library root the relative track paths hang off (as for `organize`).
        root: PathBuf,
        /// Track id to play now. Omit to play the existing queue from the cursor.
        track_id: Option<i64>,
        /// Arm a sleep timer (Phase 6c-iii-d): a number of minutes (e.g. `15`,
        /// `30`), `episode`/`item` (end of the current item), or `queue` (end of
        /// the queue). Playback pauses at the boundary; the run then exits.
        #[arg(long)]
        sleep: Option<String>,
    },

    /// Inspect and edit the unified queue (spec §4.3, Phase 4b).
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },

    /// Set an album's shelf genre (a path-affecting edit; run `organize` after to
    /// move the album).
    ShelfGenreSet {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Album id.
        album_id: i64,
        /// The new shelf genre.
        value: String,
    },

    /// Edit metadata across the tracks matching a search expression (spec §3.5).
    /// Path-affecting edits (album / albumartist / year / shelfgenre) move files
    /// through the Phase 2c mover (dry-run by default; `--apply` to execute).
    Tag {
        #[command(subcommand)]
        action: TagAction,
    },

    /// Write the curated DB metadata back into the matched files' embedded tags
    /// (spec §5.5). Dry-run by default (shows the per-file field diffs); `--apply`
    /// writes. Re-derivable from the DB, so there is no undo.
    EmbedTags {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to write.
        query: String,
        /// Library root the relative track paths hang off.
        #[arg(long)]
        root: PathBuf,
        /// Write the tags (default is a dry-run diff).
        #[arg(long)]
        apply: bool,
    },

    /// Bring tags edited outside Conservatory (Picard, Kid3, rsgain) into the
    /// database. A dry run by default. Files that did not change since they were
    /// last read are skipped. Ratings, plays, stars, and shelf genres are kept,
    /// and a tag the file lacks clears nothing. Missing files are only reported.
    Update {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to compare.
        query: String,
        /// Library root the relative track paths hang off.
        #[arg(long)]
        root: PathBuf,
        /// Write the differences to the database.
        #[arg(long)]
        apply: bool,
        /// Read every selected file, and accept the file's tags where no earlier
        /// state is recorded. Overwrites database edits that were never embedded.
        #[arg(long)]
        force: bool,
        /// Also move the affected files to match their new tags (undo with
        /// `organize --undo`).
        #[arg(long)]
        organize: bool,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },

    /// Scan + write ReplayGain for the matched tracks via rsgain (spec §16.7,
    /// Phase 5c). Per-album album gain; refreshes the DB columns the player reads.
    Replaygain {
        #[command(subcommand)]
        action: ReplaygainAction,
    },

    /// Decode-verify the matched tracks via `flac -t` / `ffmpeg`, classifying each
    /// CORRUPT / SUSPECT / METADATA / OK. A file that could not be checked
    /// (missing, unreadable, no decoder, timeout) is reported as that, never as
    /// corrupt. Unchanged files reuse their cached verdict.
    ///
    /// Exit status: 0 when every selected file was checked and none is corrupt,
    /// 1 when a file is corrupt (or on an error), 3 when none is corrupt but
    /// some could not be checked.
    Verify {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to verify.
        query: String,
        /// Library root the relative track paths hang off.
        #[arg(long)]
        root: PathBuf,
        /// List every non-OK file with its detail (not just the per-tier counts).
        #[arg(long)]
        verbose: bool,
        /// Decode every file again, whatever is cached.
        #[arg(long)]
        force: bool,
        /// Bind each result to the SHA-256 of the checked bytes. A stored result
        /// counts only while the file still has that digest; cached size and
        /// times are not accepted as evidence. Reads every selected file.
        #[arg(long)]
        strict: bool,
        /// Give up on a file after this many seconds (default: two minutes plus
        /// one second per 512 KiB).
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
        timeout: Option<u64>,
        /// Write a JSON manifest of every selected file, its result, and what
        /// the result rests on. Refuses to replace an existing file.
        #[arg(long, value_name = "FILE")]
        manifest: Option<PathBuf>,
    },

    /// Compute the whole-track loudness envelope backing the GUI waveform seek
    /// bar (Phase 19a): an offline ffmpeg decode reduced to `buckets` normalized
    /// peaks, cached under `$XDG_CACHE_HOME/conservatory/waveforms/`. Prints an
    /// ASCII sparkline per track (or a JSON array with the raw values with `--json`); the headless
    /// exercise of the core envelope + cache.
    Waveform {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to render.
        query: String,
        /// Library root the relative track paths hang off.
        #[arg(long)]
        root: PathBuf,
        /// Number of envelope buckets (the shared GUI default).
        #[arg(long, default_value_t = conservatory_core::waveform::DEFAULT_BUCKETS)]
        buckets: usize,
        /// Emit the full peak/rms arrays as JSON lines instead of a sparkline.
        #[arg(long)]
        json: bool,
    },

    /// Four-tier duplicate report (Phase 8b): exact-duplicate albums, within-album
    /// multi-format tracks, similar album names, and the same recording across
    /// albums. Read-only (cleanup goes through `organize`).
    Duplicates {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Limit to specific tiers (repeatable); default is all four.
        #[arg(long = "tier", value_enum)]
        tier: Vec<DupeTier>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },

    /// Library health audit (Phase 8c): missing critical tags, low bitrate,
    /// per-album ReplayGain coverage, and missing / low-resolution cover art.
    /// Read-only; always exits 0 (a deficiency is a report, not an error). The
    /// art-resolution, on-disk cover, and Opus R128 checks need `--root`.
    Audit {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Limit to specific tiers (repeatable); default is all.
        #[arg(long = "tier", value_enum)]
        tier: Vec<AuditTier>,
        /// Library root the relative track / cover paths hang off (enables the
        /// cover-file, art-resolution, and Opus R128 checks).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Bitrate floor in kbps for the bitrate tier.
        #[arg(long, default_value_t = conservatory_core::audit::DEFAULT_BITRATE_FLOOR)]
        bitrate_floor: u32,
        /// Minimum cover edge in pixels for the art-resolution tier.
        #[arg(long, default_value_t = conservatory_core::audit::DEFAULT_MIN_ART_PX.0)]
        min_art_px: u32,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },

    /// Strip stray APEv2 tags from MP3s by byte surgery (Phase 8c-iii). Dry-run
    /// by default (reports what would change); `--apply` removes them with a
    /// crash-safe write and a recorded undo; `--undo` restores from that record.
    /// The fix for the `audit ape` tier.
    Apestrip {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Library root the relative track paths hang off.
        #[arg(long)]
        root: PathBuf,
        /// Actually strip (default is a dry-run preview).
        #[arg(long)]
        apply: bool,
        /// Restore previously stripped files from the undo journal.
        #[arg(long, conflicts_with = "apply")]
        undo: bool,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },

    /// Library statistics (Phase 8c-ii): totals, format breakdown, bitrate,
    /// rating / genre distribution, top artists. Read-only. File sizes need
    /// `--root` (the schema does not store them); without it they read "n/a".
    Stats {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Library root the relative track paths hang off (enables file sizes).
        #[arg(long)]
        root: Option<PathBuf>,
        /// How many genres / artists to list.
        #[arg(long, default_value_t = 15)]
        top: usize,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },

    /// Snapshot the database to a consistent copy via `VACUUM INTO`, executed
    /// through the single-writer worker (spec §9). The target must not exist.
    Backup {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Output file for the snapshot (must not exist).
        out: PathBuf,
    },

    /// Replace the database with a `backup` snapshot (the documented replace
    /// path: sidecars cleared, atomic rename), then reopen it so migrations
    /// run. Run while nothing else has the database open.
    Restore {
        /// Path to the SQLite database to replace.
        db: PathBuf,
        /// Snapshot file produced by `backup`.
        backup: PathBuf,
        /// Allow replacing a corrupt target after validating the snapshot.
        #[arg(long)]
        force: bool,
    },

    /// Export or import `.m3u` playlists (Phase 8d). `export` writes a selector
    /// (a search expression or `vl:NAME`) to a portable playlist; `import`
    /// resolves a playlist's paths back to managed tracks and loads the queue.
    Playlist {
        #[command(subcommand)]
        action: PlaylistAction,
    },

    /// Inspect or initialize the user config file (Phase 10a, spec §10). The
    /// file lives at `$XDG_CONFIG_HOME/conservatory/config.toml`.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Listening-history scrobbling (Phase 9, off by default). Manage the
    /// service token, inspect the outbox, and drain queued listens.
    Scrobble {
        #[command(subcommand)]
        action: ScrobbleAction,
    },

    /// Set an album's cover image: write it into the album folder as cover.jpg
    /// and record `cover_path` + a refreshed accent (Phase 5d).
    SetCover {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Album id.
        album_id: i64,
        /// The image file to use as the cover.
        image: PathBuf,
        /// Library root the album folder hangs off.
        #[arg(long)]
        root: PathBuf,
    },

    /// Filter the library with the search grammar (spec §3.4). Uses the SQL fast
    /// path when the whole expression translates, else the in-memory evaluator.
    Search {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The search expression.
        query: String,
        #[arg(long, value_enum, default_value_t = Format::Tsv)]
        format: Format,
    },

    /// Manage podcast subscriptions (spec §8, Phase 6): subscribe to a feed,
    /// remove one, or refresh episodes via conditional GET. Only present when
    /// built with the `podcasts` plugin (the default).
    #[cfg(feature = "podcasts")]
    Podcast {
        #[command(subcommand)]
        action: PodcastAction,
    },

    /// Import subscriptions from an OPML file (spec §8): creates the shows and
    /// their tags, network-free. Run `podcast refresh` afterwards to pull
    /// episodes. Only present with the `podcasts` plugin.
    #[cfg(feature = "podcasts")]
    ImportOpml {
        /// Path to the SQLite database (created if absent).
        db: PathBuf,
        /// The OPML file to import.
        file: PathBuf,
    },

    /// Export every subscription (with tags + applePodcastsID) as OPML, to a
    /// file or stdout. Read-only. Only present with the `podcasts` plugin.
    #[cfg(feature = "podcasts")]
    ExportOpml {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Write to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// The graphic equalizer (Phase 5.5b, spec §6.2): show the active EQ, set a
    /// band, or manage named presets. The values apply to playback from the next
    /// loaded track; the live (instant) GUI sliders are Phase 5.5b-ii.
    Eq {
        #[command(subcommand)]
        action: EqAction,
    },

    /// The parametric equalizer (the 5.5b follow-on, spec §6.2): user-defined
    /// peaking bands at an arbitrary frequency / Q / gain, rendered into the
    /// `@eq` stage after the graphic bands. Applied to playback from the next
    /// loaded track.
    Peq {
        #[command(subcommand)]
        action: PeqAction,
    },

    /// The DSP modules (Phase 5.5c, spec §6.2): show or toggle the compressor,
    /// brick-wall limiter, and volume leveler. Applied to playback from the next
    /// loaded track.
    Dsp {
        #[command(subcommand)]
        action: DspAction,
    },

    /// Output settings (Phase 5.5c-ii, spec §6.5): the audio backend (mpv `ao`)
    /// and the resampler quality. The device picker is the GUI's (Phase 4c-ii).
    Output {
        #[command(subcommand)]
        action: OutputAction,
    },

    /// Developer tools: fixtures, and dumps of one engine layer at a time.
    #[command(hide = true)]
    Debug {
        #[command(subcommand)]
        action: DebugAction,
    },

    /// Track credits (19b-iii): list the people credits of the tracks matching a
    /// selector, one line per credit under its track. The selector is the search
    /// grammar (so `composer:` filters) and accepts `vl:NAME` for a Perspective;
    /// empty means every track. Read-only.
    Credits {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The selector: a search expression, or `vl:NAME` for a Perspective.
        query: Option<String>,
    },

    /// Audiobook tools (spec §3.8, Phase 7). Only present with the `audiobooks`
    /// plugin (the default). `import` / `set` land at 7a-iii.
    #[cfg(feature = "audiobooks")]
    Audiobook {
        #[command(subcommand)]
        action: AudiobookAction,
    },
}

/// The hidden `debug` verbs. Not part of the supported command surface.
#[derive(Subcommand)]
pub(crate) enum DebugAction {
    /// Load a synthetic library through the worker, then report the counts read
    /// back through the read pool.
    Fixture {
        /// Path to the SQLite database (created if absent).
        db: PathBuf,
        /// Fixture scale: small | medium | large | gate (50k tracks, the spec §13 scale).
        #[arg(long, default_value = "small")]
        scale: String,
    },
    /// Read an audio file's embedded tags and the cover-art accent. No database.
    Tags {
        /// Path to an audio file (flac / mp3 / opus / m4a / ...).
        file: PathBuf,
    },
    /// Dump the browse panes with counts and the leaf track total. Read-only.
    Facets {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Render every track's path from the default template and report
    /// collisions. Read-only.
    Paths {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Compare each album's stored shelf genre with the one its tags derive.
    /// Read-only.
    ShelfGenre {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Resolve a track's playback profile from the library's audio settings and
    /// print the libmpv `af` chain it renders to. Read-only.
    Dsp {
        /// Path to the SQLite database.
        db: PathBuf,
        /// A track id (omit for the first track in the library).
        track_id: Option<i64>,
    },
}

/// Audiobook verbs. Gated behind the `audiobooks` plugin so a music-only build
/// has no audiobook surface.
#[cfg(feature = "audiobooks")]
#[derive(Subcommand)]
pub(crate) enum AudiobookAction {
    /// Read a folder or a single audio file into a book draft and print it: the
    /// resolved title / authors / narrators / series and the ordered chapter
    /// list. Network-free, read-only, no database (Phase 7a-ii). Embedded M4B
    /// chapters need `ffprobe` on PATH; without it a single file reads as one
    /// whole-file chapter.
    DebugRead {
        /// The book folder (multi-file) or a single audio file.
        path: PathBuf,
    },

    /// Import one book (a folder or a single `.m4b`) into the library: resolve it
    /// into rows and move its files into the managed `Audiobooks/` tree via the
    /// journaled, undoable mover (spec §5.4, §5.7). Defaults to copy; a move/undo
    /// conflict refuses the import (nonzero exit) with nothing written. The
    /// source may be one book folder, one `.m4b`, or a whole author tree: a
    /// multi-book walk imports every discovered book (v0.4.4).
    Import {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The book folder (multi-file) or a single audio file.
        source: PathBuf,
        /// The managed library root the `Audiobooks/` tree hangs off.
        root: PathBuf,
        /// Consume the source files (move) instead of copying them.
        #[arg(long)]
        r#move: bool,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },

    /// Edit a book's metadata (Phase 7b-iii). Non-path fields (rating / starred /
    /// shelf genre / narrator) apply immediately. Path-affecting fields (title /
    /// year / author / series / series index) re-render the folder, so they need
    /// `--root` and re-shelve the book's files through the journaled mover; without
    /// `--apply` the move is previewed (dry-run). Undo is `organize --undo <job>`.
    Set {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The book id to edit.
        book_id: i64,
        /// Set the title (path-affecting).
        #[arg(long)]
        title: Option<String>,
        /// Set the release year (path-affecting).
        #[arg(long)]
        year: Option<i32>,
        /// Replace the author(s) (path-affecting); repeat or `;`-separate names.
        #[arg(long)]
        author: Vec<String>,
        /// Replace the narrator(s); repeat or `;`-separate names.
        #[arg(long)]
        narrator: Vec<String>,
        /// Set the series, or `""` to clear to standalone (path-affecting).
        #[arg(long)]
        series: Option<String>,
        /// Set the series index, e.g. `1` or `1.5` (path-affecting).
        #[arg(long)]
        series_index: Option<f64>,
        /// Set the rating (0–5).
        #[arg(long)]
        rating: Option<u8>,
        /// Set or clear the starred flag.
        #[arg(long)]
        starred: Option<bool>,
        /// Set the shelf genre (the single-valued path input, spec §5.2).
        #[arg(long)]
        shelf_genre: Option<String>,
        /// Library root (required when a path-affecting field changes).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Execute the re-shelve move (default previews it).
        #[arg(long)]
        apply: bool,
    },

    /// Play a book through the libmpv engine as one queue item (Phase 7c): the
    /// engine advances file to file across the book's chapters internally (no gap
    /// for an M4B; one loadfile per file for a multi-file book) and completes the
    /// book at the last file's EOF. Position persistence + resume land at 7c-ii.
    Play {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The book id to play.
        book_id: i64,
        /// Library root the relative chapter paths hang off (as for `organize`).
        root: PathBuf,
        /// Resume at the book's saved absolute position (spec §6.4) instead of
        /// starting from the beginning.
        #[arg(long)]
        resume: bool,
        /// Arm a sleep timer (Phase 6c-iii-d): minutes (e.g. `30`), `book`/`item`
        /// (end of the book), or `queue`. Playback pauses at the boundary.
        #[arg(long)]
        sleep: Option<String>,
    },

    /// Set a book's per-book playback overrides (Phase 7c-ii, spec §6.3): variable
    /// speed, Smart Speed, Voice Boost. Omitted flags are left unchanged; the
    /// resume position and finished state are preserved.
    Settings {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The book id.
        book_id: i64,
        /// Playback speed (e.g. `1.0`, `1.5`); clamped to the spoken-word range.
        #[arg(long)]
        speed: Option<f64>,
        /// Smart Speed (silence trimming) on/off.
        #[arg(long)]
        smart_speed: Option<bool>,
        /// Voice Boost (compression + voice EQ + leveler) on/off.
        #[arg(long)]
        voice_boost: Option<bool>,
    },

    /// List the audiobook shelf: every book with its denormalized author /
    /// narrator / series, progress, and derived state (New / In progress /
    /// Finished), ordered in-progress first (Phase 7b-i). Read-only; the headless
    /// view of the GUI shelf.
    List {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Optional filter expression (the §3.4 grammar, with the audiobook
        /// fields `author:`/`narrator:`/`series:`/`is:finished`). Omitted lists
        /// the whole shelf. Evaluated in memory, like the GUI shelf.
        expr: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Human)]
        format: Format,
    },
}

/// Equalizer verbs (Phase 5.5b).
#[derive(Subcommand)]
pub(crate) enum EqAction {
    /// Print the active EQ: each band's centre + gain, the selected preset, and
    /// the resolved `@eq` chain. Read-only.
    Show {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Set one band's gain in dB (clamped to ±24); marks the EQ a custom edit.
    #[command(allow_negative_numbers = true)]
    Set {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Band index, 0 (lowest) to 9 (highest).
        band: usize,
        /// Gain in dB (may be negative).
        gain: f64,
    },
    /// Manage named presets.
    Preset {
        #[command(subcommand)]
        action: EqPresetAction,
    },
}

/// Equalizer-preset verbs (Phase 5.5b).
#[derive(Subcommand)]
pub(crate) enum EqPresetAction {
    /// List every named preset with its band gains. Read-only.
    List {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Save the current EQ as a named preset (overwrites a same-named one).
    Save {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Preset name.
        name: String,
    },
    /// Load a named preset into the active EQ.
    Load {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Preset name.
        name: String,
    },
    /// Delete a named preset (`Flat` cannot be deleted).
    Delete {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Preset name.
        name: String,
    },
}

/// Whether a DSP module is on or off (the `dsp` verb's required state argument).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OnOff {
    On,
    Off,
}

impl OnOff {
    pub(crate) fn enabled(self) -> bool {
        matches!(self, OnOff::On)
    }
}

/// The Smart Speed aggressiveness level (spec §6.3): how hard the `@ss` silence
/// gate trims dead air when Smart Speed is on for a show / book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SmartSpeedArg {
    Gentle,
    Balanced,
    Aggressive,
}

impl SmartSpeedArg {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::Gentle => "gentle",
            Self::Balanced => "balanced",
            Self::Aggressive => "aggressive",
        }
    }
}

/// Parametric-EQ verbs (the 5.5b follow-on).
#[derive(Subcommand)]
pub(crate) enum PeqAction {
    /// Print every parametric band and the resolved `@eq` stage. Read-only.
    Show {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Add or replace one band (frequency 20-20000 Hz, Q 0.1-16, gain clamped
    /// to ±24 dB; at most 8 bands, indexes 0-7).
    #[command(allow_negative_numbers = true)]
    Set {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Band index, 0-7 (the band's stable identity).
        idx: i64,
        /// Centre frequency in Hz.
        frequency: f64,
        /// Q factor (higher = narrower).
        q: f64,
        /// Gain in dB (may be negative).
        gain: f64,
    },
    /// Remove one band by index.
    Remove {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Band index to remove.
        idx: i64,
    },
    /// Remove every parametric band.
    Clear {
        /// Path to the SQLite database.
        db: PathBuf,
    },
}

/// DSP-module verbs (Phase 5.5c). Each module's parameters persist while it is
/// off, so toggling it back on restores them; the optional flags edit those
/// parameters. Negative dB values are allowed (thresholds/ceilings).
#[derive(Subcommand)]
pub(crate) enum DspAction {
    /// Print the active DSP modules and the resolved `af` chain. Read-only.
    Show {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Enable/disable the compressor (`acompressor`), optionally setting params.
    #[command(allow_negative_numbers = true)]
    Comp {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Turn the compressor on or off.
        #[arg(value_enum)]
        state: OnOff,
        /// Threshold in dBFS (below which compression eases off).
        #[arg(long)]
        threshold: Option<f64>,
        /// Compression ratio (N:1).
        #[arg(long)]
        ratio: Option<f64>,
        /// Attack time in milliseconds.
        #[arg(long)]
        attack: Option<f64>,
        /// Release time in milliseconds.
        #[arg(long)]
        release: Option<f64>,
    },
    /// Enable/disable the brick-wall limiter (`alimiter`), optionally setting the
    /// ceiling.
    #[command(allow_negative_numbers = true)]
    Limiter {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Turn the limiter on or off.
        #[arg(value_enum)]
        state: OnOff,
        /// Output ceiling in dBFS.
        #[arg(long)]
        ceiling: Option<f64>,
    },
    /// Enable/disable the volume leveler (`dynaudnorm`), optionally setting params.
    Leveler {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Turn the leveler on or off.
        #[arg(value_enum)]
        state: OnOff,
        /// Target peak (0..1).
        #[arg(long)]
        target: Option<f64>,
        /// Gaussian window size (odd, 3..301; larger smooths the gain curve).
        #[arg(long)]
        gausssize: Option<u32>,
    },
    /// Set the global Smart Speed level (how hard the silence gate trims dead air
    /// when Smart Speed is on for a show / book).
    SmartSpeed {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The aggressiveness: gentle / balanced / aggressive.
        #[arg(value_enum)]
        level: SmartSpeedArg,
    },
}

/// Output verbs (Phase 5.5c-ii). The persisted backend / resampler are consumed
/// by the player host on the next load (and live, for the backend, via `ao-reload`
/// in the GUI). Avoid-resample stays the default; `high` only raises quality for
/// the unavoidable-resample case.
#[derive(Subcommand)]
pub(crate) enum OutputAction {
    /// Print the active output backend and resampler quality. Read-only.
    Show {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Set the output backend (mpv `ao` driver).
    Backend {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The backend: `auto` (mpv autoprobe) or a pinned driver.
        #[arg(value_enum)]
        backend: BackendArg,
    },
    /// Set the resampler quality.
    Resampler {
        /// Path to the SQLite database.
        db: PathBuf,
        /// `default` (mpv's resampler) or `high` (raised `audio-resample-*`).
        #[arg(value_enum)]
        quality: ResamplerArg,
    },
}

/// The output-backend choices (Phase 5.5c-ii). The kebab-case value is both the
/// stored `audio_state.output_backend` and the mpv `ao` driver name.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub(crate) enum BackendArg {
    Auto,
    Pipewire,
    Pulse,
    Alsa,
    Jack,
}

impl BackendArg {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            BackendArg::Auto => "auto",
            BackendArg::Pipewire => "pipewire",
            BackendArg::Pulse => "pulse",
            BackendArg::Alsa => "alsa",
            BackendArg::Jack => "jack",
        }
    }
}

/// The resampler-quality choices (Phase 5.5c-ii), mapped to core's enum.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub(crate) enum ResamplerArg {
    Default,
    High,
}

impl ResamplerArg {
    pub(crate) fn to_core(self) -> ResamplerQuality {
        match self {
            ResamplerArg::Default => ResamplerQuality::Default,
            ResamplerArg::High => ResamplerQuality::High,
        }
    }
}

/// Podcast subscription verbs (spec §9). Gated behind the `podcasts` plugin so
/// the music-only build does not expose them.
#[cfg(feature = "podcasts")]
#[derive(Subcommand)]
pub(crate) enum PodcastAction {
    /// Subscribe to a feed URL: fetch it, create the show, and pull its
    /// episodes. Re-adding an existing feed just refreshes it (idempotent).
    Add {
        /// Path to the SQLite database (created if absent).
        db: PathBuf,
        /// The RSS/Atom feed URL.
        url: String,
        #[arg(long, value_enum, default_value_t = Format::Tsv)]
        format: Format,
    },
    /// Unsubscribe: delete a show and cascade its episodes / state / queue rows.
    Remove {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The show id to remove.
        show_id: i64,
    },
    /// Re-poll subscriptions with conditional GET and upsert new episodes. With
    /// a show id, refreshes just that show; otherwise refreshes all.
    Refresh {
        /// Path to the SQLite database.
        db: PathBuf,
        /// A single show id to refresh (omit to refresh every subscription).
        show_id: Option<i64>,
        #[arg(long, value_enum, default_value_t = Format::Tsv)]
        format: Format,
    },
    /// Download an episode's audio into the managed tree (spec §5.3) and record
    /// its `audio_path`. Uses the show's stored Basic-auth credentials if any.
    Download {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The episode id to download.
        episode_id: i64,
        /// Library root the managed `Podcasts/` tree hangs off.
        #[arg(long)]
        root: PathBuf,
    },
    /// Prune downloaded episodes beyond a show's `keep_count` (retention, Phase
    /// 6b-ii-c-3-b): delete the oldest downloads' files and revert them to
    /// stream-only. Dry-run by default (lists what would go); `--apply` deletes.
    Prune {
        /// Path to the SQLite database.
        db: PathBuf,
        /// A single show id (omit to prune every subscription).
        show_id: Option<i64>,
        /// Library root the managed `Podcasts/` tree hangs off.
        #[arg(long)]
        root: PathBuf,
        /// Actually delete the files (default: dry-run preview only).
        #[arg(long)]
        apply: bool,
    },
    /// List episodes with their triage state (spec §3.7): a show's episodes, or
    /// a triage bucket across all subscriptions. Read-only.
    Episodes {
        /// Path to the SQLite database.
        db: PathBuf,
        /// A single show id (its episodes, newest first).
        #[arg(long, conflicts_with = "bucket")]
        show: Option<i64>,
        /// A triage bucket across all shows: inbox | queue | played (default inbox).
        #[arg(long)]
        bucket: Option<String>,
        #[arg(long, value_enum, default_value_t = Format::Tsv)]
        format: Format,
    },
    /// Set an episode's played state (triage, spec §3.7): played | unplayed |
    /// archived. Preserves the starred flag; `unplayed` rewinds the position.
    Mark {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The episode id.
        episode_id: i64,
        /// played | unplayed | archived.
        state: String,
    },
    /// Star or unstar an episode (triage, spec §3.7).
    Star {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The episode id.
        episode_id: i64,
        /// Unstar instead of star.
        #[arg(long)]
        off: bool,
    },
    /// Show or set a show's per-show overrides (spec §3.7). With no flags it
    /// prints the current settings; `--speed` sets the playback speed (Phase
    /// 6b-ii-c-3-a). Smart Speed / Voice Boost filters are Phase 6c.
    Settings {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The show id.
        show_id: i64,
        /// Set the playback speed (e.g. 1.5); omit to just view.
        #[arg(long)]
        speed: Option<f64>,
    },
    /// Print the resolved `af` chain for an episode (Phase 6c debug): its
    /// spoken-word profile (Smart Speed / Voice Boost from the show settings)
    /// composed with the persisted EQ + DSP. Read-only.
    DebugChain {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The episode id.
        episode_id: i64,
    },
    /// Show listening totals: sessions, time listened, audio covered, and the
    /// wall-clock time Smart Speed saved (Phase 6c-ii). Read-only.
    Stats {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// List an episode's stored chapters (Phase 6c-iii). Read-only.
    Chapters {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The episode id.
        episode_id: i64,
    },
}

#[derive(Subcommand)]
pub(crate) enum ReplaygainAction {
    /// Scan the matched tracks' albums and write ReplayGain (dry-run by default).
    Scan {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to scan.
        query: String,
        /// Library root the relative track paths hang off.
        #[arg(long)]
        root: PathBuf,
        /// Run rsgain and write tags (default is a dry-run report).
        #[arg(long)]
        apply: bool,
        /// Reference loudness in LUFS (RG 2.0 default is -18).
        #[arg(long, default_value_t = DEFAULT_TARGET_LUFS)]
        target_lufs: f64,
    },
}

#[derive(Subcommand)]
pub(crate) enum TagAction {
    /// Set one or more `field=value` across the matched tracks. Fields:
    /// title, artist, rating (track); album, albumartist, year, shelfgenre
    /// (album); genre (raw multi-value, `;`-separated).
    Set {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to edit.
        query: String,
        /// One or more assignments, e.g. `year=1992` `genre=Electronic; Ambient`.
        #[arg(required = true)]
        assignments: Vec<String>,
        /// Library root (required only when a path-affecting field changes).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Write the edits and perform any moves. Defaults to a read-only preview.
        #[arg(long)]
        apply: bool,
    },
    /// Search-and-replace a substring within a single text field across the
    /// matched tracks. Fields: title, artist (track); album, shelfgenre (album).
    Replace {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Search expression selecting the tracks to edit.
        query: String,
        /// Field to edit: title | artist | album | shelfgenre.
        field: String,
        /// Substring to find.
        find: String,
        /// Replacement text.
        replace: String,
        /// Library root (required only when a path-affecting field changes).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Write the edits and perform any moves. Defaults to a read-only preview.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum PlaylistAction {
    /// Resolve a selector and write the matched tracks to a `.m3u` (Phase 8d).
    /// The selector is the search grammar (spec §3.4) and accepts `vl:NAME` for
    /// a saved Perspective. Paths are root-relative unless `--absolute`.
    Export {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The selector: a search expression, or `vl:NAME` for a Perspective.
        query: String,
        /// The `.m3u` / `.m3u8` file to write.
        out: PathBuf,
        /// Library root the relative track paths hang off (required for
        /// `--absolute`; otherwise paths are written root-relative as stored).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Write absolute file paths (root-joined) instead of root-relative.
        #[arg(long, requires = "root")]
        absolute: bool,
    },
    /// Read a `.m3u`, resolve its paths to managed tracks, and load the queue
    /// (Phase 8d). Appends by default; `--replace` replaces the queue. Paths
    /// that match no managed track are reported, not fatal.
    Import {
        /// Path to the SQLite database.
        db: PathBuf,
        /// The `.m3u` / `.m3u8` file to read.
        input: PathBuf,
        /// Library root, to map absolute playlist paths back to root-relative.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Replace the queue instead of appending to it.
        #[arg(long)]
        replace: bool,
    },
    /// Create a static (frozen, hand-ordered) playlist (Phase 16d). Prints its id.
    CreateStatic {
        db: PathBuf,
        /// The playlist name.
        name: String,
    },
    /// Create a smart (live-query) playlist (Phase 16d). Prints its id. `query`
    /// is the search grammar (spec §3.4); `--limit` caps it; `--order` prioritises
    /// (added / rating / lastplayed / title / artist).
    CreateSmart {
        db: PathBuf,
        /// The playlist name.
        name: String,
        /// The search expression the smart playlist tracks.
        query: String,
        /// Cap the materialised set at this many tracks.
        #[arg(long)]
        limit: Option<i64>,
        /// Prioritisation: added | rating | lastplayed | title | artist.
        #[arg(long)]
        order: Option<String>,
    },
    /// Append the tracks matching a selector to a static playlist (Phase 16d).
    Add {
        db: PathBuf,
        /// The target static playlist (its id, or its name).
        playlist: String,
        /// A search expression / `vl:NAME` selecting the tracks to append.
        query: String,
    },
    /// List all playlists (Phase 16d).
    List { db: PathBuf },
    /// Materialise a playlist and print its tracks (Phase 16d): a static list in
    /// order, or a smart query resolved with its limit and order.
    Show {
        db: PathBuf,
        /// The playlist (its id, or its name).
        playlist: String,
    },
    /// Delete a playlist (Phase 16d). Its entries cascade away.
    Delete {
        db: PathBuf,
        /// The playlist (its id, or its name).
        playlist: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum ConfigAction {
    /// Print the resolved config-file path.
    Path,
    /// Print the effective config (the file merged over defaults; all defaults
    /// if no file exists yet). Rendered as TOML.
    Show,
    /// Write a default config file if none exists. Never clobbers an existing
    /// one; prints the path either way.
    Init,
}

#[derive(Subcommand)]
pub(crate) enum ScrobbleAction {
    /// Show the scrobble config (enabled + service) and the queued-listen count.
    Status {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Manage the service token in libsecret (never stored in the config file).
    Token {
        #[command(subcommand)]
        action: ScrobbleTokenAction,
    },
    /// Force one drain pass now: submit ready queued listens to the service.
    Flush {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Validate the stored token against the service.
    Test,
    /// Connect a Last.fm account (the desktop web-auth flow). Run once with no
    /// argument to get a request token and the approval URL; approve it in a
    /// browser, then run again with `--token <token>` to store the session key.
    Connect {
        /// The approved request token from the first step. Omit to start the flow.
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum ScrobbleTokenAction {
    /// Store (or replace) the service token.
    Set {
        /// The user token (ListenBrainz) to store.
        token: String,
        /// Which service the token is for; defaults to the configured service.
        #[arg(long)]
        service: Option<String>,
    },
    /// Remove the stored token for a service.
    Clear {
        /// Which service to clear; defaults to the configured service.
        #[arg(long)]
        service: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum QueueAction {
    /// Append tracks to the queue tail.
    Add {
        /// Path to the SQLite database.
        db: PathBuf,
        /// Track ids to enqueue, in order.
        track_ids: Vec<i64>,
    },
    /// Print the queue in order.
    List {
        /// Path to the SQLite database.
        db: PathBuf,
    },
    /// Remove the entry at a 0-based position.
    Remove {
        /// Path to the SQLite database.
        db: PathBuf,
        /// 0-based position to remove.
        position: i64,
    },
    /// Empty the queue.
    Clear {
        /// Path to the SQLite database.
        db: PathBuf,
    },
}

/// The compile-time plugins this binary was built with (spec §2.2). The match
/// on an empty slice (rather than `is_empty`) keeps clippy's compile-time-
/// constant lints quiet across both feature sets.
pub(crate) fn plugin_list() -> String {
    let plugins: &[&str] = &[
        #[cfg(feature = "podcasts")]
        "podcasts",
        #[cfg(feature = "audiobooks")]
        "audiobooks",
    ];
    match plugins {
        [] => "none (music-only build)".to_string(),
        _ => plugins.join(", "),
    }
}
