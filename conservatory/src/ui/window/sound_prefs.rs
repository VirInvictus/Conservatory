//! Sound settings: the equalizer, the DSP rack, and output, as pages and persisted state.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk4 as gtk;

use conservatory_core::Repeat;
use conservatory_core::db::{
    EQ_CENTRES, EqState, ResamplerQuality, get_audio_state, get_eq_preset, get_eq_state,
    list_eq_presets, list_peq_bands,
};
use vir_gtk::widgets::{Alert, Appearance};

use super::ConservatoryWindow;
use super::preferences::pref_page;
use crate::ui::{log_worker_err, rows, sound};

impl ConservatoryWindow {
    /// Push the persisted EQ state into the engine at startup (Phase 5.5b-ii).
    pub(super) fn apply_persisted_eq(&self) {
        let imp = self.imp();
        let (Some(pool), Some(player)) = (imp.pool.get(), imp.player.get()) else {
            return;
        };
        if let Ok(conn) = pool.open() {
            if let Ok(eq) = get_eq_state(&conn) {
                player.set_eq(eq);
            }
            // The parametric bands ride the same launch push (the 5.5b
            // follow-on); an empty set is a harmless no-op.
            if let Ok(peq) = list_peq_bands(&conn) {
                player.set_peq_bands(peq);
            }
        }
    }

    /// Push the persisted DSP modules + output backend / resampler into the engine
    /// at startup (Phase 5.5c-ii). 5.5c-i stored the DSP state but the GUI never
    /// applied it; this fixes that and adds the output half.
    pub(super) fn apply_persisted_audio(&self) {
        let imp = self.imp();
        let (Some(pool), Some(player)) = (imp.pool.get(), imp.player.get()) else {
            return;
        };
        if let Ok(conn) = pool.open()
            && let Ok(state) = get_audio_state(&conn)
        {
            player.set_dsp(state.dsp);
            player.set_smart_speed_level(conservatory_core::player::SmartSpeedLevel::from_db(
                &state.smart_speed_level,
            ));
            player.set_output_backend(state.output_backend);
            player.set_resampler_quality(state.resampler);
            // Restore the transport modes into the engine (Phase 17): the Now-bar
            // button follows via the refresh poll. Shuffle is a queue-order mode
            // wired at Phase 17b; the flag is restored here so a later Play honours
            // it (the resumed queue itself is left in its saved order, not
            // reshuffled).
            let repeat = Repeat::from_stored(&state.repeat);
            player.set_repeat(repeat);
            player.set_shuffle(state.shuffle);
            imp.shuffle_on.set(state.shuffle);
            if let Some(now) = imp.now_bar.get() {
                now.set_repeat(repeat);
                now.set_shuffle(state.shuffle);
            }
        }
    }

