//! Transport actions and everything that follows the player: the now bar, glyphs, and Now Playing views.

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk4 as gtk;

use conservatory_core::db::{
    MediaKind, get_audio_state, get_tracks, load_queue_display, read_playback_state,
    show_settings_map,
};
use conservatory_core::{PlaybackConfig, Repeat, ScrobbleService};
#[cfg(any(feature = "podcasts", feature = "audiobooks"))]
use vir_gtk::widgets::{Alert, Appearance};

use super::{ConservatoryWindow, seed_now};
use crate::playqueue::{
    MixedQueueRow, build_mixed_queue, build_play_queue, fmt_position, shuffle_play_order,
};
use crate::ui::log_worker_err;
use crate::ui::objects::TrackRow;
#[cfg(any(feature = "podcasts", feature = "audiobooks"))]
use crate::ui::rows;

impl ConservatoryWindow {
    /// Fire a best-effort "now playing" ping (Phase 9d) when a music track or
    /// podcast episode starts, if scrobbling is on. Ephemeral, like MPRIS: it
    /// never touches the outbox and any failure is silent. Audiobooks are never
    /// scrobbled, so they are skipped. The listen metadata is resolved from the
    /// same source the eventual scrobble uses (`scrobble_source`), so the ping and
    /// the completed listen describe the track identically.
    fn push_now_playing(&self, kind: Option<MediaKind>, id: i64) {
        if matches!(kind, Some(MediaKind::Audiobook)) {
            return;
        }
        let config = conservatory_core::config::load_default().unwrap_or_default();
        if !config.scrobble.enabled {
            return;
        }
        let service = ScrobbleService::parse(&config.scrobble.service);
        let imp = self.imp();
        let (Some(rt), Some(pool)) = (imp.runtime.get(), imp.pool.get()) else {
            return;
        };
        // Resolve the play's metadata now (a quick pool read); a track with no
        // artist resolves to None and pings nothing.
        let Some(src) = pool.open().ok().and_then(|conn| {
            conservatory_core::db::scrobble_source(&conn, kind.unwrap_or(MediaKind::Track), id)
                .ok()
                .flatten()
        }) else {
            return;
        };
        let listen = conservatory_core::scrobble::Listen {
            listened_at: 0, // ignored by a now-playing update
            artist: src.artist,
            track: src.track,
            album: src.album,
            track_number: src.track_number,
            duration_secs: src.duration_secs,
            recording_mbid: src.recording_mbid,
        };
        let lastfm_key = config.scrobble.lastfm_api_key.clone();
        let lastfm_secret = config.scrobble.lastfm_api_secret.clone();
        rt.spawn(async move {
            let Ok(store) = conservatory_core::CredentialStore::secret_service().await else {
                return;
            };
            let token = match store.get(service.token_ref()).await {
                Ok(Some(t)) => t,
                _ => return,
            };
            match service {
                ScrobbleService::ListenBrainz => {
                    let client = conservatory_core::scrobble::ListenBrainzClient::new(token);
                    let _ = client.update_now_playing(&listen).await;
                }
                ScrobbleService::Lastfm => {
                    let (Some(key), Some(secret)) = (lastfm_key, lastfm_secret) else {
                        return;
                    };
                    let client = conservatory_core::scrobble::LastfmClient::new(key, secret, token);
                    let _ = client.update_now_playing(&listen).await;
                }
            }
        });
    }

    /// Toggle shuffle (Phase 17b, the Now-bar button / Ctrl+K). The engine is
    /// authoritative: turning it **on** reshuffles the live queue around the
    /// playing item there (where the true queue and cursor live) and returns
    /// the permutation, which the DB mirror applies off the GTK thread so the
    /// drawer stays lock-step. The played + currently-playing prefix stays
    /// put. Turning it **off** leaves the order as-is (non-destructive); it
    /// just stops governing future plays. Either way the flag is applied to
    /// the engine, reflected on the button and the window's own copy, and
    /// persisted to `audio_state`.
    pub(super) fn toggle_shuffle(&self) {
        let imp = self.imp();
        let Some(player) = imp.player.get() else {
            return;
        };
        let on = !imp.shuffle_on.get();
        // One call: the engine applies the flag, reshuffles, and returns the
        // permutation (None when turning off).
        if let (Some(perm), Some(worker), Some(rt)) = (
            player.set_shuffle(on),
            imp.worker.get().cloned(),
            imp.runtime.get(),
        ) {
            rt.spawn(async move {
                log_worker_err(worker.reorder_queue_by_positions(perm).await);
            });
        }
        imp.shuffle_on.set(on);
        if let Some(now) = imp.now_bar.get() {
            now.set_shuffle(on);
        }
        self.persist_shuffle(on);
    }

    /// Write the shuffle flag into the `audio_state` singleton (Phase 17b), reading
    /// the row first so the other audio fields are preserved. Best-effort, the
    /// `persist_repeat` idiom.
    fn persist_shuffle(&self, on: bool) {
        let imp = self.imp();
        let (Some(pool), Some(worker), Some(rt)) =
            (imp.pool.get(), imp.worker.get(), imp.runtime.get())
        else {
            return;
        };
        if let Ok(conn) = pool.open()
            && let Ok(mut state) = get_audio_state(&conn)
        {
            state.shuffle = on;
            log_worker_err(rt.block_on(worker.set_audio_state(state)));
        }
    }

    /// Cycle the repeat mode Off → All → One (Phase 17a, the Now-bar button /
    /// Ctrl+R): apply it to the engine, reflect it on the button, and persist the
    /// new mode to the `audio_state` singleton so it survives a restart.
    pub(super) fn cycle_repeat(&self) {
        let imp = self.imp();
        let Some(player) = imp.player.get() else {
            return;
        };
        let next = player.snapshot().repeat.next();
        player.set_repeat(next);
        if let Some(now) = imp.now_bar.get() {
            now.set_repeat(next);
        }
        self.persist_repeat(next);
    }

