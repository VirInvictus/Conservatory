//! The `podcast` and OPML verbs.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::build_af_chain;
use conservatory_core::db::{ReadPool, get_episode, get_show_settings, spawn_worker};
use serde_json::json;

use crate::args::{Format, PodcastAction};
use crate::format::{fmt_duration, print_json, tsv};
use crate::{block_on, now_secs};

/// Run a future on a fresh current-thread runtime (the CLI's worker pattern).
pub(crate) fn podcast(action: PodcastAction) -> Result<()> {
    match action {
        PodcastAction::Add { db, url, format } => block_on(run_podcast_add(db, url, format)),
        PodcastAction::Remove { db, show_id } => block_on(run_podcast_remove(db, show_id)),
        PodcastAction::Refresh {
            db,
            show_id,
            format,
        } => block_on(run_podcast_refresh(db, show_id, format)),
        PodcastAction::Download {
            db,
            episode_id,
            root,
        } => block_on(run_podcast_download(db, episode_id, root)),
        PodcastAction::Prune {
            db,
            show_id,
            root,
            apply,
        } => block_on(run_podcast_prune(db, show_id, root, apply)),
        PodcastAction::Episodes {
            db,
            show,
            bucket,
            format,
        } => run_podcast_episodes(db, show, bucket, format),
        PodcastAction::Mark {
            db,
            episode_id,
            state,
        } => block_on(run_podcast_mark(db, episode_id, state)),
        PodcastAction::Star {
            db,
            episode_id,
            off,
        } => block_on(run_podcast_star(db, episode_id, off)),
        PodcastAction::Settings { db, show_id, speed } => {
            block_on(run_podcast_settings(db, show_id, speed))
        }
        PodcastAction::DebugChain { db, episode_id } => podcast_debug_chain(db, episode_id),
        PodcastAction::Stats { db } => podcast_stats(db),
        PodcastAction::Chapters { db, episode_id } => podcast_chapters(db, episode_id),
    }
}

/// List an episode's stored chapters (Phase 6c-iii): index, start (mm:ss), and
/// title, read-only via the read pool. An episode with no chapters prints a note.
fn podcast_chapters(db: PathBuf, episode_id: i64) -> Result<()> {
    use conservatory_core::db::list_chapters;

    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let chapters = list_chapters(&conn, episode_id).context("reading chapters")?;

    if chapters.is_empty() {
        println!("episode {episode_id}: no chapters");
        return Ok(());
    }
    println!("episode {episode_id}: {} chapters", chapters.len());
    for (i, ch) in chapters.iter().enumerate() {
        let title = ch.title.as_deref().unwrap_or("(untitled)");
        // `fmt_duration` (6c-ii) is the same M:SS / H:MM:SS clock format.
        println!(
            "  {:>3}  {:>8}  {title}",
            i + 1,
            fmt_duration(ch.start_time)
        );
    }
    Ok(())
}

/// Print the listening totals (Phase 6c-ii): the append-only `listening_sessions`
/// ledger summed into session count, wall-clock listen time, audio covered, and
/// the time Smart Speed saved. Read-only.
fn podcast_stats(db: PathBuf) -> Result<()> {
    use conservatory_core::db::listening_totals;

    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let totals = listening_totals(&conn).context("reading listening totals")?;

    println!("sessions:         {}", totals.sessions);
    println!("listened:         {}", fmt_duration(totals.real_seconds));
    println!("audio covered:    {}", fmt_duration(totals.audio_seconds));
    println!(
        "smart speed saved: {}",
        fmt_duration(totals.smart_speed_saved)
    );
    Ok(())
}

/// Print an episode's resolved `af` chain (Phase 6c): the spoken-word profile
/// (Smart Speed / Voice Boost from the show settings) composed with the persisted
/// EQ + DSP, exactly as `MpvHost::load` would build it. Read-only.
fn podcast_debug_chain(db: PathBuf, episode_id: i64) -> Result<()> {
    use conservatory_core::db::{get_audio_state, get_eq_state, get_show_settings, list_peq_bands};
    use conservatory_core::resolve_episode_profile;

    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let episode = get_episode(&conn, episode_id)
        .context("looking up episode")?
        .ok_or_else(|| anyhow::anyhow!("no episode with id {episode_id}"))?;
    let settings = get_show_settings(&conn, episode.show_id).context("reading show settings")?;
    let profile = resolve_episode_profile(settings.as_ref());
    let eq = get_eq_state(&conn).context("reading EQ state")?;
    let peq = list_peq_bands(&conn).context("reading parametric bands")?;
    let audio = get_audio_state(&conn).context("reading audio state")?;
    let dsp = &audio.dsp;
    let chain = build_af_chain(
        &profile,
        &eq,
        &peq,
        dsp,
        conservatory_core::player::SmartSpeedLevel::from_db(&audio.smart_speed_level),
    );

    println!("episode:     {} {}", episode.id, episode.title);
    println!(
        "speed:       {}  pitch_correction={}",
        profile.speed, profile.pitch_correction
    );
    println!("smart_speed: {}", profile.smart_speed);
    println!("voice_boost: {}", profile.voice_boost);
    println!(
        "af chain:    {}",
        if chain.is_empty() { "(empty)" } else { &chain }
    );
    Ok(())
}

