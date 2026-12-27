//! `play`: the engine without a window.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use conservatory_core::db::{
    MediaKind, ReadPool, get_episode, get_show_settings, get_track, load_queue,
    read_playback_state, spawn_worker,
};
use conservatory_core::{
    PlayableItem, PlaybackConfig, SleepMode, resolve_episode_profile, resolve_music_profile,
};

/// Resolve the queue rows into `PlayableItem`s the engine can play. Tracks and
/// episodes interleave in the one unified queue (spec §4.3); each kind resolves
/// its own source. `tracks.file_path` / a downloaded `episodes.audio_path` are
/// stored relative to the library root, so they are joined with `root`; an
/// undownloaded episode streams its `audio_url` (libmpv loads a URL as-is).
/// Rows whose source cannot be resolved are skipped.
fn resolve_queue_items(
    pool: &ReadPool,
    root: &Path,
    cfg: &PlaybackConfig,
) -> Result<Vec<PlayableItem>> {
    let conn = pool.open().context("opening pool connection")?;
    let mut items = Vec::new();
    for row in load_queue(&conn).context("loading queue")? {
        match row.kind {
            MediaKind::Track => {
                let Some(track_id) = row.track_id else {
                    continue;
                };
                if let Some(track) = get_track(&conn, track_id).context("looking up track")? {
                    items.push(PlayableItem {
                        track_id,
                        source: root.join(&track.file_path),
                        profile: resolve_music_profile(&track, cfg),
                        album_id: track.album_id,
                        kind: MediaKind::Track,
                        streaming: false,
                        chapters: [].into(),
                        segments: [].into(),
                    });
                }
            }
            MediaKind::Episode => {
                let Some(episode_id) = row.episode_id else {
                    continue;
                };
                let Some(ep) = get_episode(&conn, episode_id).context("looking up episode")? else {
                    continue;
                };
                let (source, streaming) = match (ep.audio_path.as_deref(), ep.audio_url.as_deref())
                {
                    (Some(p), _) => (root.join(p), false),
                    (None, Some(url)) => (PathBuf::from(url), true),
                    (None, None) => continue,
                };
                // Resolve the show's per-show overrides (speed) for the profile.
                let settings = get_show_settings(&conn, ep.show_id).context("show settings")?;
                // Attach the episode's chapters so chapter-skip works headless too.
                let chapters: Vec<conservatory_core::ChapterMark> =
                    conservatory_core::db::list_chapters(&conn, episode_id)
                        .context("looking up chapters")?
                        .into_iter()
                        .map(|c| conservatory_core::ChapterMark {
                            start_time: c.start_time,
                            title: c.title,
                        })
                        .collect();
                items.push(PlayableItem {
                    track_id: episode_id, // the queue item's id field carries the episode id
                    source,
                    profile: resolve_episode_profile(settings.as_ref()),
                    album_id: None,
                    kind: MediaKind::Episode,
                    streaming,
                    chapters: chapters.into(),
                    segments: [].into(),
                });
            }
            MediaKind::Audiobook =>
            {
                #[cfg(feature = "audiobooks")]
                if let Some(id) = row.book_id {
                    let chapters = conservatory_core::db::book_chapters(&conn, id)
                        .context("looking up book chapters")?;
                    let saved = conservatory_core::db::get_book_playback(&conn, id)
                        .context("looking up book playback")?;
                    let profile = conservatory_core::resolve_book_profile(saved.as_ref());
                    if let Some(item) =
                        conservatory_core::player::build_book_item(id, &chapters, root, profile)
                    {
                        items.push(item);
                    }
                }
            }
        }
    }
    Ok(items)
}

/// Parse a `--sleep` spec into a [`SleepMode`]: a positive number of minutes, or
/// `episode`/`item`/`track` (end of the current item), or `queue` (end of queue).
pub(crate) fn parse_sleep_spec(spec: &str) -> Result<SleepMode> {
    let s = spec.trim().to_ascii_lowercase();
    match s.as_str() {
        "episode" | "item" | "track" | "book" => Ok(SleepMode::EndOfItem),
        "queue" => Ok(SleepMode::EndOfQueue),
        _ => {
            let mins: f64 = s.parse().with_context(|| {
                format!("invalid --sleep value {spec:?} (minutes, episode, or queue)")
            })?;
            if mins > 0.0 {
                Ok(SleepMode::After(mins * 60.0))
            } else {
                anyhow::bail!("--sleep minutes must be positive")
            }
        }
    }
}

/// Watch for Ctrl-C on `runtime`, flipping the returned flag so a polling playback
/// loop can stop cleanly (the normal `player.shutdown()` then persists position).
/// Spawned after the player is up so tokio's SIGINT handler is installed *after*
/// libmpv's init; without this the CLI's playback loops ignore Ctrl-C and have to
/// be killed.
pub(crate) fn watch_interrupt(
    runtime: &tokio::runtime::Runtime,
) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    use std::sync::atomic::Ordering;
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = flag.clone();
    runtime.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            f.store(true, Ordering::SeqCst);
        }
    });
    flag
}