    /// Write the repeat mode into the `audio_state` singleton (Phase 17a), reading
    /// the row first so the other audio fields are preserved. Best-effort: a failed
    /// read/write leaves the engine's live mode in force for the session.
    fn persist_repeat(&self, mode: Repeat) {
        let imp = self.imp();
        let (Some(pool), Some(worker), Some(rt)) =
            (imp.pool.get(), imp.worker.get(), imp.runtime.get())
        else {
            return;
        };
        if let Ok(conn) = pool.open()
            && let Ok(mut state) = get_audio_state(&conn)
        {
            state.repeat = mode.as_str().to_string();
            log_worker_err(rt.block_on(worker.set_audio_state(state)));
        }
    }

    /// The persisted playback defaults (ReplayGain mode / preamp / clip, gapless),
    /// read fresh for each newly built queue (Phase 5.5c-ii). Falls back to the
    /// spec §10 defaults if the read is unavailable. A change applies to the next
    /// queue built, not retroactively to the playing one (the profile is baked per
    /// `PlayableItem`).
    pub(super) fn playback_config(&self) -> PlaybackConfig {
        let Some(pool) = self.imp().pool.get() else {
            return PlaybackConfig::default();
        };
        if let Ok(conn) = pool.open()
            && let Ok(state) = get_audio_state(&conn)
        {
            PlaybackConfig::from_audio_state(&state)
        } else {
            PlaybackConfig::default()
        }
    }

    /// Double-click / Enter on a track: play the visible leaf list from that row
    /// (spec §3.6).
    pub(super) fn on_track_activated(&self, pos: u32) {
        self.play_leaf_from(pos);
    }

    /// Double-click / Enter on a facet value (Phase 13e-i): play that facet's
    /// filtered set, the deadbeef-cui activate-to-play move. The activated row is
    /// already selected, but the cascade that narrows the leaf to it is debounced,
    /// so flush it synchronously (`recompute_from`) before reading the leaf, then
    /// play from the top. The `[All]` row plays everything under the other panes
    /// (its constraint is empty).
    pub(super) fn on_facet_activated(&self, pane: usize) {
        self.recompute_from(pane);
        // The first click of the double-click queued a debounced recompute;
        // the synchronous one above just did that work, so drop the pending
        // duplicate instead of rebuilding every pane a second time.
        if let Some(c) = self.imp().coalescer.get() {
            c.cancel();
        }
        self.play_leaf_from(0);
    }

    /// Play the visible leaf list from row `pos`. The selection model presents
    /// rows in display (sorted) order, so its index range is the queue order and
    /// `pos` is the start. Shared by track double-click and facet activate-to-play.
    pub(super) fn play_leaf_from(&self, pos: u32) {
        let imp = self.imp();
        // Playback needs the library root to resolve the managed relative track
        // paths; a bare `conservatory <db>` launch can browse but not play. Log a
        // hint rather than failing silently (the config-sourced root is Phase 10).
        if imp.player.get().is_some() && imp.library_root.get().is_none() {
            eprintln!(
                "conservatory: can't play without a library root \u{2014} launch as \
                 `conservatory <db> <root>`"
            );
        }
        let (Some(pool), Some(leaf), Some(player), Some(root)) = (
            imp.pool.get(),
            imp.leaf.get(),
            imp.player.get(),
            imp.library_root.get(),
        ) else {
            return;
        };

        let model = &leaf.selection;
        let n = model.n_items();
        let mut ordered_ids = Vec::with_capacity(n as usize);
        let mut labels = std::collections::HashMap::new();
        for i in 0..n {
            if let Some(row) = model.item(i).and_then(|o| o.downcast::<TrackRow>().ok()) {
                let brief = row.brief();
                let id = brief.id;
                ordered_ids.push(id);
                labels.insert(id, (brief.title, brief.artist.unwrap_or_default()));
            }
        }

        let Ok(conn) = pool.open() else { return };
        let tracks = get_tracks(&conn, &ordered_ids).unwrap_or_default();
        drop(conn);

        let (mut items, mut start) = build_play_queue(
            &ordered_ids,
            pos as usize,
            &tracks,
            root,
            &self.playback_config(),
        );
        if items.is_empty() {
            return;
        }
        // Shuffle-on (Phase 17b): reorder the built queue so the activated item
        // leads and the rest are shuffled. The DB queue written below mirrors it by
        // construction (same order), so the engine and the DB stay lock-step.
        // The window's own flag, not the polled engine snapshot: a toggle
        // followed within one ~100 ms pump cycle by this play must still shuffle.
        if imp.shuffle_on.get() && items.len() > 1 {
            let perm = shuffle_play_order(items.len(), start, seed_now());
            items = perm.iter().map(|&o| items[o].clone()).collect();
            start = 0;
        }

        // Write the DB queue through so it mirrors what the engine plays (the
        // spec §4.3 source of truth) and the drawer can render + edit it.
        // Off the GTK thread: this write is one transaction over every queued
        // row, and block_on here parked the main loop for its whole duration -
        // the repeated-double-click freeze. The drawer reload chains behind
        // the write so it still reads the new queue.
        let queue_ids: Vec<i64> = items.iter().map(|i| i.track_id).collect();
        if let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get().cloned()) {
            // The drop-import bridge idiom: the Send work (the DB write) on the
            // runtime, the GTK work (the drawer reload) on the main context.
            let handle = rt.spawn(async move { worker.replace_queue_with_tracks(queue_ids).await });
            let win = self.downgrade();
            glib::spawn_future_local(async move {
                let Some(win) = win.upgrade() else {
                    return;
                };
                match handle.await {
                    Ok(res) => log_worker_err(res),
                    Err(e) => tracing::error!(error = %e, "queue write task failed to run"),
                }
                win.reload_queue_panel();
            });
        }

