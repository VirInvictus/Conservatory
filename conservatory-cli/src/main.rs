//! Conservatory headless CLI. The batch surface that pairs with the GUI (the
//! Hermitage / CalibreQuarry / Belfry pattern): every non-graphical action has
//! a verb, which is how the engine stays testable. The verbs (import, organize,
//! search, tag, queue, podcast, audiobook, the maintenance suite, and
//! backup/restore) are spec §9's surface; the `debug` verbs are Phase 1's
//! smoke tests.

mod args;
mod cmd;
mod format;
mod select;

use anyhow::{Context, Result};
use clap::Parser;
use conservatory_core::VerifyOptions;

#[cfg(feature = "audiobooks")]
use crate::args::AudiobookAction;
use crate::args::{Cli, Command, ReplaygainAction, plugin_list};
use crate::cmd::analysis::{run_replaygain_scan, run_verify, run_waveform};
use crate::cmd::apestrip::run_apestrip;
#[cfg(feature = "audiobooks")]
use crate::cmd::audiobooks::{
    AudiobookSetArgs, audiobook_debug_read, run_audiobook_import, run_audiobook_list,
    run_audiobook_play, run_audiobook_set, run_audiobook_settings,
};
use crate::cmd::backup::{run_backup, run_restore};
use crate::cmd::config::config_cmd;
use crate::cmd::debug::{
    debug_dsp, debug_facets, debug_fixture, debug_paths, debug_roundtrip, debug_shelf_genre,
    debug_tags,
};
use crate::cmd::import::{import, run_set_cover};
use crate::cmd::maint::{run_audit_verb, run_duplicates, run_stats_verb};
use crate::cmd::organize::{organize, shelf_genre_set};
use crate::cmd::play::play;
use crate::cmd::playlist::playlist;
#[cfg(feature = "podcasts")]
use crate::cmd::podcasts::{podcast, run_export_opml, run_import_opml};
use crate::cmd::queue::queue;
use crate::cmd::scrobble::run_scrobble;
use crate::cmd::search::{credits, search};
use crate::cmd::sound::{dsp, eq, output, peq};
use crate::cmd::tag::{embed_tags, tag};

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.debug);
    conservatory_core::debug::log_memory("cli-start");
    let result = match cli.command {
        Some(Command::DebugRoundtrip { db }) => debug_roundtrip(db),
        Some(Command::DebugFixture { db, scale }) => debug_fixture(db, scale),
        Some(Command::DebugTags { file }) => debug_tags(file),
        Some(Command::DebugPaths { db }) => debug_paths(db),
        Some(Command::DebugDsp { db, track_id }) => debug_dsp(db, track_id),
        Some(Command::DebugShelfGenre { db }) => debug_shelf_genre(db),
        Some(Command::Import {
            db,
            source,
            root,
            r#move,
            format,
        }) => import(db, source, root, r#move, format),
        Some(Command::Organize {
            db,
            root,
            apply,
            copy,
            undo,
            jobs,
            cancel_job,
            format,
        }) => organize(db, root, apply, copy, undo, jobs, cancel_job, format),
        Some(Command::ShelfGenreSet {
            db,
            album_id,
            value,
        }) => shelf_genre_set(db, album_id, value),
        Some(Command::Play {
            db,
            root,
            track_id,
            sleep,
        }) => play(db, root, track_id, sleep),
        Some(Command::Queue { action }) => queue(action),
        Some(Command::Playlist { action }) => playlist(action),
        Some(Command::Config { action }) => config_cmd(action),
        Some(Command::Scrobble { action }) => block_on(run_scrobble(action)),
        Some(Command::Tag { action }) => tag(action),
        Some(Command::EmbedTags {
            db,
            query,
            root,
            apply,
        }) => embed_tags(db, query, root, apply),
        Some(Command::Replaygain {
            action:
                ReplaygainAction::Scan {
                    db,
                    query,
                    root,
                    apply,
                    target_lufs,
                },
        }) => block_on(run_replaygain_scan(db, query, root, apply, target_lufs)),
        Some(Command::Verify {
            db,
            query,
            root,
            verbose,
            force,
            strict,
            timeout,
            manifest,
        }) => block_on(run_verify(
            db,
            query,
            root,
            verbose,
            VerifyOptions {
                force,
                receipts: strict,
                timeout: timeout.map(std::time::Duration::from_secs),
            },
            manifest,
        )),
        Some(Command::Waveform {
            db,
            query,
            root,
            buckets,
            json,
        }) => block_on(run_waveform(db, query, root, buckets, json)),
        Some(Command::Duplicates { db, tier, format }) => run_duplicates(db, tier, format),
        Some(Command::Audit {
            db,
            tier,
            root,
            bitrate_floor,
            min_art_px,
            format,
        }) => run_audit_verb(db, tier, root, bitrate_floor, min_art_px, format),
        Some(Command::Stats {
            db,
            root,
            top,
            format,
        }) => run_stats_verb(db, root, top, format),
        Some(Command::Backup { db, out }) => block_on(run_backup(db, out)),
        Some(Command::Restore { db, backup, force }) => block_on(run_restore(db, backup, force)),
        Some(Command::Apestrip {
            db,
            root,
            apply,
            undo,
            format,
        }) => block_on(run_apestrip(db, root, apply, undo, format)),
        Some(Command::SetCover {
            db,
            album_id,
            image,
            root,
        }) => block_on(run_set_cover(db, album_id, image, root)),
        Some(Command::Search { db, query, format }) => search(db, query, format),
        #[cfg(feature = "podcasts")]
        Some(Command::Podcast { action }) => podcast(action),
        #[cfg(feature = "podcasts")]
        Some(Command::ImportOpml { db, file }) => block_on(run_import_opml(db, file)),
        #[cfg(feature = "podcasts")]
        Some(Command::ExportOpml { db, out }) => block_on(run_export_opml(db, out)),
        Some(Command::Eq { action }) => eq(action),
        Some(Command::Peq { action }) => peq(action),
        Some(Command::Dsp { action }) => dsp(action),
        Some(Command::Output { action }) => output(action),
        Some(Command::DebugFacets { db }) => debug_facets(db),
        Some(Command::Credits { db, query }) => credits(db, query.as_deref()),
        #[cfg(feature = "audiobooks")]
        Some(Command::Audiobook {
            action: AudiobookAction::DebugRead { path },
        }) => audiobook_debug_read(path),
        #[cfg(feature = "audiobooks")]
        Some(Command::Audiobook {
            action:
                AudiobookAction::Import {
                    db,
                    source,
                    root,
                    r#move,
                    format,
                },
        }) => block_on(run_audiobook_import(db, source, root, r#move, format)),
        #[cfg(feature = "audiobooks")]
        Some(Command::Audiobook {
            action:
                AudiobookAction::Set {
                    db,
                    book_id,
                    title,
                    year,
                    author,
                    narrator,
                    series,
                    series_index,
                    rating,
                    starred,
                    shelf_genre,
                    root,
                    apply,
                },
        }) => block_on(run_audiobook_set(AudiobookSetArgs {
            db,
            book_id,
            title,
            year,
            author,
            narrator,
            series,
            series_index,
            rating,
            starred,
            shelf_genre,
            root,
            apply,
        })),
        #[cfg(feature = "audiobooks")]
        Some(Command::Audiobook {
            action: AudiobookAction::List { db, expr, format },
        }) => run_audiobook_list(db, expr, format),
        #[cfg(feature = "audiobooks")]
        Some(Command::Audiobook {
            action:
                AudiobookAction::Play {
                    db,
                    book_id,
                    root,
                    resume,
                    sleep,
                },
        }) => run_audiobook_play(db, book_id, root, sleep, resume),
        #[cfg(feature = "audiobooks")]
        Some(Command::Audiobook {
            action:
                AudiobookAction::Settings {
                    db,
                    book_id,
                    speed,
                    smart_speed,
                    voice_boost,
                },
        }) => block_on(run_audiobook_settings(
            db,
            book_id,
            speed,
            smart_speed,
            voice_boost,
        )),
        None => {
            println!("conservatory-cli {}", conservatory_core::VERSION);
            println!("plugins: {}", plugin_list());
            println!("Try `import <db> <folder> <root>`, then `organize <db> <root> --apply`.");
            Ok(())
        }
    };
    conservatory_core::debug::log_memory("cli-end");
    result
}

fn block_on<F: std::future::Future<Output = Result<()>>>(fut: F) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building current-thread runtime")?
        .block_on(fut)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Install the tracing subscriber (v0.0.38). The worker / fetch / refresh code
/// emits tracing events; without a subscriber they are silent. Headless control
/// is `RUST_LOG` (e.g. `RUST_LOG=conservatory_podcasts=debug`); the default
/// `warn` keeps a scriptable run quiet (only warnings/errors), so routine info
/// never clutters stderr or interferes with the `--tsv` / `--json` stdout. Logs
/// go to stderr.
fn init_tracing(debug: bool) {
    use tracing_subscriber::{EnvFilter, fmt};

    if debug {
        // The one switch for the deep hooks (SQL profiler, memory); RUST_LOG
        // still narrows the output (Phase 14).
        conservatory_core::debug::set_enabled(true);
    }
    let default = if debug {
        "info,conservatory=debug,conservatory_core=debug,conservatory_podcasts=debug,conservatory_audiobooks=debug,conservatory_cli=debug"
    } else {
        "warn"
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    fmt()
        .with_env_filter(filter)
        .with_target(true)
        .with_writer(std::io::stderr)
        .compact()
        .init();
}
