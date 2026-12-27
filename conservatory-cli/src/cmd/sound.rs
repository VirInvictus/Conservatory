//! The `eq`, `peq`, `dsp`, and `output` verbs.

use std::path::PathBuf;

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, spawn_worker};

use crate::args::{
    BackendArg, DspAction, EqAction, EqPresetAction, OnOff, OutputAction, PeqAction, ResamplerArg,
    SmartSpeedArg,
};
use crate::block_on;
use crate::format::on_off;

pub(crate) fn eq(action: EqAction) -> Result<()> {
    match action {
        EqAction::Show { db } => eq_show(db),
        EqAction::Set { db, band, gain } => block_on(run_eq_set(db, band, gain)),
        EqAction::Preset { action } => match action {
            EqPresetAction::List { db } => eq_preset_list(db),
            EqPresetAction::Save { db, name } => block_on(run_eq_preset_save(db, name)),
            EqPresetAction::Load { db, name } => block_on(run_eq_preset_load(db, name)),
            EqPresetAction::Delete { db, name } => block_on(run_eq_preset_delete(db, name)),
        },
    }
}

fn eq_show(db: PathBuf) -> Result<()> {
    use conservatory_core::db::{EQ_CENTRES, get_eq_state, list_peq_bands};
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let state = get_eq_state(&conn).context("reading EQ state")?;
    println!("preset:  {}", state.preset.as_deref().unwrap_or("(custom)"));
    for (i, (centre, gain)) in EQ_CENTRES.iter().zip(state.bands.iter()).enumerate() {
        println!("  [{i}] {centre:>6} Hz  {gain:+.1} dB");
    }
    let peq = list_peq_bands(&conn).context("reading parametric bands")?;
    for b in &peq {
        println!(
            "  p{} {:+>8.1} Hz  Q {}  {:+.1} dB",
            b.idx, b.frequency, b.q, b.gain_db
        );
    }
    let chain = conservatory_core::eq_stage(&state, &peq);
    println!(
        "af @eq:  {}",
        chain.as_deref().unwrap_or("(flat — no stage)")
    );
    Ok(())
}

async fn run_eq_set(db: PathBuf, band: usize, gain: f64) -> Result<()> {
    use conservatory_core::db::{EQ_BAND_COUNT, get_eq_state};
    anyhow::ensure!(gain.is_finite(), "EQ gain must be finite");
    anyhow::ensure!(
        band < EQ_BAND_COUNT,
        "band must be 0..={}",
        EQ_BAND_COUNT - 1
    );
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut state = {
        let conn = pool.open().context("opening pool connection")?;
        get_eq_state(&conn).context("reading EQ state")?
    };
    let clamped = gain.clamp(-24.0, 24.0);
    state.bands[band] = clamped;
    state.preset = None; // a manual edit detaches from any preset
    worker
        .set_eq_state(state)
        .await
        .context("saving EQ state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Set band {band} to {clamped:+.1} dB.");
    Ok(())
}

/// Parametric-EQ verb dispatcher (the 5.5b follow-on).
pub(crate) fn peq(action: PeqAction) -> Result<()> {
    match action {
        PeqAction::Show { db } => peq_show(db),
        PeqAction::Set {
            db,
            idx,
            frequency,
            q,
            gain,
        } => block_on(run_peq_set(db, idx, frequency, q, gain)),
        PeqAction::Remove { db, idx } => block_on(run_peq_remove(db, idx)),
        PeqAction::Clear { db } => block_on(run_peq_clear(db)),
    }
}

fn peq_show(db: PathBuf) -> Result<()> {
    use conservatory_core::db::{get_eq_state, list_peq_bands};
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let bands = list_peq_bands(&conn).context("reading parametric bands")?;
    if bands.is_empty() {
        println!("(no parametric bands)");
    }
    for b in &bands {
        println!(
            "  p{}  {:>8.1} Hz  Q {:<5} {:+.1} dB",
            b.idx, b.frequency, b.q, b.gain_db
        );
    }
    let eq = get_eq_state(&conn).context("reading EQ state")?;
    let chain = conservatory_core::eq_stage(&eq, &bands);
    println!(
        "af @eq:  {}",
        chain.as_deref().unwrap_or("(flat - no stage)")
    );
    Ok(())
}