        *imp.now_labels.borrow_mut() = labels;
        imp.last_shown.set(None); // force a label refresh on the next poll
        imp.last_index.set(None);
        if let Some(cur) = imp.queue_current.get() {
            cur.set(Some(start as i64));
        }
        player.play_queue(items, start);
    }

    /// On startup, load the saved DB queue into the engine paused at the cursor
    /// (Phase 4b-ii-c): reopening the app resumes where playback left off, silent
    /// until the user presses play.
    pub(super) fn resume_saved_queue(&self) {
        let imp = self.imp();
        let (Some(pool), Some(player), Some(root)) =
            (imp.pool.get(), imp.player.get(), imp.library_root.get())
        else {
            return;
        };
        let Ok(conn) = pool.open() else { return };
        let rows = load_queue_display(&conn).unwrap_or_default();
        if rows.is_empty() {
            return;
        }
        let saved = read_playback_state(&conn).ok().flatten();
        // The Now-bar label map is keyed by the item's id (a track id, or an
        // episode id for an episode item, mirroring PlayableItem.track_id).
        let mut labels = std::collections::HashMap::new();
        for r in &rows {
            if let Some(id) = r.track_id.or(r.episode_id) {
                labels.insert(id, (r.title.clone(), r.artist.clone().unwrap_or_default()));
            }
        }
        let track_ids: Vec<i64> = rows.iter().filter_map(|r| r.track_id).collect();
        let tracks = get_tracks(&conn, &track_ids).unwrap_or_default();
        let show_ids: Vec<i64> = rows.iter().filter_map(|r| r.show_id).collect();
        let settings = show_settings_map(&conn, &show_ids).unwrap_or_default();
        drop(conn);

        let mixed: Vec<MixedQueueRow> = rows
            .iter()
            .map(|r| MixedQueueRow {
                kind: r.kind,
                track_id: r.track_id,
                episode_id: r.episode_id,
                book_id: r.book_id,
                show_id: r.show_id,
                audio_path: r.audio_path.clone(),
                audio_url: r.audio_url.clone(),
            })
            .collect();
        // The cursor's id is its track_id (track), episode_id (episode), or
        // book_id (audiobook, 7c-iii).
        let cursor_kind = saved.as_ref().map(|s| s.kind).unwrap_or(MediaKind::Track);
        let cursor_id = saved.as_ref().and_then(|s| match s.kind {
            MediaKind::Track => s.track_id,
            MediaKind::Episode => s.episode_id,
            MediaKind::Audiobook => s.book_id,
        });
        let (mut items, start) = build_mixed_queue(
            &mixed,
            &tracks,
            cursor_kind,
            cursor_id,
            root,
            &self.playback_config(),
            &settings,
        );
        crate::playqueue::attach_episode_chapters(&mut items, pool);
        crate::playqueue::attach_book_chapters(&mut items, pool, root);
        if items.is_empty() {
            return;
        }
        let position = saved.map(|s| s.position).unwrap_or(0.0);
        *imp.now_labels.borrow_mut() = labels;
        imp.last_shown.set(None);
        imp.last_index.set(None);
        if let Some(cur) = imp.queue_current.get() {
            cur.set(Some(start as i64));
        }
        player.resume(items, start, position);
        self.reload_queue_panel();
    }

    /// Refresh the Now-bar from the player snapshot (the 250 ms poll). Title and
    /// artist re-render only when the track changes; position/seek/icon every tick.
    pub(super) fn refresh_now_bar(&self) {
        let imp = self.imp();
        let (Some(player), Some(now)) = (imp.player.get(), imp.now_bar.get()) else {
            return;
        };
        let snap = player.snapshot();

        // Gate the spectrum capture on real playback (Phase 12d isolation): the tap
        // targets our own mpv output node, which exists only while audio flows, so
        // the visualizer reacts to Conservatory alone and never the microphone.
        let playing = snap.track_id.is_some() && !snap.paused && !snap.ended && !snap.buffering;
        if let Some(panel) = imp.now_playing.get() {
            panel.set_playing(playing);
        }
        // Stage 3 rides the same tick: the spectrum gate, and the lyric
        // highlight following the playhead. `tick` returns immediately unless
        // the playhead actually crossed into a new line, so this is cheap.
        if let Some(full) = imp.now_playing_full.get()
            && self.now_playing_full_is_open()
        {
            full.set_playing(playing);
            full.tick(snap.position);
        }

        // Keep the stop-after-current toggle's checkmark in step with the engine,
        // which disarms the flag once the boundary fires (Phase 11d).
        if let Some(a) = imp.stop_action.get() {
            let cur = a.state().and_then(|v| v.get::<bool>()).unwrap_or(false);
            if cur != snap.stop_after_current {
                a.set_state(&snap.stop_after_current.to_variant());
            }
        }

        if snap.ended || snap.track_id.is_none() {
            if imp.last_shown.get().is_some() {
                imp.last_shown.set(None);
                imp.last_index.set(None);
                now.clear();
                if let Some(full) = imp.now_playing_full.get() {
                    full.clear();
                }
                self.refresh_now_playing(None, None);
                *imp.tech_static.borrow_mut() = (None, None, None);
                if let Some(label) = imp.status_left.get() {
                    label.set_text("");
                }
                // The title follows playback (16.5i); idle reverts to the app.
                self.set_title(Some(&crate::statusbar::window_title(None)));
            }
            return;
        }

        // Detect an item change on the queue slot as well as the id: a track and
        // an episode can share an id, so `track_id` alone missed some advances and
        // left the drawer / Now-bar showing the previous song.
        if imp.last_shown.get() != snap.track_id || imp.last_index.get() != snap.current_index {
            imp.last_shown.set(snap.track_id);
            imp.last_index.set(snap.current_index);
            if let Some(id) = snap.track_id {
                // Resolve title / artist / cover by (kind, id). A track and an
                // episode share the snapshot's id field, so the kind decides which
                // read to use: without this an episode read nothing from
                // `track_metadata` and the Now-bar kept the previous song's cover.
                let np =
                    imp.pool
                        .get()
                        .and_then(|pool| pool.open().ok())
                        .and_then(|conn| match snap.kind {
                            Some(MediaKind::Episode) => {
                                conservatory_core::db::episode_metadata(&conn, id)
                                    .ok()
                                    .flatten()
                            }
                            Some(MediaKind::Audiobook) => {
                                conservatory_core::db::book_metadata(&conn, id)
                                    .ok()
                                    .flatten()
                            }
                            _ => conservatory_core::db::track_metadata(&conn, id)
                                .ok()
                                .flatten(),
                        });
                let (title, artist, album, cover, accent) = match np {
                    Some(np) => (
                        np.title,
                        np.artist.unwrap_or_default(),
                        np.album,
                        np.album_cover_path,
                        np.album_accent_rgb,
                    ),
                    None => ("\u{2014}".to_string(), String::new(), None, None, None),
                };
                now.title.set_text(&title);
                now.artist.set_text(&crate::ui::now_bar::now_bar_subtitle(
                    &artist,
                    album.as_deref(),
                ));
                // The window title reflects the playing item (16.5i).
                self.set_title(Some(&crate::statusbar::window_title(Some((
                    &title, &artist,
                )))));
                let abs = match (imp.library_root.get(), cover) {
                    (Some(root), Some(cp)) => Some(root.join(cp)),
                    _ => None,
                };
                now.set_cover(abs.as_deref(), accent);
                // Waveform envelope (Phase 19a-ii): clear the old shape, then for a
                // music track decode the new one off the GTK thread and apply it
                // when it lands (stamped with the generation so a late decode after
                // another track change is dropped). Episodes / books and any remote
                // item keep the flat seek bar.
                let generation = now.waveform.begin_load();
                if matches!(snap.kind, Some(MediaKind::Track) | None)
                    && let (Some(rt), Some(root)) = (imp.runtime.get(), imp.library_root.get())
                    && let Some(rel) = imp
                        .pool
                        .get()
                        .and_then(|pool| pool.open().ok())
                        .and_then(|conn| conservatory_core::db::get_track(&conn, id).ok().flatten())
                        .map(|t| t.file_path)
                {
                    let abs_audio = root.join(rel);
                    let handle = rt.spawn_blocking(move || {
                        conservatory_core::envelope_for(
                            &abs_audio,
                            conservatory_core::DEFAULT_BUCKETS,
                        )
                        .ok()
                    });
                    let waveform = now.waveform.clone();
                    glib::spawn_future_local(async move {
                        if let Ok(env) = handle.await {
                            waveform.apply_envelope(generation, env.map(|e| e.peak));
                        }
                    });
                }
                // Keep the Now Playing drawer in step with the new item.
                self.refresh_now_playing(snap.kind, Some(id));
                // ...and stage 3, which needs the new track's lyrics and detail,
                // not just a new title.
                self.refresh_now_playing_full();
                // Now-playing ping (Phase 9d): tell the history service what is
                // playing when a new item actually starts (not a paused resume).
                if !snap.paused {
                    self.push_now_playing(snap.kind, id);
                }
                // Quick-seek buttons (16.5f): spoken word only, amounts from
                // the playing episode's show overrides.
                self.refresh_quick_seek();
                // Cache the playing track's static tech fields for the status bar
                // (Phase 11b). Only tracks carry these DB columns; an episode /
                // book leaves the line blank (channels still folds in per tick).
                *imp.tech_static.borrow_mut() = match snap.kind {
                    Some(MediaKind::Track) | None => imp
                        .pool
                        .get()
                        .and_then(|pool| pool.open().ok())
                        .and_then(|conn| conservatory_core::db::get_track(&conn, id).ok().flatten())
                        .map(|t| (t.format, t.sample_rate, t.bitrate))
                        .unwrap_or((None, None, None)),
                    _ => (None, None, None),
                };
            }
        }

        now.play_btn.set_icon_name(if snap.paused {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        });
        // Buffering spinner + streaming glyph (v0.0.38).
        now.set_status(snap.buffering, snap.streaming);
        // Chapter-skip buttons appear only for an item with chapters (6c-iii-b).
        now.set_chapter_nav_visible(snap.chapter_count > 0);
        // The spoken-word playback affordance: per-show settings for an
        // episode, per-book settings for an audiobook (16.5f); hidden for music.
        now.podcast_btn.set_visible(matches!(
            snap.kind,
            Some(MediaKind::Episode) | Some(MediaKind::Audiobook)
        ));
        // Sleep timer (6c-iii-d): the moon button shows whenever something is
        // loaded (the media-agnostic scope decision); its label tracks the timer.
        now.sleep_btn.set_visible(snap.track_id.is_some());
        now.set_sleep(snap.sleep);
        // Live drawer extras (6c-iii-c): the current-chapter highlight follows the
        // playhead and the Smart Speed saved time ticks up. Cheap no-ops when the
        // drawer is closed or there is nothing to show.
        if let Some(panel) = imp.now_playing.get()
            && panel.is_open()
        {
            panel.set_current_chapter(snap.current_chapter);
            panel.set_smart_speed(snap.smart_speed_active, snap.smart_speed_saved);
            panel.set_sleep(snap.sleep, snap.kind);
        }
        now.position
            .set_text(&fmt_position(snap.position, snap.duration));
        match snap.duration {
            Some(d) if d > 0.0 => {
                now.waveform.set_sensitive(true);
                now.waveform.set_position(snap.position.min(d), Some(d));
            }
            _ => {
                now.waveform.set_sensitive(false);
                now.waveform.set_position(snap.position, snap.duration);
            }
        }

        // Status bar tech line (Phase 11b): the cached static fields plus the
        // live mpv channel count. Cheap (no DB); the label no-ops on no change.
        if let Some(label) = imp.status_left.get() {
            let st = imp.tech_static.borrow();
            let channels = snap
                .channels
                .filter(|_| snap.kind == Some(MediaKind::Track));
            label.set_text(&crate::statusbar::tech_line(
                st.0.as_deref(),
                st.1,
                channels,
                st.2,
            ));
        }
    }

    /// Update the leaf play-status glyph column (Phase 11b) when playback moves.
    /// Walks the store only when the playing track id or pause state changed
    /// since the last apply, flipping each row's `playing` property; the bound
    /// glyph cells repaint themselves (no full-store rebind).
    pub(super) fn refresh_play_glyphs(&self) {
        let imp = self.imp();
        let (Some(player), Some(leaf)) = (imp.player.get(), imp.leaf.get()) else {
            return;
        };
        let snap = player.snapshot();
        let is_track = snap.kind == Some(MediaKind::Track) && !snap.ended;
        let playing_id = if is_track { snap.track_id } else { None };
        let state = (playing_id, snap.paused);
        if imp.last_play_state.get() == Some(state) {
            return;
        }
        imp.last_play_state.set(Some(state));
        let n = leaf.store.n_items();
        for i in 0..n {
            if let Some(row) = leaf.store.item(i).and_downcast::<TrackRow>() {
                // Read the id through the row's `with`, no per-row clone: a
                // full walk used to clone a `TrackBrief` per row (~8-10
                // allocations each) on the GTK thread per state change (issue
                // #10). The walk covers the whole master store, so rows a
                // filter currently hides carry the right state when it lifts.
                let id = row.id();
                let s = crate::statusbar::play_state(id, playing_id, is_track, snap.paused);
                if row.playing() != s {
                    row.set_playing(s);
                }
            }
        }
    }

    /// Toggle stop-after-current (Phase 11d, `Ctrl+M`): the engine finishes the
    /// current item, then pauses at the boundary instead of playing on.
    pub(super) fn toggle_stop_after_current(&self) {
        let imp = self.imp();
        let Some(player) = imp.player.get() else {
            return;
        };
        let new = !player.snapshot().stop_after_current;
        player.set_stop_after_current(new);
        if let Some(a) = imp.stop_action.get() {
            a.set_state(&new.to_variant());
        }
    }

    /// Jump to the playing track in the leaf list (Phase 11d, `Ctrl+J`): select
    /// and scroll to it. A no-op when the playing item is not a track in the
    /// current view (e.g. an episode, or filtered out).
    pub(super) fn jump_to_current(&self) {
        let imp = self.imp();
        let (Some(player), Some(leaf)) = (imp.player.get(), imp.leaf.get()) else {
            return;
        };
        let snap = player.snapshot();
        if snap.kind != Some(MediaKind::Track) {
            return;
        }
        let Some(id) = snap.track_id else {
            return;
        };
        let model = &leaf.selection;
        let n = model.n_items();
        let ids: Vec<i64> = (0..n)
            .filter_map(|i| model.item(i).and_downcast::<TrackRow>())
            .map(|r| r.brief().id)
            .collect();
        if let Some(pos) = crate::statusbar::current_row_index(&ids, id) {
            model.select_item(pos, true);
            leaf.column_view
                .scroll_to(pos, None, gtk::ListScrollFlags::FOCUS, None);
        }
    }

    /// Open the per-show playback settings (speed / Smart Speed / Voice Boost) for
    /// the currently-playing podcast episode's show, from the Now-bar affordance.
    /// The library-management fields (skip intro/outro, inbox policy) are preserved
    /// from the stored row; this is the transport-side shortcut to the show gear,
    /// so the controls live near play/pause where you reach for them.
    #[cfg(feature = "podcasts")]
    pub(super) fn open_playing_show_settings(&self, anchor: &gtk::Button) {
        use crate::ui::podcasts::{
            MAX_SPEED, MIN_SPEED, default_settings, settings_from_form, skip_override,
        };
        use conservatory_core::db::{get_episode, get_show, get_show_settings};

        let imp = self.imp();
        let (Some(player), Some(pool)) = (imp.player.get(), imp.pool.get()) else {
            return;
        };
        let snap = player.snapshot();
        let (Some(MediaKind::Episode), Some(episode_id)) = (snap.kind, snap.track_id) else {
            return;
        };
        let Ok(conn) = pool.open() else { return };
        let Some(ep) = get_episode(&conn, episode_id).ok().flatten() else {
            return;
        };
        let show_id = ep.show_id;
        let show_title = get_show(&conn, show_id)
            .ok()
            .flatten()
            .map(|s| s.title)
            .unwrap_or_else(|| "Show".to_string());
        let cur = get_show_settings(&conn, show_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| default_settings(show_id));
        drop(conn);

        let group = rows::group(
            None,
            Some(
                "Smart Speed trims dead air; Voice Boost lifts quiet, uneven speech. \
                 They apply to this show's episodes when you play them.",
            ),
        );
        let (speed_row, speed) = rows::spin_row("Playback speed", None, MIN_SPEED, MAX_SPEED, 0.05);
        speed.set_digits(2);
        speed.set_value(cur.playback_speed);
        let (smart_row, smart) = rows::switch_row("Smart Speed", None);
        smart.set_active(cur.smart_speed);
        let (voice_row, voice) = rows::switch_row("Voice Boost", None);
        voice.set_active(cur.voice_boost);
        // The Now-bar quick-seek amounts (16.5f), editable right where the
        // buttons live; 0 inherits the defaults (15 back / 30 forward).
        let (back_row, back) = rows::spin_row(
            "Skip back (seconds)",
            Some("0 uses the default (15)"),
            0.0,
            300.0,
            5.0,
        );
        back.set_value(cur.skip_back.unwrap_or(0) as f64);
        let (fwd_row, fwd) = rows::spin_row(
            "Skip forward (seconds)",
            Some("0 uses the default (30)"),
            0.0,
            300.0,
            5.0,
        );
        fwd.set_value(cur.skip_forward.unwrap_or(0) as f64);
        group.add(&speed_row);
        group.add(&smart_row);
        group.add(&voice_row);
        group.add(&back_row);
        group.add(&fwd_row);

        let dialog = Alert::new(Some(&show_title), None);
        dialog.set_extra_child(Some(group.widget()));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("save", "Save");
        dialog.set_response_appearance("save", Appearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");

        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "save" {
                return;
            }
            let Some(win) = weak.upgrade() else { return };
            let imp = win.imp();
            let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
                return;
            };
            let settings = settings_from_form(
                show_id,
                speed.value(),
                smart.is_active(),
                voice.is_active(),
                cur.skip_intro,
                cur.skip_outro,
                skip_override(back.value()),
                skip_override(fwd.value()),
                cur.inbox_policy,
            );
            log_worker_err(rt.block_on(worker.upsert_show_settings(settings)));
            // Apply to the episode playing now so the change is heard immediately,
            // not only from the next episode (the persisted settings cover that).
            if let Some(player) = imp.player.get() {
                player.set_spoken(speed.value(), smart.is_active(), voice.is_active());
            }
            // The quick-seek amounts may have changed for the playing episode.
            win.refresh_quick_seek();
        });
        dialog.present(Some(anchor));
    }

    /// Music-only builds carry the Now-bar button but never show it (no episodes),
    /// so the handler is an inert stub.
    #[cfg(not(feature = "podcasts"))]
    pub(super) fn open_playing_show_settings(&self, _anchor: &gtk::Button) {}

    /// Resolve and apply the Now-bar quick-seek state for the current item
    /// (16.5f): visible for spoken word only, amounts from the playing
    /// episode's show overrides (books and shows without overrides use the
    /// 15/30 defaults). The episode/show reads are core-owned, so no feature
    /// gate is needed.
    fn refresh_quick_seek(&self) {
        let imp = self.imp();
        let (Some(player), Some(now)) = (imp.player.get(), imp.now_bar.get()) else {
            return;
        };
        let snap = player.snapshot();
        let spoken = matches!(
            snap.kind,
            Some(MediaKind::Episode) | Some(MediaKind::Audiobook)
        );
        let settings = match (snap.kind, snap.track_id) {
            (Some(MediaKind::Episode), Some(id)) => imp
                .pool
                .get()
                .and_then(|pool| pool.open().ok())
                .and_then(|conn| {
                    let ep = conservatory_core::db::get_episode(&conn, id)
                        .ok()
                        .flatten()?;
                    conservatory_core::db::get_show_settings(&conn, ep.show_id)
                        .ok()
                        .flatten()
                }),
            _ => None,
        };
        let (back, forward) = conservatory_core::resolve_skip_amounts(settings.as_ref());
        now.set_quick_seek(spoken, back, forward);
    }

    /// Open the per-book playback settings for the currently-playing audiobook
    /// from the Now-bar affordance (16.5f, the `open_playing_show_settings`
    /// twin): speed / Smart Speed / Voice Boost, written through
    /// the worker without changing the resume cursor. The playing book
    /// also takes the settings immediately.
    #[cfg(feature = "audiobooks")]
    pub(super) fn open_playing_book_settings(&self, anchor: &gtk::Button) {
        use crate::ui::audiobooks::{MAX_SPEED, MIN_SPEED};
        use conservatory_core::db::{get_book, get_book_playback};

        let imp = self.imp();
        let (Some(player), Some(pool)) = (imp.player.get(), imp.pool.get()) else {
            return;
        };
        let snap = player.snapshot();
        let (Some(MediaKind::Audiobook), Some(book_id)) = (snap.kind, snap.track_id) else {
            return;
        };
        let Ok(conn) = pool.open() else { return };
        let title = get_book(&conn, book_id)
            .ok()
            .flatten()
            .map(|b| b.title)
            .unwrap_or_else(|| "Playback settings".to_string());
        let cur = get_book_playback(&conn, book_id).ok().flatten();
        drop(conn);

        let group = rows::group(
            None,
            Some(
                "Smart Speed trims dead air; Voice Boost lifts quiet, uneven narration. \
                 These apply to this book when you play it.",
            ),
        );
        let (speed_row, speed) = rows::spin_row("Playback speed", None, MIN_SPEED, MAX_SPEED, 0.05);
        speed.set_digits(2);
        speed.set_value(cur.as_ref().and_then(|p| p.speed).unwrap_or(1.0));
        let (smart_row, smart) = rows::switch_row("Smart Speed", None);
        smart.set_active(cur.as_ref().and_then(|p| p.smart_speed).unwrap_or(false));
        let (voice_row, voice) = rows::switch_row("Voice Boost", None);
        voice.set_active(cur.as_ref().and_then(|p| p.voice_boost).unwrap_or(false));
        group.add(&speed_row);
        group.add(&smart_row);
        group.add(&voice_row);

        let dialog = Alert::new(Some(&title), None);
        dialog.set_extra_child(Some(group.widget()));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("save", "Save");
        dialog.set_response_appearance("save", Appearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");

        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "save" {
                return;
            }
            let Some(win) = weak.upgrade() else { return };
            let imp = win.imp();
            let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
                return;
            };
            let result = rt.block_on(worker.set_book_playback_overrides(
                book_id,
                Some(speed.value()),
                Some(smart.is_active()),
                Some(voice.is_active()),
            ));
            if result.is_err() {
                log_worker_err(result);
                return;
            }
            if let Some(player) = imp.player.get() {
                let snap = player.snapshot();
                if snap.kind == Some(MediaKind::Audiobook) && snap.track_id == Some(book_id) {
                    player.set_spoken(speed.value(), smart.is_active(), voice.is_active());
                }
            }
        });
        dialog.present(Some(anchor));
    }

    /// Podcasts-only / music-only builds never show the gear for a book.
    #[cfg(not(feature = "audiobooks"))]
    pub(super) fn open_playing_book_settings(&self, _anchor: &gtk::Button) {}

    /// Toggle the bottom Now Playing drawer; when opening, fill it from the
    /// current snapshot so it never shows stale content (v0.0.38). The toggle
    /// happens *before* the refresh: `refresh_now_playing` no-ops while the drawer
    /// reads closed, so refreshing first would leave the freshly-opened drawer
    /// stale.
    pub(super) fn toggle_now_playing(&self) {
        let imp = self.imp();
        let Some(panel) = imp.now_playing.get() else {
            return;
        };
        let opening = !panel.is_open();
        panel.toggle();
        if opening && let Some(player) = imp.player.get() {
            let snap = player.snapshot();
            // Mirror the Now-bar's ended guard (16.5b): opening the drawer
            // after the queue finished shows the idle page, not the last item
            // dressed up as "Now Playing".
            let id = if snap.ended { None } else { snap.track_id };
            self.refresh_now_playing(snap.kind, id);
        }
    }

    /// Stage 2 to stage 3: swap the content area for the full Now Playing page.
    ///
    /// The drawer closes on the way in. Leaving it open would stack two copies
    /// of the same information with two live spectrum taps, and the drawer is
    /// what the Escape path restores, so closing it here is also what makes
    /// going back land on stage 2 rather than stage 1.
    pub(super) fn open_now_playing_full(&self) {
        let imp = self.imp();
        let (Some(stack), Some(full)) = (imp.view_stack.get(), imp.now_playing_full.get()) else {
            return;
        };
        if let Some(name) = stack.visible_child_name()
            && name != "nowplaying-full"
        {
            *imp.view_before_full.borrow_mut() = Some(name.to_string());
        }
        if let Some(panel) = imp.now_playing.get()
            && panel.is_open()
        {
            panel.toggle();
        }
        stack.set_visible_child_name("nowplaying-full");
        let _ = full;
        self.refresh_now_playing_full();
    }

    /// Stage 3 back to stage 2: restore the view we came from and re-open the
    /// drawer, so the walk down is symmetrical with the walk up.
    pub(super) fn close_now_playing_full(&self) {
        let imp = self.imp();
        let Some(stack) = imp.view_stack.get() else {
            return;
        };
        if stack.visible_child_name().as_deref() != Some("nowplaying-full") {
            return;
        }
        let previous = imp.view_before_full.borrow_mut().take();
        if let Some(name) = previous {
            stack.set_visible_child_name(&name);
        }
        if let Some(panel) = imp.now_playing.get()
            && !panel.is_open()
        {
            self.toggle_now_playing();
        }
    }

    /// True while stage 3 is the visible view.
    pub(super) fn now_playing_full_is_open(&self) -> bool {
        self.imp()
            .view_stack
            .get()
            .and_then(|s| s.visible_child_name())
            .as_deref()
            == Some("nowplaying-full")
    }

    /// Fill stage 3 from the current snapshot: identity, cover, technical
    /// detail, and lyrics. A no-op while the page is not visible, mirroring the
    /// drawer's guard so an advancing queue does no needless reads.
    fn refresh_now_playing_full(&self) {
        let imp = self.imp();
        let Some(full) = imp.now_playing_full.get() else {
            return;
        };
        if !self.now_playing_full_is_open() {
            return;
        }
        let (Some(player), Some(pool)) = (imp.player.get(), imp.pool.get()) else {
            full.clear();
            return;
        };
        let snap = player.snapshot();
        let id = if snap.ended { None } else { snap.track_id };
        let (Some(id), Ok(conn)) = (id, pool.open()) else {
            full.clear();
            return;
        };
        // Same gate the drawer uses: the spectrum tap targets our own mpv
        // output node, which only exists while audio is actually flowing.
        full.set_playing(snap.track_id.is_some() && !snap.paused && !snap.ended && !snap.buffering);

        // Tracks are the case with technical detail and lyrics to show. Episodes
        // and books still get identity and cover; their own extras (chapters,
        // Smart Speed) stay on the drawer, which is where they are functional.
        match snap.kind {
            Some(MediaKind::Track) | None => {
                use conservatory_core::db::{get_track, track_metadata};
                let (Ok(Some(np)), Ok(Some(track))) =
                    (track_metadata(&conn, id), get_track(&conn, id))
                else {
                    full.clear();
                    return;
                };
                full.set_now_playing(&np.title, &np.artist.clone().unwrap_or_default());
                let cover_abs = match (imp.library_root.get(), np.album_cover_path.as_deref()) {
                    (Some(root), Some(cp)) => Some(root.join(cp)),
                    _ => None,
                };
                full.set_cover(cover_abs.as_deref(), np.album_accent_rgb);
                full.set_metadata(&crate::ui::now_playing_full::track_meta_rows(&track));
                let audio_abs = imp
                    .library_root
                    .get()
                    .map(|root| root.join(&track.file_path));
                full.set_lyrics(audio_abs.and_then(|p| conservatory_core::lyrics::load_for(&p)));
            }
            _ => {
                use conservatory_core::db::{book_metadata, episode_metadata};
                let np = match snap.kind {
                    Some(MediaKind::Audiobook) => book_metadata(&conn, id).ok().flatten(),
                    _ => episode_metadata(&conn, id).ok().flatten(),
                };
                let Some(np) = np else {
                    full.clear();
                    return;
                };
                full.set_now_playing(&np.title, &np.artist.clone().unwrap_or_default());
                let cover_abs = match (imp.library_root.get(), np.album_cover_path.as_deref()) {
                    (Some(root), Some(cp)) => Some(root.join(cp)),
                    _ => None,
                };
                full.set_cover(cover_abs.as_deref(), np.album_accent_rgb);
                full.set_metadata(&[]);
                full.set_lyrics(None);
            }
        }
    }

    /// Refresh the Now Playing drawer for `(kind, id)`: read the item's title /
    /// subtitle / cover and its chapter list (v0.0.38). A no-op while the drawer is
    /// closed, so the queue advancing does not do needless reads.
    fn refresh_now_playing(&self, kind: Option<MediaKind>, id: Option<i64>) {
        let imp = self.imp();
        let Some(panel) = imp.now_playing.get() else {
            return;
        };
        if !panel.is_open() {
            return;
        }
        let (Some(id), Some(pool)) = (id, imp.pool.get()) else {
            panel.clear();
            return;
        };
        let Ok(conn) = pool.open() else {
            return;
        };
        use conservatory_core::db::{
            book_chapters, book_metadata, episode_metadata, get_album, get_book, get_track,
            list_chapters, track_metadata,
        };
        match kind {
            Some(MediaKind::Audiobook) => {
                let (Ok(Some(np)), Ok(Some(book))) =
                    (book_metadata(&conn, id), get_book(&conn, id))
                else {
                    panel.clear();
                    return;
                };
                let chapters = book_chapters(&conn, id).unwrap_or_default();
                panel.set_now_playing(&np.title, &np.artist.clone().unwrap_or_default());
                let cover_abs = match (imp.library_root.get(), np.album_cover_path.as_deref()) {
                    (Some(root), Some(cp)) => Some(root.join(cp)),
                    _ => None,
                };
                panel.set_cover(cover_abs.as_deref(), book.accent_rgb);
                // The clickable chapter list speaks book-absolute time (the engine's
                // `Seek` is absolute too): synthesize a `Chapter` per mark.
                if let Some(player) = imp.player.get() {
                    let plan = conservatory_core::player::plan_book(&chapters);
                    let marks: Vec<conservatory_core::db::Chapter> = plan
                        .marks
                        .iter()
                        .enumerate()
                        .map(|(i, m)| conservatory_core::db::Chapter {
                            id: i as i64,
                            episode_id: 0,
                            start_time: m.start_time,
                            end_time: None,
                            title: m.title.clone(),
                            url: None,
                            image_path: None,
                        })
                        .collect();
                    panel.set_chapters(&marks, player);
                }
            }
            Some(MediaKind::Episode) => {
                let Ok(Some(np)) = episode_metadata(&conn, id) else {
                    panel.clear();
                    return;
                };
                panel.set_now_playing(&np.title, &np.artist.clone().unwrap_or_default());
                let cover_abs = match (imp.library_root.get(), np.album_cover_path.as_deref()) {
                    (Some(root), Some(cp)) => Some(root.join(cp)),
                    _ => None,
                };
                panel.set_cover(cover_abs.as_deref(), None);
                // The clickable chapter list tracks the playing episode (6c-iii-c);
                // the current-chapter highlight + Smart Speed line tick from the
                // per-poll snapshot in `refresh_now_bar`.
                if let Some(player) = imp.player.get() {
                    let chapters = list_chapters(&conn, id).unwrap_or_default();
                    panel.set_chapters(&chapters, player);
                }
            }
            _ => {
                let (Ok(Some(np)), Ok(Some(track))) =
                    (track_metadata(&conn, id), get_track(&conn, id))
                else {
                    panel.clear();
                    return;
                };
                let album = track
                    .album_id
                    .and_then(|aid| get_album(&conn, aid).ok().flatten());
                let subtitle = crate::ui::now_bar::now_bar_subtitle(
                    &np.artist.clone().unwrap_or_default(),
                    np.album.as_deref(),
                );
                panel.set_now_playing(&np.title, &subtitle);
                let cover_abs = match (imp.library_root.get(), np.album_cover_path.as_deref()) {
                    (Some(root), Some(cp)) => Some(root.join(cp)),
                    _ => None,
                };
                panel.set_cover(
                    cover_abs.as_deref(),
                    album.as_ref().and_then(|a| a.accent_rgb),
                );
                // A track has no chapters: hide the section.
                if let Some(player) = imp.player.get() {
                    panel.set_chapters(&[], player);
                }
            }
        }
    }
}