async fn run_podcast_mark(db: PathBuf, episode_id: i64, state: String) -> Result<()> {
    use conservatory_core::db::PlayedState;

    let played = match state.to_ascii_lowercase().as_str() {
        "played" => PlayedState::PlayedFully,
        "unplayed" => PlayedState::Unplayed,
        "archived" => PlayedState::ArchivedUnlistened,
        other => anyhow::bail!("unknown state '{other}' (played | unplayed | archived)"),
    };
    // Stamp last_played only when actually played.
    let when = (played == PlayedState::PlayedFully).then(now_secs);

    let worker = spawn_worker(db).context("spawning worker")?;
    worker
        .set_episode_played(episode_id, played, when)
        .await
        .context("setting played state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Episode {episode_id} marked {state}.");
    Ok(())
}

async fn run_podcast_star(db: PathBuf, episode_id: i64, off: bool) -> Result<()> {
    let worker = spawn_worker(db).context("spawning worker")?;
    worker
        .set_episode_starred(episode_id, !off)
        .await
        .context("setting starred")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!(
        "Episode {episode_id} {}.",
        if off { "unstarred" } else { "starred" }
    );
    Ok(())
}

async fn run_podcast_settings(db: PathBuf, show_id: i64, speed: Option<f64>) -> Result<()> {
    use conservatory_core::db::{InboxPolicy, ShowSettings};

    // Read current settings, or the schema defaults if the show has none, so a
    // `--speed` set preserves the other fields (the partial-edit discipline).
    let pool = ReadPool::new(db.clone(), 1).context("opening read pool")?;
    let current = {
        let conn = pool.open().context("opening pool connection")?;
        get_show_settings(&conn, show_id).context("reading show settings")?
    };
    let mut settings = current.unwrap_or(ShowSettings {
        show_id,
        playback_speed: 1.0,
        smart_speed: true,
        voice_boost: false,
        skip_intro: 0,
        skip_outro: 0,
        skip_forward: None,
        skip_back: None,
        inbox_policy: InboxPolicy::Inbox,
    });

    match speed {
        Some(s) => {
            anyhow::ensure!(s > 0.0, "speed must be positive (e.g. 1.5)");
            settings.playback_speed = s;
            let worker = spawn_worker(db).context("spawning worker")?;
            worker
                .upsert_show_settings(settings)
                .await
                .context("saving show settings")?;
            worker.shutdown_ack().await.context("shutdown ack")?;
            println!("Show {show_id} playback speed set to {s}x.");
        }
        None => {
            println!(
                "Show {show_id}: speed {}x, smart_speed {}, voice_boost {}, \
                 skip_intro {}s, skip_outro {}s, inbox_policy {}",
                settings.playback_speed,
                settings.smart_speed,
                settings.voice_boost,
                settings.skip_intro,
                settings.skip_outro,
                settings.inbox_policy.as_str(),
            );
        }
    }
    Ok(())
}

/// List episodes with triage state. Read-only: no worker, just the pool.
fn run_podcast_episodes(
    db: PathBuf,
    show: Option<i64>,
    bucket: Option<String>,
    format: Format,
) -> Result<()> {
    use conservatory_core::db::{TriageBucket, episodes_for_show, episodes_in_bucket};

    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let rows = if let Some(show_id) = show {
        episodes_for_show(&conn, show_id).context("reading show episodes")?
    } else {
        let bucket = match bucket.as_deref() {
            Some(s) => TriageBucket::parse(s)
                .ok_or_else(|| anyhow::anyhow!("unknown bucket '{s}' (inbox | queue | played)"))?,
            None => TriageBucket::Inbox,
        };
        episodes_in_bucket(&conn, bucket).context("reading triage bucket")?
    };
    print_episode_rows(&rows, format);
    Ok(())
}