async fn run_peq_set(db: PathBuf, idx: i64, frequency: f64, q: f64, gain: f64) -> Result<()> {
    use conservatory_core::db::{PEQ_MAX_BANDS, list_peq_bands};
    anyhow::ensure!(gain.is_finite(), "parametric EQ gain must be finite");
    anyhow::ensure!(
        (0..PEQ_MAX_BANDS as i64).contains(&idx),
        "band index must be 0..={}",
        PEQ_MAX_BANDS - 1
    );
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut bands = {
        let conn = pool.open().context("opening pool connection")?;
        list_peq_bands(&conn).context("reading parametric bands")?
    };
    if let Some(existing) = bands.iter_mut().find(|b| b.idx == idx) {
        existing.frequency = frequency;
        existing.q = q;
        existing.gain_db = gain.clamp(-24.0, 24.0);
    } else {
        bands.push(conservatory_core::db::PeqBand {
            idx,
            frequency,
            q,
            gain_db: gain.clamp(-24.0, 24.0),
        });
        bands.sort_by_key(|b| b.idx);
    }
    worker
        .set_peq_bands(bands)
        .await
        .context("saving parametric bands")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!(
        "Set band p{idx} to {frequency} Hz, Q {q}, {:+.1} dB.",
        gain.clamp(-24.0, 24.0)
    );
    Ok(())
}

async fn run_peq_remove(db: PathBuf, idx: i64) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut bands = {
        let conn = pool.open().context("opening pool connection")?;
        conservatory_core::db::list_peq_bands(&conn).context("reading parametric bands")?
    };
    let before = bands.len();
    bands.retain(|b| b.idx != idx);
    anyhow::ensure!(bands.len() < before, "no band p{idx}");
    worker
        .set_peq_bands(bands)
        .await
        .context("saving parametric bands")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Removed band p{idx}.");
    Ok(())
}

async fn run_peq_clear(db: PathBuf) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    worker
        .set_peq_bands(Vec::new())
        .await
        .context("clearing parametric bands")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Cleared every parametric band.");
    Ok(())
}

fn eq_preset_list(db: PathBuf) -> Result<()> {
    use conservatory_core::db::list_eq_presets;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    for p in list_eq_presets(&conn).context("listing presets")? {
        let bands = p
            .bands
            .iter()
            .map(|g| format!("{g:+}"))
            .collect::<Vec<_>>()
            .join(" ");
        println!("{:<16} {bands}", p.name);
    }
    Ok(())
}

async fn run_eq_preset_save(db: PathBuf, name: String) -> Result<()> {
    use conservatory_core::db::get_eq_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut state = {
        let conn = pool.open().context("opening pool connection")?;
        get_eq_state(&conn).context("reading EQ state")?
    };
    worker
        .save_eq_preset(name.clone(), state.bands)
        .await
        .context("saving preset")?;
    // The active EQ is now exactly this preset.
    state.preset = Some(name.clone());
    worker
        .set_eq_state(state)
        .await
        .context("updating EQ state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Saved preset {name:?}.");
    Ok(())
}

async fn run_eq_preset_load(db: PathBuf, name: String) -> Result<()> {
    use conservatory_core::db::{EqState, get_eq_preset};
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let bands = {
        let conn = pool.open().context("opening pool connection")?;
        get_eq_preset(&conn, &name)
            .context("reading preset")?
            .ok_or_else(|| anyhow::anyhow!("no preset named {name:?}"))?
    };
    worker
        .set_eq_state(EqState {
            bands,
            preset: Some(name.clone()),
        })
        .await
        .context("applying preset")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Loaded preset {name:?}.");
    Ok(())
}

async fn run_eq_preset_delete(db: PathBuf, name: String) -> Result<()> {
    anyhow::ensure!(name != "Flat", "the Flat preset cannot be deleted");
    let worker = spawn_worker(db).context("spawning worker")?;
    worker
        .delete_eq_preset(name.clone())
        .await
        .context("deleting preset")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Deleted preset {name:?}.");
    Ok(())
}

pub(crate) fn dsp(action: DspAction) -> Result<()> {
    match action {
        DspAction::Show { db } => dsp_show(db),
        DspAction::Comp {
            db,
            state,
            threshold,
            ratio,
            attack,
            release,
        } => block_on(run_dsp_comp(db, state, threshold, ratio, attack, release)),
        DspAction::Limiter { db, state, ceiling } => block_on(run_dsp_limiter(db, state, ceiling)),
        DspAction::Leveler {
            db,
            state,
            target,
            gausssize,
        } => block_on(run_dsp_leveler(db, state, target, gausssize)),
        DspAction::SmartSpeed { db, level } => block_on(run_dsp_smart_speed(db, level)),
    }
}

/// Set the global Smart Speed level on the audio_state singleton (Phase 6c
/// follow-on). Read-modify-write through the worker so the GUI / next episode
/// pick it up; the level is the `@ss` gate aggressiveness.
async fn run_dsp_smart_speed(db: PathBuf, level: SmartSpeedArg) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut audio = {
        let conn = pool.open().context("opening pool connection")?;
        get_audio_state(&conn).context("reading audio state")?
    };
    audio.smart_speed_level = level.token().to_string();
    worker
        .set_audio_state(audio)
        .await
        .context("saving audio state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Smart Speed level: {}.", level.token());
    Ok(())
}

