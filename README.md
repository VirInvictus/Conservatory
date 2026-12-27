<p align="center">
  <img src="logo.svg" alt="Conservatory" width="240">
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Language-Rust-blue" alt="Language: Rust"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-blue.svg" alt="License: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/GTK-4.14%2B-4a86cf" alt="GTK 4.14+">
  <img src="https://img.shields.io/badge/status-v0.13.0%20%C2%B7%20in%20development-brightgreen" alt="Status: v0.13.0, in development">
</p>

---

# Conservatory

<p align="center">
  <img src="docs/screenshots/library.png" alt="Conservatory's music library: three-column Columns UI facets over genre, album artist, and album, with a rated track list and the player bar">
</p>

**Calibre for audio.** A native GTK4 desktop app that owns and organizes your music, podcasts, and audiobooks on disk, browses them like foobar2000, and plays them from one queue.

The database is the source of truth: Conservatory files your audio into a tidy tree, the way Calibre files your books, and plays it back through a libmpv engine good enough to replace deadbeef as your daily player. A music track, a podcast episode, and an audiobook chapter can sit next to each other in the same queue. That mixed queue is the whole point.

## Table of contents

- [What you get](#what-you-get)
- [Why it exists](#why-it-exists)
- [Installing and building](#installing-and-building)
- [Quick start](#quick-start)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [How it is built](#how-it-is-built)
- [Project status](#project-status)
- [Documentation](#documentation)
- [Contributing](#contributing)
- [License](#license)

## What you get

**A library manager.** Point it at a folder and get an organized, database-owned library. It reads the embedded tags, resolves a single shelf genre, renders a path from a template (`Genre / Album Artist / Album /` by default), and moves the files to match. Every move is dry-run previewed, journaled for undo, and roll-forward recoverable after a crash. Curated metadata is written back into the files, so the tree stays portable and a wipe-and-reimport rebuilds it. Tags edited in another program come back in with `update`, which previews every difference and leaves ratings, play counts, and shelf genres alone.

**A Columns UI browser.** The music surface is a faceted, hierarchical browser in the foobar2000 / deadbeef-cui style: Genre into Album Artist into Album panes (the number of panes is configurable), a sortable multi-select track list with album-art thumbnails, and an always-on filter bar driven by the full Calibre-style search grammar (`genre:ambient AND year:>=1990`, hierarchical tags, virtual libraries, boolean logic). Saved Perspectives keep your favourite views a click away.

**A real player, not a previewer.**

- Gapless playback and head-staged per-track ReplayGain
- A live audio chain: a 10-band graphic EQ with presets, plus a DSP rack (compressor, brick-wall limiter, leveler)
- Output-device and resampler selection
- A persistent transport bar, a drag-and-drop queue, launch-resume paused where you left off
- MPRIS2, media keys, headset buttons, and a sleep-suspend inhibitor while playing

**A podcast client.** A full one, not a bolt-on. Conditional-GET fetching, OPML import and export, per-show credentials, and downloads; an Inbox into Queue into Played triage tab; episodes that play in the same queue as your music and resume to the second; per-show speed, Smart Speed (silence skipping), and Voice Boost; chapters, time-saved accounting, and a sleep timer.

**Audiobooks.** The third tab, modeled on Cozy and Audiobookshelf: a cover-grid shelf, per-book resume, chapter navigation, bulk metadata editing, and the same spoken-word engine the podcasts use (variable speed, Smart Speed, Voice Boost). A whole book is one item in the queue; an M4B or a folder of chapter files both work.

**Library health tools.** A read-only audit suite (run from the CLI): integrity and decode checks (`verify`), four-tier duplicate detection (`duplicates`), tag and ReplayGain and cover-art audits (`audit`), library statistics (`stats`), stray APE-tag detection and stripping (`apestrip`), and `.m3u` playlist export and import. The database itself has `backup` (a consistent `VACUUM INTO` snapshot through the single-writer worker) and `restore` (the documented replace path), so the curated layer a re-import cannot rebuild has its escape hatch.

**A look you will not want to close.** A fixed Kanagawa Dragon theme, album art across the browse and an accent colour pulled from each cover, an informative now-playing bar, a Now Playing drawer with a real-time spectrum visualizer, and a Preferences window backed by a plain `config.toml`.

## Why it exists

Linux has players and it has taggers, but nothing manages a music collection as a database the way Calibre manages books. deadbeef and friends play files in place and leave the organizing to you. Beets organizes from a terminal but is not a daily-driver player. And podcasts live in a separate app entirely, with their own queue, their own engine, their own idea of what "next" means. Conservatory is the one app that owns the library, browses it like foobar2000, plays it like a real player, and puts a podcast episode and an album track in the same queue.

Four commitments, in priority order:

1. **The database owns the library.** SQLite is the source of truth for organization and curated metadata; the app owns the on-disk layout and moves files to match it. That trust is spent carefully: dry-run preview, an undo journal, and embedded-tag write-back so files stay self-describing.
2. **Calibre-shaped, Columns UI browse.** Every list view is a queryable database, backed by the full Calibre-style search expression grammar.
3. **One engine, one queue, three media types.** Music tracks, podcast episodes, and audiobooks share a single libmpv engine and a single play queue. Each item carries its own playback profile: gapless and ReplayGain for an album track, Smart Speed and Voice Boost for a spoken-word one.
4. **A daily-driver player.** For libraries Conservatory manages, it is the place you listen. This is not optional: because Conservatory moves files, an external player's in-place references go stale the moment a library is re-shelved.

> Conservatory absorbed Brandon's earlier podcast client, **Belfry**: its single-writer SQLite worker, its Smart Speed / Voice Boost engine, and its Inbox into Queue into Played triage all live here now. Belfry is retired; the podcast story lives entirely in Conservatory.

## Installing and building

Conservatory runs from source. There is no packaged release yet.

System build dependencies (Fedora 44):

```bash
sudo dnf install gtk4-devel mpv-libs-devel sqlite-devel pipewire-devel
# The audio chain rides the full (GPL) ffmpeg build: RPM Fusion's ffmpeg-libs, not ffmpeg-free-libs
sudo dnf install --setopt=install_weak_deps=False ffmpeg-libs
```

Build and test:

```bash
cargo build --workspace
cargo test --workspace

# The CI gate (matches the portfolio):
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

A music-only build (no podcast or audiobook code compiled in) is `--no-default-features`; CI keeps it green alongside the full build.

## Quick start

```bash
# Import a folder into a database-owned library (copies by default; --move consumes the originals)
cargo run -p conservatory-cli -- import library.db /path/to/album ~/Music/Conservatory

# A shelf genre is the path-affecting curation decision: set it on an album, then re-render the tree
cargo run -p conservatory-cli -- shelf-genre-set library.db 3 Ambient
cargo run -p conservatory-cli -- organize library.db ~/Music/Conservatory --apply

# Search it with the full grammar
cargo run -p conservatory-cli -- search library.db 'genre:ambient AND year:>=1990'

# Shape the tone: the 10-band graphic EQ plus user-defined parametric bands
cargo run -p conservatory-cli -- eq set library.db 2 3
cargo run -p conservatory-cli -- peq set library.db 0 250 2 -6

# Subscribe to a podcast and pull its episodes
cargo run -p conservatory-cli -- podcast add library.db https://example.com/feed.xml
cargo run -p conservatory-cli -- podcast refresh library.db

# Audit the library
cargo run -p conservatory-cli -- verify library.db 'genre:ambient' --root ~/Music/Conservatory
cargo run -p conservatory-cli -- duplicates library.db

# Launch the browse + playback window (the second argument is the library root)
cargo run -p conservatory -- library.db ~/Music/Conservatory
```

The CLI mirrors the GUI: every non-graphical action has a verb, which is how the engine stays testable. Run `conservatory-cli --help` for the full set.

## Keyboard shortcuts

A few of the most useful; the [full keymap](docs/keymap.md) has the rest.

| Key | Action |
|-----|--------|
| `Ctrl+F` | Focus the filter bar (the full search grammar) |
| `Alt+1` / `Alt+2` / `Alt+3` | Switch Music / Podcasts / Audiobooks |
| `Ctrl+U` | Show or hide the queue drawer |
| `Ctrl+P` | Show or hide the track-properties inspector |
| `Ctrl+I` | Show or hide the Now Playing drawer (with the spectrum) |
| `Ctrl+E` | Edit metadata for the selection (bulk editor) |
| `Ctrl+Enter` | Append the selection to the queue |
| `Ctrl+M` | Stop after the current item |
| `Ctrl+J` | Jump to the playing track |
| `S` | Sleep-timer menu |
| `Ctrl+,` | Preferences |

## How it is built

Five workspace crates, plus the shared `vir-search` and `vir-gtk` libraries consumed as branch-tracking git deps, on the discipline that every non-GUI surface stays CLI-testable. Music is the native program; podcasts and audiobooks are **compile-time plugins** (feature-gated crates, on by default), with all schema living in core's single migration ledger.

- `conservatory-core`: the headless data layer and the music engine: SQLite worker, all migrations, the import pipeline, the file mover, the playback host and profiles, and the unified queue.
- `vir-search` (shared, a git dep rather than a workspace member): the Calibre-shaped search expression language, extracted with Atrium into its own crate (see [`docs/search-grammar.md`](docs/search-grammar.md)); `vir-gtk`, the shared widget kit behind Atrium and Viaduct, rides the same way.
- `conservatory-podcasts`: the absorbed Belfry podcast subsystem.
- `conservatory-audiobooks`: the audiobook subsystem.
- `conservatory-cli`: the headless binary.
- `conservatory`: the GTK4 binary, on plain GTK4 with its own flat Kanagawa Dragon stylesheet (spec §2.4).

**Stack:** Rust 2024, GTK 4.14+ (plain GTK4, with an owned flat Kanagawa Dragon stylesheet in place of a theming toolkit), SQLite via `rusqlite` (bundled, FTS5, single-writer worker + read pool + WAL), `tokio`. libmpv via `libmpv2`, with the audio chain riding ffmpeg's `volume` / `equalizer` / `acompressor` / `alimiter` / `dynaudnorm` / `silenceremove` filters and `scaletempo2` for variable speed. `lofty` for tag read and write, `image` for cover decode and accent extraction, `reqwest` + `feed-rs` + `quick-xml` + `ammonia` for podcasts, `oo7` for libsecret credentials, `zbus` for MPRIS2. The spectrum visualizer taps Conservatory's own output node through `pipewire` (not the whole device, so other apps do not move the bars) and runs its own FFT with `realfft`. Meson wraps Cargo for Flatpak packaging. Memory budget: under 200 MB idle, under 300 MB active on a 50k-track library (spec §13).

## Project status

**v0.13.0. A music library manager, a real player, a full podcast client, and an audiobook player in one app, in development toward the daily-driver bar.** The managed tree is laid out as `Music/ | Podcasts/ | Audiobooks/` under the library root.

Shipped, by phase (the [roadmap](roadmap.md) carries the sub-phase detail, the [patchnotes](patchnotes.md) the per-release notes):

- **1 to 3:** the data layer, the headless manager (import / organize / move), and the Columns UI browser with the search grammar.
- **4 and 5:** the libmpv player and unified queue; bulk editing, embedded write-back, and ReplayGain scanning.
- **5.5:** the audio engine (EQ, DSP rack, output quality) behind a Sound preferences page.
- **6:** podcasts, absorbing Belfry (fetch, triage, Smart Speed, Voice Boost, chapters, sleep timer).
- **7:** audiobooks (shelf, import, per-book resume, chapter navigation, bulk edit).
- **8:** the library maintenance suite (integrity, duplicates, audits, stats, APE stripping, playlists).
- **10:** the `config.toml`-backed Preferences window.
- **11:** Columns UI polish (the properties inspector, the status bar, the Now Playing drawer, transport conveniences).
- **12:** the visual identity (Kanagawa Dragon theme, album art across the browse, an enriched now-bar, the spectrum visualizer).
- **13:** the sleekness pass (a layout fix, empty states, toasts, an internal tidy, bundled typography, and deadbeef-cui browser parity).
- **14:** a `--debug` diagnostic mode (SQL, IO, network, and memory to stderr on filterable channels). See [`docs/debugging.md`](docs/debugging.md).
- **17:** player table-stakes (shuffle, repeat, context-aware ReplayGain, queue-vs-playlist clarity).
- **18** (the `0.2.0` milestone): accent-insensitive search and configurable browse columns.
- **26** (the `0.3.0` milestone): the Hyprland-native redesign onto plain GTK4 with an owned flat Kanagawa Dragon stylesheet, no external theming toolkit; see [`docs/hyprland.md`](docs/hyprland.md).
- **9** (optional, off by default): listening-history scrobbling to ListenBrainz or Last.fm, a local-first one-way outbox, enabled and configured in Preferences → Sync. Full scrobbler behaviour: a now-playing indicator on the service, and the standard submission rule (a 30-second floor, then half the track or four minutes), stamped with the play's start time.
- **19** (the `0.4.4` milestone): the waveform seek bar (a loudness-envelope scrubber in the transport bar), drag-and-drop import onto the window, the full-screen Now Playing view with local lyrics, and richer navigable credits from local tags (`composer:` in the grammar, a credits inspector section).
- **The 0.5.0 interaction tier:** rating drag-sweep, inline cell editing with clear-to-empty, mixed-kind static playlists (episodes and audiobooks in one playlist, with a drag-reorder editor), the inspector's multi-select aggregate, a tighter facet-pane density, and the per-row cover column off by default with an optional row-line / zebra setting.
- **The 0.6.0 consumer wave:** the gtk4 0.11 platform bump and the vir-gtk 1.4.0 widget kit (the hand-rolled dialogs moved into the shared kit), with vir-search 1.4.2's parser hardening riding along.
- **0.7.0, the data-safety stamp:** the `backup` and `restore` verbs (a consistent `VACUUM INTO` snapshot through the single-writer worker; the documented replace path with a checkpoint, an atomic rename, and post-restore reopen), GUI startup roll-forward recovery, and move-mode sidecar-cover journaling.
- **0.8.0, the blitz hardening:** the final-audit execution wave (the backup restore crash window closed, the move-preview promise kept, the importers' pre-commit integrity, the threading lane (no main-thread `block_on` freezes, no silent worker failures), the podcast fetch cap, and the docs reconciliation).
- **0.9.0, the real-library gate and the browse interaction lane:** the full-library move-safety pass passed (byte-identical undos, crash-replay to completion) and the 50k memory gate measured, both against a working copy of the real library; six real-library defects fixed (a multi-byte name panic, Windows-forbidden characters in rendered paths, unreadable conflict reports, cover writes outside the root, `organize` skipping the recovery gate, plus the confirmed-prior mover and search wave); the mem_check harness (one-command memory gate); double-click plays and editing moved to `Ctrl+E` / `Alt+Enter` / the context menu; the facet-click and double-click freezes lifted (one model splice, batched off-thread queue writes); every UI icon bundled so nothing depends on the desktop icon theme; and the GNOME Circle readiness half-landed (`.doap`, validating metainfo, the criteria assessed).
- **0.9.1, the browse follow-ups:** shuffle is engine-authoritative (toggling it reshuffles the engine's live queue around the playing item and mirrors the returned permutation into the DB, so a stale UI snapshot can no longer skip the reorder) and cover decodes drain through a budgeted idle queue (8 ms slices at idle priority) instead of stalling a cold facet bind.
- **0.9.2, the gate-defect wave:** the engine-side trio of the real-library gate's tracker issues fixed: album-merge imports render one tree from the matched album row (a matched group renders from the row's fields with NULL holes backfilled, so two genre-shelved copies of one album land in one folder and a fresh `organize` plans nothing), undo prunes the canonical covers the resync wrote into abandoned folders (folders another album now claims keep theirs), and move-mode imports journal sibling `.lrc` lyrics beside their audio so consumed source folders end empty.
- **0.10.0, the master-store browse:** the leaf track list became a stable master store with an incremental id-membership filter (the deadbeef-cui shape, tracker issue #10): facet and search switches narrow the loaded library in place instead of re-projecting and rebuilding ~11k row objects per click. Measured on the new `CONSERVATORY_BENCH` harness: ~10 ms per facet switch at the 11k real-library scale and ~36 ms at the §13 50k design scale (the worst-case lift back to `[All]`: ~28 ms / ~92 ms), all inside the §13 100 ms budget that motivated the issue; the per-switch row churn that drove the memory spikes is gone, and the sorter and glyph walks stop cloning a full row payload per row.
- **0.10.1, the Release-mint fix (issue #11):** the Release workflow reads the annotated tag object locally (force-restored after checkout, object-type guarded) instead of minting the body with the unreliable `--notes-from-tag`; one `for-each-ref` read now serves both the verbatim body and the title. Release automation only; the app is unchanged.
- **0.10.2, scrobble duration floor:** unknown-duration EOF no longer bypasses the floor; four-minute stream eligibility is preserved.

Not built yet: the 1.0 endgame. The real-library verification session has run (the move-safety pass passed; the 50k memory gate measured over budget), and the tracker issues from that session are resolved: 0.9.2 cleared the three engine-side defects (#7, #8, #9) and 0.10.0 cleared the facet-latency one (#10). The 50k idle memory budget (§13) remains the open gate item: 230 MB measured against the 200 MB budget, attributed to per-row content, with the row-object diet as the remaining lane. What also remains is the sandboxed install-and-run pass, the screenshots, and the Flathub submission. The roadmap has the full picture.

- **0.10.3, keep imports and undo consistent:** Imports and undo preserve file and database paths, and duplicate reports cover compilation albums and multiple discs.
- **0.10.4, validate snapshots before restore:** Restore checks the staged snapshot, and a corrupt target requires explicit permission.
- **0.10.5, fix queue replacement, ratings, and cover repaint:** Queue replacement preserves track order, ratings and cover repaint work in the track list, and playback validates source arguments.
- **0.10.6, keep audiobook parts and sidecars together:** Audiobook imports preserve sidecars and disc order, and reorganization checks its managed paths.
- **0.10.7, keep podcast downloads and chapters reliable:** Chapter fetches are bounded, feeds get distinct folders, and download and retention validate their paths.
- **0.10.8, make CLI previews read-only and restore playback parity:** CLI previews leave the library intact, search expands saved Perspectives, and the player restores audiobook cursors.

- **0.10.9, make write-back and diagnostics reliable:** Large write-back jobs keep their credits, the memory harness cleans up on error, and audio settings reject non-finite values.

- **0.10.10, keep playback, queues, and scrobbles in sync:** Multi-file books resume paused, podcast and audiobook queues match the player, and each scrobble service drains its own outbox.

- **0.10.11, desktop lifecycle and spectrum:** Browse keeps a bounded cover cache, Now Playing clears at queue end, and the spectrum rests when playback stops. Preferences shows settings the app uses.
- **0.10.12, verified moves:** Replaying or undoing a move checks that a file is the one the job moved, not just one with the same path and size. Undo leaves replaced files alone and names them.
- **0.11.0, honest verification:** `verify` separates files it could not check from corrupt ones, with its own exit status. `--strict` ties results to the SHA-256 of the checked bytes, and `--manifest` exports them as JSON.
- **0.11.1, smaller modules:** The browse window and the command line are split by area. Nothing changes in use.
- **0.12.0, scriptable CLI:** JSON and TSV output survives any title, failed writes and feeds set the exit status, and developer verbs move into a hidden `debug` group.
- **0.13.0, outside tag edits:** `update` brings tags changed in Picard, Kid3, or `rsgain` into the database, as a preview first, and keeps ratings, plays, and shelf genres.

## Documentation

- [`spec.md`](spec.md): the design contract. Read it before changing semantics.
- [`roadmap.md`](roadmap.md): the phased plan, in independently shippable sub-phases.
- [`patchnotes.md`](patchnotes.md): release notes, newest at top.
- [`ATTRIBUTIONS.md`](ATTRIBUTIONS.md): design lineage, dependency licenses, and the GPL-3 chain analysis.
- [`docs/`](docs/): design references for [schema](docs/schema.md), [import](docs/import.md), [path templates](docs/path-template.md), [genre normalization](docs/genre-normalization.md), [the file mover](docs/mover.md), [cover accent](docs/accent.md), [the search grammar](docs/search-grammar.md), [libmpv profiles](docs/libmpv-profiles.md), [the audiobook reader](docs/audiobook-reader.md), [the theme](docs/theme.md), [debugging](docs/debugging.md), and the [keymap](docs/keymap.md).

## Contributing

I'm a college student in my late thirties with no professional industry experience yet; Conservatory is one in a string of native Linux desktop apps I'm building to learn the craft and assemble a portfolio. I came from foobar2000 and Directory Opus, and I keep a large Calibre library. What Calibre does for my books, nothing did for my music, so I am building it.

I develop on Fedora 44 on a ThinkPad T14s AMD Gen 6, and that is the only environment I can honestly support. Contributions are welcome, but please understand that I can only test against my own setup.

When something misbehaves, run either binary with `--debug` for a verbose diagnostic stream (SQL with timings, file IO, network requests, and memory) on stderr. [`docs/debugging.md`](docs/debugging.md) covers the four channels and how to narrow them with `RUST_LOG`.

## On the site

The [Conservatory entry](https://virinvictus.github.io/codex/conservatory/) in the Vir Invictus software catalogue.

## License

GPL-3.0-or-later. The license is forced by the GPL libraries the player links, not by a call Conservatory makes: libmpv links a GPL ffmpeg build (the filters the audio chain rides), and librubberband (GPL-2-or-later) where the build carries it. See [`ATTRIBUTIONS.md`](ATTRIBUTIONS.md) for the full chain.

## Support

If Conservatory's useful to you and you'd like to chip in:

- liberapay · [liberapay.com/bdkl](https://liberapay.com/bdkl/)
- bitcoin
  ```
  bc1qkge6zr45tzqfwfmvma2ylumt6mg7wlwmhr05yv
  ```