pub(crate) fn play(
    db: PathBuf,
    root: PathBuf,
    track_id: Option<i64>,
    sleep: Option<String>,
) -> Result<()> {
    let sleep_mode = sleep.as_deref().map(parse_sleep_spec).transpose()?;
    // Multi-thread runtime: the worker runs on a blocking thread and the player
    // engine thread `block_on`s worker writes through this handle, so it must
    // outlive the engine. Tear down in order: player -> worker -> runtime.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .context("building runtime")?;

    let worker = {
        let _guard = runtime.enter();
        spawn_worker(db.clone()).context("spawning worker")?
    };
    let pool = ReadPool::new(db, 3).context("opening read pool")?;

    // An explicit track id replaces the queue ("play this now").
    if let Some(id) = track_id {
        runtime
            .block_on(worker.replace_queue_with_tracks(vec![id]))
            .context("setting the queue")?;
    }

    // Resolve the queue and decide where to start (resume the saved cursor only
    // when no explicit track was given).
    let (audio, saved) = {
        let conn = pool.open().context("opening pool connection")?;
        (
            conservatory_core::db::get_audio_state(&conn).context("reading audio settings")?,
            read_playback_state(&conn).context("reading playback state")?,
        )
    };
    let items = resolve_queue_items(&pool, &root, &PlaybackConfig::from_audio_state(&audio))?;

    if items.is_empty() {
        println!("Queue is empty. Add tracks with `queue add <db> <id>...` or `play <db> <id>`.");
        let _ = runtime.block_on(worker.shutdown_ack());
        return Ok(());
    }

    let (start, start_pos) = match track_id {
        Some(_) => (0, 0.0),
        // Resume at the saved cursor, matched by kind + id: the cursor's id is
        // its track_id (track) or episode_id (episode), and a queue item's
        // `track_id` field carries whichever id its kind implies (6b-ii-c-2).
        None => saved
            .and_then(|s| {
                let id = match s.kind {
                    MediaKind::Track => s.track_id,
                    MediaKind::Episode => s.episode_id,
                    MediaKind::Audiobook => s.book_id,
                };
                id.map(|id| (s.kind, id, s.position))
            })
            .and_then(|(kind, id, pos)| {
                items
                    .iter()
                    .position(|i| i.kind == kind && i.track_id == id)
                    .map(|i| (i, pos))
            })
            .unwrap_or((0, 0.0)),
    };

    let player = conservatory_core::player::spawn(worker.clone(), runtime.handle().clone())
        .context("starting the player engine")?;
    // Apply the persisted equalizer (Phase 5.5b) and DSP modules (Phase 5.5c)
    // before playing, so headless playback honours the user's audio settings.
    if let Ok(conn) = pool.open() {
        if let Ok(eq) = conservatory_core::db::get_eq_state(&conn) {
            player.set_eq(eq);
        }
        if let Ok(peq) = conservatory_core::db::list_peq_bands(&conn) {
            player.set_peq_bands(peq);
        }
    }
    player.set_dsp(audio.dsp);
    player.set_smart_speed_level(conservatory_core::player::SmartSpeedLevel::from_db(
        &audio.smart_speed_level,
    ));
    player.set_output_backend(audio.output_backend);
    player.set_resampler_quality(audio.resampler);
    println!("Playing {} item(s), starting at #{start}.", items.len());
    player.play_queue(items, start);
    if start_pos > 0.0 {
        player.seek(start_pos);
        println!("Resuming at {start_pos:.1}s.");
    }
    if let Some(mode) = sleep_mode {
        player.set_sleep_timer(Some(mode));
        println!("Sleep timer armed ({mode:?}).");
    }

    let interrupted = watch_interrupt(&runtime);

    // Drive the engine by polling its snapshot; print each advance until the
    // queue ends. The engine itself persists position + play counts.
    let mut last: Option<usize> = None;
    loop {
        if interrupted.load(std::sync::atomic::Ordering::SeqCst) {
            println!("\nInterrupted; stopping.");
            break;
        }
        let snap = player.snapshot();
        if snap.current_index != last {
            if let Some(idx) = snap.current_index {
                println!(
                    "  > #{idx}  track {}  ({:.0}s)",
                    snap.track_id.unwrap_or(0),
                    snap.duration.unwrap_or(0.0),
                );
            }
            last = snap.current_index;
        }
        if snap.ended {
            break;
        }
        // A fired duration sleep timer paused playback: end the headless run (the
        // GUI would keep the tap-to-extend window open, Phase 6c-iii-d).
        if snap.sleep.is_some_and(|s| s.fired) {
            println!("Sleep timer elapsed; playback paused.");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }

    player.shutdown();
    let _ = runtime.block_on(worker.shutdown_ack());
    drop(worker);
    drop(runtime);
    println!("Done.");
    // State is persisted (player shutdown + worker ack); exit now rather than fall
    // through to the process's normal teardown, which hangs in libmpv / libpipewire
    // C-library atexit cleanup. Safe because nothing of ours remains to flush.
    std::io::Write::flush(&mut std::io::stdout()).ok();
    std::process::exit(0);
}