fn print_episode_rows(rows: &[conservatory_core::db::EpisodeListRow], format: Format) {
    use conservatory_core::db::PlayedState;

    let state = |p: PlayedState| match p {
        PlayedState::Unplayed => "unplayed",
        PlayedState::InProgress => "in-progress",
        PlayedState::PlayedFully => "played",
        PlayedState::ArchivedUnlistened => "archived",
    };
    let date = |r: &conservatory_core::db::EpisodeListRow| {
        r.pub_date
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "-".to_string())
    };
    let dur = |r: &conservatory_core::db::EpisodeListRow| {
        r.duration
            .map(|s| format!("{}:{:02}", s / 60, s % 60))
            .unwrap_or_else(|| "-".to_string())
    };

    match format {
        Format::Tsv => {
            println!("id\tshow\ttitle\tdate\tduration\tstate\tstarred\tqueued");
            for r in rows {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    r.id,
                    tsv(&r.show_title),
                    tsv(&r.title),
                    date(r),
                    dur(r),
                    state(r.played),
                    r.starred,
                    r.in_queue,
                );
            }
        }
        Format::Json => {
            let rows = rows.iter().map(|r| {
                json!({
                    "id": r.id,
                    "show": r.show_title,
                    "title": r.title,
                    "date": date(r),
                    "state": state(r.played),
                    "starred": r.starred,
                    "queued": r.in_queue,
                })
            });
            print_json(&rows.collect());
        }
        Format::Human => {
            if rows.is_empty() {
                println!("(no episodes)");
            }
            for r in rows {
                let flags = match (r.starred, r.in_queue) {
                    (true, true) => " ★ queued",
                    (true, false) => " ★",
                    (false, true) => " queued",
                    (false, false) => "",
                };
                println!(
                    "[{}] {} — {} ({}, {}){}",
                    state(r.played),
                    r.show_title,
                    r.title,
                    date(r),
                    dur(r),
                    flags,
                );
            }
        }
    }
}

async fn run_podcast_add(db: PathBuf, url: String, format: Format) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let fetcher = conservatory_podcasts::Fetcher::new().context("building feed fetcher")?;
    let (show_id, new, total) = conservatory_podcasts::add_show(&worker, &pool, &fetcher, &url)
        .await
        .context("subscribing to feed")?;
    worker.shutdown_ack().await.context("shutdown ack")?;

    match format {
        Format::Json => {
            print_json(&json!({ "show_id": show_id, "new": new, "total": total }));
        }
        Format::Tsv => {
            println!("show_id\tnew\ttotal");
            println!("{show_id}\t{new}\t{total}");
        }
        Format::Human => {
            println!("Subscribed (show {show_id}): {new} new of {total} episode(s).")
        }
    }
    Ok(())
}

async fn run_podcast_remove(db: PathBuf, show_id: i64) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    {
        let pool = ReadPool::new(db, 3).context("opening read pool")?;
        let conn = pool.open().context("opening pool connection")?;
        if conservatory_core::db::get_show(&conn, show_id)
            .context("looking up show")?
            .is_none()
        {
            worker.shutdown_ack().await.ok();
            anyhow::bail!("no show with id {show_id}");
        }
    }
    worker.delete_show(show_id).await.context("deleting show")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Removed show {show_id} (its episodes and state cascade).");
    Ok(())
}

async fn run_podcast_refresh(db: PathBuf, show_id: Option<i64>, format: Format) -> Result<()> {
    use conservatory_podcasts::RefreshStatus;

    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let fetcher = conservatory_podcasts::Fetcher::new().context("building feed fetcher")?;
    // Best-effort: a missing secret service just means private feeds stay
    // anonymous (and a 401 surfaces as a per-show Failed outcome).
    let creds = conservatory_podcasts::CredentialStore::secret_service()
        .await
        .ok();

    let outcomes = if let Some(id) = show_id {
        let show = {
            let conn = pool.open().context("opening pool connection")?;
            conservatory_core::db::get_show(&conn, id)
                .context("looking up show")?
                .ok_or_else(|| anyhow::anyhow!("no show with id {id}"))?
        };
        vec![
            conservatory_podcasts::refresh_show(&worker, &pool, &fetcher, show, creds.as_ref())
                .await
                .context("refreshing show")?,
        ]
    } else {
        conservatory_podcasts::refresh_all(&worker, &pool, &fetcher, creds)
            .await
            .context("refreshing subscriptions")?
    };
    worker.shutdown_ack().await.context("shutdown ack")?;

    let status_str = |s: &RefreshStatus| match s {
        RefreshStatus::Updated { new, total } => format!("updated\t{new}\t{total}"),
        RefreshStatus::NotModified => "not-modified\t0\t0".to_string(),
        RefreshStatus::Failed(_) => "failed\t0\t0".to_string(),
    };

    match format {
        Format::Tsv => {
            println!("show_id\ttitle\tstatus\tnew\ttotal");
            for o in &outcomes {
                println!(
                    "{}\t{}\t{}",
                    o.show_id,
                    tsv(&o.show_title),
                    status_str(&o.status)
                );
                if let RefreshStatus::Failed(e) = &o.status {
                    eprintln!("FAILED {}: {e}", o.show_title);
                }
            }
        }
        Format::Json => {
            let rows = outcomes.iter().map(|o| {
                let (status, new, total, error) = match &o.status {
                    RefreshStatus::Updated { new, total } => ("updated", *new, *total, None),
                    RefreshStatus::NotModified => ("not_modified", 0, 0, None),
                    RefreshStatus::Failed(e) => ("failed", 0, 0, Some(e)),
                };
                json!({
                    "show_id": o.show_id,
                    "title": o.show_title,
                    "status": status,
                    "new": new,
                    "total": total,
                    "error": error,
                })
            });
            print_json(&rows.collect());
        }
        Format::Human => {
            for o in &outcomes {
                let line = match &o.status {
                    RefreshStatus::Updated { new, total } => {
                        format!("{new} new of {total} episode(s)")
                    }
                    RefreshStatus::NotModified => "not modified".to_string(),
                    RefreshStatus::Failed(e) => format!("FAILED: {e}"),
                };
                println!("{} — {}", o.show_title, line);
            }
            if outcomes.is_empty() {
                println!("No subscriptions.");
            }
        }
    }
    let failed = outcomes
        .iter()
        .filter(|o| matches!(o.status, RefreshStatus::Failed(_)))
        .count();
    anyhow::ensure!(
        failed == 0,
        "{failed} of {} feed(s) failed to refresh",
        outcomes.len()
    );
    Ok(())
}