    /// Build the DB-backed Sound page and add it to the Preferences `stack`. A
    /// no-op when no library is open: the EQ presets and `audio_state` singletons
    /// it edits live in the library DB, and live band changes need the player
    /// engine, neither of which exists without a library. Keeping it out of
    /// [`Self::open_preferences`] is what lets the config pages open with no
    /// library (the dead-gear fix).
    pub(super) fn attach_sound_page(&self, stack: &gtk::Stack, dialog: &gtk::Window) {
        let Some(pool) = self.imp().pool.get() else {
            return;
        };
        let (state, presets) = {
            let Ok(conn) = pool.open() else { return };
            (
                get_eq_state(&conn).unwrap_or_else(|_| EqState::flat()),
                list_eq_presets(&conn).unwrap_or_default(),
            )
        };
        // Suppress the slider/combo feedback loop while we set values
        // programmatically (a preset load / reset), so it is not seen as an edit.
        let suppress = Rc::new(Cell::new(false));

        // The EQ sliders, one per band, under a centre-frequency label.
        let slider_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        slider_box.set_homogeneous(true);
        slider_box.set_margin_top(6);
        slider_box.set_margin_bottom(6);
        let mut sliders = Vec::with_capacity(EQ_CENTRES.len());
        for (i, centre) in EQ_CENTRES.iter().enumerate() {
            let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
            col.set_hexpand(true);
            let slider = sound::eq_slider(state.bands[i]);
            let label = gtk::Label::new(Some(&fmt_centre(*centre)));
            label.add_css_class("caption");
            label.add_css_class("dim-label");
            col.append(&slider);
            col.append(&label);
            slider_box.append(&col);
            sliders.push(slider);
        }
        let sliders = Rc::new(sliders);

        let eq_group = rows::group(
            Some("Equalizer"),
            Some("Drag a band to hear it change live (dB). Applies to everything you play."),
        );
        eq_group.add(&slider_box);

        // Preset picker: the named presets plus a trailing "Custom" marker.
        let (preset_row_w, preset_row) =
            rows::combo_row("Preset", None, &sound::preset_labels(&presets));
        let initial = sound::match_preset(&state.bands, &presets, state.preset.as_deref());
        preset_row.set_selected(sound::preset_index(&presets, initial.as_deref()));

        let save_btn = gtk::Button::with_label("Save as…");
        let delete_btn = gtk::Button::with_label("Delete");
        let reset_btn = gtk::Button::with_label("Reset");
        let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        btns.append(&save_btn);
        btns.append(&delete_btn);
        btns.append(&reset_btn);
        let presets_group = rows::group(Some("Presets"), None);
        presets_group.set_header_suffix(&btns);
        presets_group.add(&preset_row_w);

        let (sound_page, sound_box) = pref_page();
        sound_box.append(eq_group.widget());
        sound_box.append(presets_group.widget());
        stack.add_titled(&sound_page, Some("sound"), "Sound");

        // The ReplayGain / DSP / Output groups (Phase 5.5c-ii), backed by the
        // singleton `audio_state` (separate from the EQ's own table above).
        self.add_audio_groups(&sound_box, dialog);

        // Slider drag → live band change + mark the EQ "Custom".
        for (i, slider) in sliders.iter().enumerate() {
            let weak = self.downgrade();
            let suppress = suppress.clone();
            let picker = preset_row.downgrade();
            slider.connect_value_changed(move |s| {
                if suppress.get() {
                    return;
                }
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.set_eq_band(i, s.value());
                }
                if let Some(picker) = picker.upgrade()
                    && let Some(model) = picker.model()
                {
                    picker.set_selected(model.n_items() - 1);
                }
            });
        }

        // Preset selected → load it into the sliders + the engine.
        {
            let weak = self.downgrade();
            let suppress = suppress.clone();
            let sliders = sliders.clone();
            preset_row.connect_selected_notify(move |row| {
                if !suppress.get()
                    && let (Some(win), Some(name)) = (weak.upgrade(), sound::selected_preset(row))
                {
                    win.load_eq_preset(&name, &sliders, &suppress);
                }
            });
        }