fn dsp_show(db: PathBuf) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    use conservatory_core::player::{comp_stage, leveler_stage, limiter_stage};
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let audio = get_audio_state(&conn).context("reading audio state")?;
    let dsp = &audio.dsp;
    println!("smart speed: {} (level)", audio.smart_speed_level);
    println!(
        "compressor: {}  (threshold={:+} dB ratio={}:1 attack={} ms release={} ms)",
        on_off(dsp.comp.enabled),
        dsp.comp.settings.threshold_db,
        dsp.comp.settings.ratio,
        dsp.comp.settings.attack_ms,
        dsp.comp.settings.release_ms,
    );
    println!(
        "limiter:    {}  (ceiling={:+} dB)",
        on_off(dsp.limiter.enabled),
        dsp.limiter.settings.ceiling_db,
    );
    println!(
        "leveler:    {}  (target_peak={} gausssize={})",
        on_off(dsp.leveler.enabled),
        dsp.leveler.settings.target_peak,
        dsp.leveler.settings.gausssize,
    );
    for stage in [
        comp_stage(&dsp.comp),
        limiter_stage(&dsp.limiter),
        leveler_stage(&dsp.leveler),
    ]
    .into_iter()
    .flatten()
    {
        println!("af:         {stage}");
    }
    Ok(())
}

async fn run_dsp_comp(
    db: PathBuf,
    state: OnOff,
    threshold: Option<f64>,
    ratio: Option<f64>,
    attack: Option<f64>,
    release: Option<f64>,
) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut audio = {
        let conn = pool.open().context("opening pool connection")?;
        get_audio_state(&conn).context("reading audio state")?
    };
    audio.dsp.comp.enabled = state.enabled();
    if let Some(v) = threshold {
        audio.dsp.comp.settings.threshold_db = v;
    }
    if let Some(v) = ratio {
        audio.dsp.comp.settings.ratio = v;
    }
    if let Some(v) = attack {
        audio.dsp.comp.settings.attack_ms = v;
    }
    if let Some(v) = release {
        audio.dsp.comp.settings.release_ms = v;
    }
    worker
        .set_audio_state(audio)
        .await
        .context("saving audio state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Compressor {}.", on_off(state.enabled()));
    Ok(())
}

async fn run_dsp_limiter(db: PathBuf, state: OnOff, ceiling: Option<f64>) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut audio = {
        let conn = pool.open().context("opening pool connection")?;
        get_audio_state(&conn).context("reading audio state")?
    };
    audio.dsp.limiter.enabled = state.enabled();
    if let Some(v) = ceiling {
        audio.dsp.limiter.settings.ceiling_db = v;
    }
    worker
        .set_audio_state(audio)
        .await
        .context("saving audio state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Limiter {}.", on_off(state.enabled()));
    Ok(())
}

async fn run_dsp_leveler(
    db: PathBuf,
    state: OnOff,
    target: Option<f64>,
    gausssize: Option<u32>,
) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut audio = {
        let conn = pool.open().context("opening pool connection")?;
        get_audio_state(&conn).context("reading audio state")?
    };
    audio.dsp.leveler.enabled = state.enabled();
    if let Some(v) = target {
        audio.dsp.leveler.settings.target_peak = v;
    }
    if let Some(v) = gausssize {
        audio.dsp.leveler.settings.gausssize = v;
    }
    worker
        .set_audio_state(audio)
        .await
        .context("saving audio state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Leveler {}.", on_off(state.enabled()));
    Ok(())
}

pub(crate) fn output(action: OutputAction) -> Result<()> {
    match action {
        OutputAction::Show { db } => output_show(db),
        OutputAction::Backend { db, backend } => block_on(run_output_backend(db, backend)),
        OutputAction::Resampler { db, quality } => block_on(run_output_resampler(db, quality)),
    }
}

fn output_show(db: PathBuf) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let audio = get_audio_state(&conn).context("reading audio state")?;
    println!("backend:   {}", audio.output_backend);
    println!("resampler: {}", audio.resampler.as_str());
    Ok(())
}

async fn run_output_backend(db: PathBuf, backend: BackendArg) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut audio = {
        let conn = pool.open().context("opening pool connection")?;
        get_audio_state(&conn).context("reading audio state")?
    };
    audio.output_backend = backend.as_str().to_string();
    worker
        .set_audio_state(audio)
        .await
        .context("saving audio state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Output backend set to {}.", backend.as_str());
    Ok(())
}

async fn run_output_resampler(db: PathBuf, quality: ResamplerArg) -> Result<()> {
    use conservatory_core::db::get_audio_state;
    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 1).context("opening read pool")?;
    let mut audio = {
        let conn = pool.open().context("opening pool connection")?;
        get_audio_state(&conn).context("reading audio state")?
    };
    audio.resampler = quality.to_core();
    worker
        .set_audio_state(audio)
        .await
        .context("saving audio state")?;
    worker.shutdown_ack().await.context("shutdown ack")?;
    println!("Resampler quality set to {}.", quality.to_core().as_str());
    Ok(())
}
