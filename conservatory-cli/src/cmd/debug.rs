//! Developer verbs that inspect one engine layer at a time.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::fixtures::FixtureScale;
use conservatory_core::db::{
    ReadPool, fixtures, library_counts, probe_read, spawn_worker, track_render_rows,
};
use conservatory_core::{
    GenreVocab, PathTemplate, PlaybackConfig, TrackFields, build_af_chain, compute_accent,
    find_collisions, find_cover_bytes, read_track, resolve_album, resolve_music_profile,
};

use crate::format::{join, num_of, num_of_f, on_off, opt};

pub(crate) fn debug_roundtrip(db: PathBuf) -> Result<()> {
    // Write commands spin up the worker on a current-thread runtime and shut
    // down cleanly (the Atrium/Belfry pattern, spec §9).
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building current-thread runtime")?;
    runtime.block_on(run_roundtrip(db))
}

async fn run_roundtrip(db: PathBuf) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    worker
        .probe_write("hello", "world")
        .await
        .context("probe write")?;

    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let value = probe_read(&pool, "hello")
        .context("probe read")?
        .context("round-trip failed: value missing after write")?;

    worker.shutdown_ack().await.context("shutdown ack")?;

    println!("OK: hello={value}");
    Ok(())
}

pub(crate) fn debug_fixture(db: PathBuf, scale: String) -> Result<()> {
    let scale: FixtureScale = scale
        .parse()
        .with_context(|| format!("invalid scale {scale:?} (expected small|medium|large|gate)"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building current-thread runtime")?;
    runtime.block_on(run_fixture(db, scale))
}

pub(crate) fn debug_tags(file: PathBuf) -> Result<()> {
    let draft = read_track(&file).with_context(|| format!("reading tags from {file:?}"))?;

    println!("source:       {}", draft.source_path.display());
    println!("format:       {}", opt(&draft.format));
    println!("title:        {}", opt(&draft.title));
    println!("artist:       {}", opt(&draft.artist));
    println!("album artist: {}", opt(&draft.album_artist));
    println!("album:        {}", opt(&draft.album));
    println!(
        "track:        {}",
        num_of(draft.track_no, draft.track_total)
    );
    println!("disc:         {}", num_of(draft.disc_no, draft.disc_total));
    println!("year:         {}", opt(&draft.year));
    println!("genres:       {}", join(&draft.genres));
    println!(
        "replaygain:   {}",
        num_of_f(draft.replaygain_track, draft.replaygain_album)
    );
    println!("bitrate:      {}", opt(&draft.bitrate));
    println!("sample rate:  {}", opt(&draft.sample_rate));
    println!("duration:     {}", opt(&draft.duration));

    match find_cover_bytes(&file, &draft) {
        Some(bytes) => {
            let accent = compute_accent(&bytes).context("computing accent")?;
            println!("cover:        {} bytes", bytes.len());
            println!("accent:       #{accent:06X}");
        }
        None => println!("cover:        (none)"),
    }
    Ok(())
}

pub(crate) fn debug_dsp(db: PathBuf, track_id: Option<i64>) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;

    // The given track, or the first in the library.
    let id = match track_id {
        Some(id) => id,
        None => track_render_rows(&conn)
            .context("reading tracks")?
            .first()
            .map(|r| r.track_id)
            .ok_or_else(|| anyhow::anyhow!("the library has no tracks"))?,
    };
    let track = conservatory_core::db::get_track(&conn, id)
        .context("looking up track")?
        .ok_or_else(|| anyhow::anyhow!("no track with id {id}"))?;

    let cfg = PlaybackConfig::default();
    let profile = resolve_music_profile(&track, &cfg);
    let eq = conservatory_core::db::get_eq_state(&conn).context("reading EQ state")?;
    let peq = conservatory_core::db::list_peq_bands(&conn).context("reading parametric bands")?;
    let audio = conservatory_core::db::get_audio_state(&conn).context("reading audio state")?;
    let dsp = &audio.dsp;
    let chain = build_af_chain(
        &profile,
        &eq,
        &peq,
        dsp,
        conservatory_core::player::SmartSpeedLevel::from_db(&audio.smart_speed_level),
    );

    println!("track:        {} {}", track.id, track.title);
    println!(
        "replaygain:   mode={} (track={} album={})",
        cfg.replaygain.as_str(),
        track
            .replaygain_track
            .map_or("none".to_string(), |g| format!("{g} dB")),
        track
            .replaygain_album
            .map_or("none".to_string(), |g| format!("{g} dB")),
    );
    println!(
        "  preamp={:+} dB  clip={}  -> net={}",
        cfg.replaygain_preamp,
        cfg.replaygain_clip,
        profile
            .replaygain_db
            .map_or("off".to_string(), |g| format!("{g} dB")),
    );
    println!(
        "gapless:      {}",
        if profile.gapless { "weak" } else { "no" }
    );
    println!(
        "speed:        {}  pitch_correction={}",
        profile.speed, profile.pitch_correction
    );
    println!("dsp:");
    println!(
        "  compressor: {}  (threshold={:+} dB ratio={}:1 attack={} ms release={} ms)",
        on_off(dsp.comp.enabled),
        dsp.comp.settings.threshold_db,
        dsp.comp.settings.ratio,
        dsp.comp.settings.attack_ms,
        dsp.comp.settings.release_ms,
    );
    println!(
        "  limiter:    {}  (ceiling={:+} dB)",
        on_off(dsp.limiter.enabled),
        dsp.limiter.settings.ceiling_db,
    );
    println!(
        "  leveler:    {}  (target_peak={} gausssize={})",
        on_off(dsp.leveler.enabled),
        dsp.leveler.settings.target_peak,
        dsp.leveler.settings.gausssize,
    );
    println!(
        "output:       backend={}  resampler={}",
        audio.output_backend,
        audio.resampler.as_str(),
    );
    println!(
        "af chain:     {}",
        if chain.is_empty() { "(empty)" } else { &chain }
    );
    Ok(())
}

pub(crate) fn debug_paths(db: PathBuf) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let rows = track_render_rows(&conn).context("reading track render rows")?;

    let template = PathTemplate::default_music();
    let mut paths = Vec::with_capacity(rows.len());
    for row in &rows {
        let fields = TrackFields {
            shelf_genre: row.shelf_genre.as_deref(),
            albumartist: row.album_artist_sort.as_deref(),
            album: row.album.as_deref(),
            year: row.year,
            track_no: row.track_no,
            disc_no: row.disc_no,
            title: Some(row.title.as_str()),
            artist: row.track_artist.as_deref(),
            ext: row.format.as_deref(),
        };
        let path = template.render(&fields);
        println!("{:>6}  {}", row.track_id, path.display());
        paths.push(path);
    }

    let collisions = find_collisions(&paths);
    println!(
        "\n{} tracks, {} colliding path(s)",
        rows.len(),
        collisions.len()
    );
    for (path, idx) in &collisions {
        println!("  collision: {} ({} tracks)", path.display(), idx.len());
    }
    Ok(())
}