async fn run_podcast_download(db: PathBuf, episode_id: i64, root: PathBuf) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let fetcher = conservatory_podcasts::Fetcher::new().context("building fetcher")?;

    let (episode, show) = {
        let conn = pool.open().context("opening pool connection")?;
        let episode = conservatory_core::db::get_episode(&conn, episode_id)
            .context("looking up episode")?
            .ok_or_else(|| anyhow::anyhow!("no episode with id {episode_id}"))?;
        let show =
            conservatory_core::db::get_show(&conn, episode.show_id).context("looking up show")?;
        (episode, show)
    };

    let creds = if show
        .as_ref()
        .is_some_and(|s| s.auth_user.is_some() && s.auth_pass_ref.is_some())
    {
        conservatory_podcasts::CredentialStore::secret_service()
            .await
            .ok()
    } else {
        None
    };
    let dst = conservatory_podcasts::download_subscribed_episode(
        &fetcher.client(),
        &worker,
        &root,
        &episode,
        show.as_ref(),
        creds.as_ref(),
        None,
    )
    .await
    .context("downloading episode")?;
    worker.shutdown_ack().await.context("shutdown ack")?;

    println!("Downloaded episode {episode_id} to {}.", dst.display());
    Ok(())
}

async fn run_podcast_prune(
    db: PathBuf,
    show_id: Option<i64>,
    root: PathBuf,
    apply: bool,
) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;

    let plan = conservatory_podcasts::retention::plan(&pool, show_id).context("planning prune")?;
    if plan.is_empty() {
        println!("Nothing to prune (no downloads beyond keep_count).");
        worker.shutdown_ack().await.context("shutdown ack")?;
        return Ok(());
    }

    if apply {
        let pruned = conservatory_podcasts::retention::apply(&worker, &root, &plan)
            .await
            .context("applying prune")?;
        println!("Pruned {pruned} of {} downloaded episode(s):", plan.len());
    } else {
        println!(
            "Would prune {} downloaded episode(s) (dry-run; pass --apply to delete):",
            plan.len()
        );
    }
    for p in &plan {
        println!("  {}\t{}\t{}", p.show_title, p.episode_title, p.audio_path);
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    Ok(())
}

pub(crate) async fn run_import_opml(db: PathBuf, file: PathBuf) -> Result<()> {
    let body = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let summary = conservatory_podcasts::import_opml(&worker, &pool, &body)
        .await
        .context("importing OPML")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!(
        "Imported {} subscription(s) ({} new). Run `podcast refresh` to pull episodes.",
        summary.total, summary.created
    );
    Ok(())
}

pub(crate) async fn run_export_opml(db: PathBuf, out: Option<PathBuf>) -> Result<()> {
    // Export is read-only: no worker, just the pool.
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let xml = conservatory_podcasts::export_opml(&pool)
        .await
        .context("exporting OPML")?;
    match out {
        Some(path) => {
            std::fs::write(&path, &xml).with_context(|| format!("writing {}", path.display()))?;
            tracing::debug!(target: "conservatory::io", path = %path.display(), bytes = xml.len(), "opml: export");
            eprintln!("Wrote OPML to {}.", path.display());
        }
        None => print!("{xml}"),
    }
    Ok(())
}