        {
            let weak = self.downgrade();
            let sliders = sliders.clone();
            let picker = preset_row.downgrade();
            let suppress = suppress.clone();
            save_btn.connect_clicked(move |btn| {
                if let Some(win) = weak.upgrade() {
                    let picker = picker.clone();
                    let suppress = suppress.clone();
                    win.prompt_save_eq_preset(&sliders, btn, move |win, name| {
                        if let Some(picker) = picker.upgrade() {
                            let presets = win.eq_presets();
                            suppress.set(true);
                            sound::replace_presets(&picker, &presets, Some(name));
                            suppress.set(false);
                        }
                    });
                }
            });
        }
        {
            let weak = self.downgrade();
            let sliders = sliders.clone();
            let suppress = suppress.clone();
            let picker = preset_row.clone();
            delete_btn.connect_clicked(move |_| {
                if let (Some(win), Some(name)) = (weak.upgrade(), sound::selected_preset(&picker))
                    && win.delete_eq_preset(&name)
                {
                    let bands = read_slider_bands(&sliders);
                    let presets = win.eq_presets();
                    let selected = sound::match_preset(&bands, &presets, None);
                    suppress.set(true);
                    sound::replace_presets(&picker, &presets, selected.as_deref());
                    suppress.set(false);
                    win.persist_eq(bands, selected);
                }
            });
        }
        {
            let weak = self.downgrade();
            let sliders = sliders.clone();
            let suppress = suppress.clone();
            let picker = preset_row.clone();
            reset_btn.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                suppress.set(true);
                for s in sliders.iter() {
                    s.set_value(0.0);
                }
                picker.set_selected(sound::preset_index(&win.eq_presets(), Some("Flat")));
                suppress.set(false);
                win.persist_and_apply_eq([0.0; EQ_CENTRES.len()], Some("Flat".to_string()));
            });
        }

        // Slider drags apply live. Save the final bands and current preset on close.
        {
            let weak = self.downgrade();
            dialog.connect_close_request(move |_| {
                if let Some(win) = weak.upgrade() {
                    let bands = read_slider_bands(&sliders);
                    let selected = sound::selected_preset(&preset_row);
                    let preset =
                        sound::match_preset(&bands, &win.eq_presets(), selected.as_deref());
                    win.persist_eq(bands, preset);
                }
                glib::Propagation::Proceed
            });
        }
    }

    /// Build the ReplayGain / DSP / Output groups of the Sound page (Phase
    /// 5.5c-ii) and wire them to the singleton `audio_state` (separate from the
    /// EQ's own table). DSP + output changes apply to the engine live; ReplayGain
    /// / gapless changes are resolved per-queue (so they take effect on the next
    /// built queue, not retroactively). The whole state persists on dialog close.
    fn add_audio_groups(&self, page: &gtk::Box, dialog: &gtk::Window) {
        let Some(pool) = self.imp().pool.get() else {
            return;
        };
        let initial = {
            let Ok(conn) = pool.open() else { return };
            get_audio_state(&conn).unwrap_or_default()
        };
        let state = Rc::new(RefCell::new(initial));

        // "DSP changed → push the whole DspState to the engine" (a structural `af`
        // rebuild, gap-acceptable; DSP has no per-slider live path like the EQ).
        let apply_dsp: Rc<dyn Fn()> = {
            let weak = self.downgrade();
            let state = state.clone();
            Rc::new(move || {
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.set_dsp(state.borrow().dsp);
                }
            })
        };

        // --- ReplayGain ---
        let rg_group = rows::group(
            Some("ReplayGain"),
            Some(
                "Volume normalization for music (podcasts and audiobooks carry no ReplayGain); \
                 applies to the next queue.",
            ),
        );

        let (rg_mode_row, rg_mode) =
            rows::combo_row("Mode", None, &sound::option_labels(&sound::RG_MODES));
        rg_mode.set_selected(sound::option_index(
            &sound::RG_MODES,
            &state.borrow().replaygain_mode,
        ));
        {
            let state = state.clone();
            rg_mode.connect_selected_notify(move |row| {
                state.borrow_mut().replaygain_mode =
                    sound::option_value(&sound::RG_MODES, row.selected()).to_string();
            });
        }

        let (rg_preamp_row, rg_preamp) = rows::spin_row("Preamp (dB)", None, -15.0, 15.0, 0.5);
        rg_preamp.set_digits(1);
        rg_preamp.set_value(state.borrow().replaygain_preamp);
        {
            let state = state.clone();
            rg_preamp.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().replaygain_preamp = a.value();
            });
        }

        let (rg_clip_row, rg_clip) = rows::switch_row(
            "Prevent clipping",
            Some("Cap the gain at 0 dB (no peak data)"),
        );
        rg_clip.set_active(state.borrow().replaygain_clip);
        {
            let state = state.clone();
            rg_clip.connect_active_notify(move |row| {
                state.borrow_mut().replaygain_clip = row.is_active();
            });
        }

        for row in [&rg_mode_row, &rg_preamp_row, &rg_clip_row] {
            rg_group.add(row);
        }

        // --- Dynamics (DSP modules) ---
        let dsp_group = rows::group(
            Some("Dynamics"),
            Some(
                "Compressor, brick-wall limiter, and volume leveler. Applies to everything you \
                 play; Smart Speed and Voice Boost live in each show's and book's settings.",
            ),
        );

        // Compressor.
        let comp = rows::expander("Compressor", None);
        let (comp_threshold_row, comp_threshold) =
            rows::spin_row("Threshold (dB)", None, -60.0, 0.0, 1.0);
        comp_threshold.set_value(state.borrow().dsp.comp.settings.threshold_db);
        let (comp_ratio_row, comp_ratio) = rows::spin_row("Ratio (N:1)", None, 1.0, 20.0, 0.5);
        comp_ratio.set_digits(1);
        comp_ratio.set_value(state.borrow().dsp.comp.settings.ratio);
        let (comp_attack_row, comp_attack) = rows::spin_row("Attack (ms)", None, 1.0, 200.0, 1.0);
        comp_attack.set_value(state.borrow().dsp.comp.settings.attack_ms);
        let (comp_release_row, comp_release) =
            rows::spin_row("Release (ms)", None, 10.0, 2000.0, 10.0);
        comp_release.set_value(state.borrow().dsp.comp.settings.release_ms);
        comp.add_row(&comp_threshold_row);
        comp.add_row(&comp_ratio_row);
        comp.add_row(&comp_attack_row);
        comp.add_row(&comp_release_row);
        comp.switch.set_active(state.borrow().dsp.comp.enabled);
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            comp.switch.connect_active_notify(move |s| {
                state.borrow_mut().dsp.comp.enabled = s.is_active();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            comp_threshold.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().dsp.comp.settings.threshold_db = a.value();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            comp_ratio.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().dsp.comp.settings.ratio = a.value();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            comp_attack.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().dsp.comp.settings.attack_ms = a.value();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            comp_release.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().dsp.comp.settings.release_ms = a.value();
                apply();
            });
        }

        // Limiter.
        let limiter = rows::expander(
            "Limiter",
            Some("A transparent peak catcher / ReplayGain clip net"),
        );
        let (limiter_ceiling_row, limiter_ceiling) =
            rows::spin_row("Ceiling (dB)", None, -30.0, 0.0, 0.5);
        limiter_ceiling.set_digits(1);
        limiter_ceiling.set_value(state.borrow().dsp.limiter.settings.ceiling_db);
        limiter.add_row(&limiter_ceiling_row);
        limiter
            .switch
            .set_active(state.borrow().dsp.limiter.enabled);
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            limiter.switch.connect_active_notify(move |s| {
                state.borrow_mut().dsp.limiter.enabled = s.is_active();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            limiter_ceiling
                .adjustment()
                .connect_value_changed(move |a| {
                    state.borrow_mut().dsp.limiter.settings.ceiling_db = a.value();
                    apply();
                });
        }

        // Leveler.
        let leveler = rows::expander("Leveler", None);
        let (leveler_target_row, leveler_target) =
            rows::spin_row("Target peak", None, 0.0, 1.0, 0.05);
        leveler_target.set_digits(2);
        leveler_target.set_value(state.borrow().dsp.leveler.settings.target_peak);
        let (leveler_gauss_row, leveler_gauss) =
            rows::spin_row("Window size", None, 3.0, 301.0, 2.0);
        leveler_gauss.set_value(state.borrow().dsp.leveler.settings.gausssize as f64);
        leveler.add_row(&leveler_target_row);
        leveler.add_row(&leveler_gauss_row);
        leveler
            .switch
            .set_active(state.borrow().dsp.leveler.enabled);
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            leveler.switch.connect_active_notify(move |s| {
                state.borrow_mut().dsp.leveler.enabled = s.is_active();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            leveler_target.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().dsp.leveler.settings.target_peak = a.value();
                apply();
            });
        }
        {
            let state = state.clone();
            let apply = apply_dsp.clone();
            leveler_gauss.adjustment().connect_value_changed(move |a| {
                state.borrow_mut().dsp.leveler.settings.gausssize = a.value() as u32;
                apply();
            });
        }

        dsp_group.add(&comp.row);
        dsp_group.add(&limiter.row);
        dsp_group.add(&leveler.row);

        // --- Output ---
        let out_group = rows::group(Some("Output"), None);

        let (backend_row, backend) =
            rows::combo_row("Backend", None, &sound::option_labels(&sound::BACKENDS));
        backend.set_selected(sound::option_index(
            &sound::BACKENDS,
            &state.borrow().output_backend,
        ));
        {
            let state = state.clone();
            let weak = self.downgrade();
            backend.connect_selected_notify(move |row| {
                let val = sound::option_value(&sound::BACKENDS, row.selected()).to_string();
                state.borrow_mut().output_backend = val.clone();
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.set_output_backend(val);
                }
            });
        }
        out_group.add(&backend_row);

        // Device: a second, write-through surface for the header picker (Phase
        // 4c-ii). Listed from the engine's queried device list; skipped if the
        // engine is unavailable.
        if let Some(player) = self.imp().player.get() {
            let snap = player.snapshot();
            if !snap.audio_devices.is_empty() {
                let names: Vec<String> =
                    snap.audio_devices.iter().map(|d| d.name.clone()).collect();
                let labels: Vec<String> = snap
                    .audio_devices
                    .iter()
                    .map(|d| {
                        if d.description.is_empty() {
                            d.name.clone()
                        } else {
                            d.description.clone()
                        }
                    })
                    .collect();
                let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                let selected = snap
                    .audio_device
                    .as_deref()
                    .and_then(|c| names.iter().position(|n| n == c))
                    .unwrap_or(0) as u32;
                let (device_row, device) = rows::combo_row("Device", None, &label_refs);
                device.set_selected(selected);
                let weak = self.downgrade();
                device.connect_selected_notify(move |row| {
                    if let Some(name) = names.get(row.selected() as usize)
                        && let Some(win) = weak.upgrade()
                        && let Some(player) = win.imp().player.get()
                    {
                        player.set_audio_device(name.clone());
                    }
                });
                out_group.add(&device_row);
            }
        }

        let (resampler_row, resampler) =
            rows::combo_row("Resampler", None, &sound::option_labels(&sound::RESAMPLERS));
        resampler.set_selected(sound::option_index(
            &sound::RESAMPLERS,
            state.borrow().resampler.as_str(),
        ));
        {
            let state = state.clone();
            let weak = self.downgrade();
            resampler.connect_selected_notify(move |row| {
                let q: ResamplerQuality = sound::option_value(&sound::RESAMPLERS, row.selected())
                    .parse()
                    .unwrap_or_default();
                state.borrow_mut().resampler = q;
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.set_resampler_quality(q);
                }
            });
        }
        out_group.add(&resampler_row);

        let (gapless_row, gapless) = rows::switch_row("Gapless playback", None);
        gapless.set_active(state.borrow().gapless);
        {
            let state = state.clone();
            gapless.connect_active_notify(move |row| {
                state.borrow_mut().gapless = row.is_active();
            });
        }
        out_group.add(&gapless_row);

        // --- Spoken word (Smart Speed level) ---
        let ss_group = rows::group(
            Some("Spoken word"),
            Some(
                "How aggressively Smart Speed trims dead air. Turn Smart Speed on per \
                 show or per book; this sets how hard it cuts (applies live).",
            ),
        );
        let (ss_level_row, ss_level) = rows::combo_row(
            "Smart Speed level",
            None,
            &sound::option_labels(&sound::SMART_SPEED_LEVELS),
        );
        ss_level.set_selected(sound::option_index(
            &sound::SMART_SPEED_LEVELS,
            &state.borrow().smart_speed_level,
        ));
        {
            let state = state.clone();
            let weak = self.downgrade();
            ss_level.connect_selected_notify(move |row| {
                let value = sound::option_value(&sound::SMART_SPEED_LEVELS, row.selected());
                state.borrow_mut().smart_speed_level = value.to_string();
                // Apply live to the current episode / book (persisted on close).
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.set_smart_speed_level(
                        conservatory_core::player::SmartSpeedLevel::from_db(value),
                    );
                }
            });
        }
        ss_group.add(&ss_level_row);

        page.append(rg_group.widget());
        page.append(dsp_group.widget());
        page.append(ss_group.widget());
        page.append(out_group.widget());

        // Persist the whole audio config on close (live changes applied above are
        // saved here, the EQ slider precedent).
        {
            let weak = self.downgrade();
            let state = state.clone();
            dialog.connect_close_request(move |_| {
                if let Some(win) = weak.upgrade()
                    && let (Some(worker), Some(rt)) =
                        (win.imp().worker.get(), win.imp().runtime.get())
                {
                    log_worker_err(rt.block_on(worker.set_audio_state(state.borrow().clone())));
                }
                glib::Propagation::Proceed
            });
        }
    }

    /// Load a named preset into the sliders + the engine (Phase 5.5b-ii).
    fn load_eq_preset(&self, name: &str, sliders: &[gtk::Scale], suppress: &Rc<Cell<bool>>) {
        let Some(pool) = self.imp().pool.get() else {
            return;
        };
        let bands = {
            let Ok(conn) = pool.open() else { return };
            match get_eq_preset(&conn, name) {
                Ok(Some(b)) => b,
                _ => return,
            }
        };
        suppress.set(true);
        for (s, g) in sliders.iter().zip(bands.iter()) {
            s.set_value(*g);
        }
        suppress.set(false);
        self.persist_and_apply_eq(bands, Some(name.to_string()));
    }

    /// Prompt for a name and save the current sliders as a preset (Phase 5.5b-ii).
    fn prompt_save_eq_preset(
        &self,
        sliders: &[gtk::Scale],
        anchor: &gtk::Button,
        on_saved: impl Fn(&Self, &str) + 'static,
    ) {
        let bands = read_slider_bands(sliders);
        let entry = gtk::Entry::builder()
            .placeholder_text("Preset name")
            .build();
        entry.set_activates_default(true);
        let dialog = Alert::new(Some("Save EQ preset"), None);
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("save", "Save");
        dialog.set_response_appearance("save", Appearance::Suggested);
        dialog.set_default_response(Some("save"));
        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "save" {
                return;
            }
            let name = entry.text().trim().to_string();
            if name.is_empty() {
                return;
            }
            if let Some(win) = weak.upgrade()
                && let (Some(worker), Some(rt)) = (win.imp().worker.get(), win.imp().runtime.get())
            {
                let result = rt.block_on(worker.save_eq_preset(name.clone(), bands));
                let saved = result.is_ok();
                log_worker_err(result);
                if saved {
                    on_saved(&win, &name);
                    win.persist_and_apply_eq(bands, Some(name));
                }
            }
        });
        dialog.present(Some(anchor));
    }

    fn eq_presets(&self) -> Vec<conservatory_core::db::EqPreset> {
        self.imp()
            .pool
            .get()
            .and_then(|pool| pool.open().ok())
            .and_then(|conn| list_eq_presets(&conn).ok())
            .unwrap_or_default()
    }

    /// Delete a named preset (Phase 5.5b-ii); `Flat` is protected.
    fn delete_eq_preset(&self, name: &str) -> bool {
        if name != "Flat"
            && let (Some(worker), Some(rt)) = (self.imp().worker.get(), self.imp().runtime.get())
        {
            let result = rt.block_on(worker.delete_eq_preset(name.to_string()));
            let deleted = result.is_ok();
            log_worker_err(result);
            return deleted;
        }
        false
    }

    /// Persist the active EQ state through the worker (Phase 5.5b-ii).
    fn persist_eq(&self, bands: [f64; EQ_CENTRES.len()], preset: Option<String>) {
        if let (Some(worker), Some(rt)) = (self.imp().worker.get(), self.imp().runtime.get()) {
            log_worker_err(rt.block_on(worker.set_eq_state(EqState { bands, preset })));
        }
    }

    /// Persist the EQ state *and* push it to the engine (Phase 5.5b-ii): the
    /// preset-load / reset path, where the whole band set changes at once.
    fn persist_and_apply_eq(&self, bands: [f64; EQ_CENTRES.len()], preset: Option<String>) {
        if let Some(player) = self.imp().player.get() {
            player.set_eq(EqState {
                bands,
                preset: preset.clone(),
            });
        }
        self.persist_eq(bands, preset);
    }

    /// The output-device picker (Phase 4c-ii, spec §6.5): a header menu built
    /// fresh on each open from the engine snapshot's device list; selecting a row
    /// switches the mpv output and closes.
    pub(super) fn build_output_menu_button(&self) -> gtk::MenuButton {
        let button = gtk::MenuButton::new();
        button.set_icon_name("audio-speakers-symbolic");
        button.set_tooltip_text(Some("Output device"));

        let weak = self.downgrade();
        button.set_create_popup_func(move |button| {
            let popover = gtk::Popover::new();
            let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
            list.set_margin_top(4);
            list.set_margin_bottom(4);

            if let Some(win) = weak.upgrade()
                && let Some(player) = win.imp().player.get()
            {
                let snap = player.snapshot();
                let current = snap.audio_device.as_deref();
                for dev in snap.audio_devices.iter() {
                    let selected = current == Some(dev.name.as_str())
                        || (current.is_none() && dev.name == "auto");
                    let row = gtk::Button::new();
                    row.add_css_class("flat");
                    let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                    let check = gtk::Image::from_icon_name("object-select-symbolic");
                    check.set_visible(selected);
                    let label = gtk::Label::new(Some(if dev.description.is_empty() {
                        &dev.name
                    } else {
                        &dev.description
                    }));
                    label.set_xalign(0.0);
                    label.set_hexpand(true);
                    row_box.append(&check);
                    row_box.append(&label);
                    row.set_child(Some(&row_box));

                    let name = dev.name.clone();
                    let win_weak = win.downgrade();
                    let pop_weak = popover.downgrade();
                    row.connect_clicked(move |_| {
                        if let Some(win) = win_weak.upgrade()
                            && let Some(player) = win.imp().player.get()
                        {
                            player.set_audio_device(name.clone());
                        }
                        if let Some(pop) = pop_weak.upgrade() {
                            pop.popdown();
                        }
                    });
                    list.append(&row);
                }
            }

            let scroller = gtk::ScrolledWindow::builder()
                .propagate_natural_height(true)
                .max_content_height(360)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&list)
                .build();
            popover.set_child(Some(&scroller));
            button.set_popover(Some(&popover));
        });

        button
    }
}

/// A short EQ band-centre label (`16000` → `16k`, `500` → `500`).
fn fmt_centre(centre: u32) -> String {
    if centre >= 1000 {
        format!("{}k", centre / 1000)
    } else {
        centre.to_string()
    }
}

/// Read the current band gains off the EQ sliders into the fixed band array.
fn read_slider_bands(sliders: &[gtk::Scale]) -> [f64; EQ_CENTRES.len()] {
    let mut bands = [0.0; EQ_CENTRES.len()];
    for (slot, s) in bands.iter_mut().zip(sliders.iter()) {
        *slot = s.value();
    }
    bands
}