pub(crate) fn debug_shelf_genre(db: PathBuf) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let vocab = GenreVocab::load(&conn).context("loading genre vocabulary")?;

    let albums = conservatory_core::db::list_albums(&conn).context("listing albums")?;
    let mut mismatches = 0;
    for album in &albums {
        let derived = resolve_album(&conn, album.id, &vocab).context("resolving shelf genre")?;
        let stored = album.shelf_genre.as_deref().unwrap_or("-");
        let flag = if stored == derived { " " } else { "*" };
        if stored != derived {
            mismatches += 1;
        }
        println!(
            "{flag} {:>4}  stored={stored:<16} derived={derived}",
            album.id
        );
    }
    println!(
        "\n{} albums, {} differ from stored (*)",
        albums.len(),
        mismatches
    );
    Ok(())
}

pub(crate) fn debug_facets(db: PathBuf) -> Result<()> {
    use conservatory_core::db::{FacetField, facet_rows, facet_tracks};
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;

    for (label, field) in [
        ("Genre", FacetField::Genre),
        ("Album Artist", FacetField::AlbumArtist),
        ("Album", FacetField::Album),
    ] {
        let rows = facet_rows(&conn, field, &[]).context("facet rows")?;
        let total: i64 = rows.iter().map(|r| r.count).sum();
        println!(
            "=== {label} [All ({} {})] ===",
            rows.len(),
            label.to_lowercase()
        );
        for row in &rows {
            println!("  {:>5}  {}", row.count, row.value);
        }
        let _ = total;
    }

    let leaf = facet_tracks(&conn, &[]).context("facet tracks")?;
    println!("\nleaf: {} track(s)", leaf.len());
    Ok(())
}

async fn run_fixture(db: PathBuf, scale: FixtureScale) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    fixtures::generate(&worker, scale)
        .await
        .context("generating fixture")?;

    // Counts come back through the read pool, proving the write -> read split.
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let counts = library_counts(&pool.open().context("opening pool connection")?)
        .context("counting library")?;

    worker.shutdown_ack().await.context("shutdown ack")?;

    println!(
        "OK: artists={} albums={} tracks={}",
        counts.artists, counts.albums, counts.tracks
    );
    Ok(())
}
