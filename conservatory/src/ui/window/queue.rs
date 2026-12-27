//! The queue drawer: selection, reordering, menu, and window keys.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use conservatory_core::db::{get_tracks, load_queue_display};

use super::ConservatoryWindow;
use crate::playqueue::build_play_queue;
use crate::ui::log_worker_err;
use crate::ui::objects::TrackRow;

/// The queue-drawer keyboard actions (spec §3.1: every gesture has a key).
#[derive(Clone, Copy)]
enum QueueKey {
    MoveUp,
    MoveDown,
    Remove,
    Clear,
}

impl ConservatoryWindow {
    /// Re-read the queue from the DB and repopulate the drawer (the playing-row
    /// highlight comes from the shared `queue_current` the factory reads).
    pub(super) fn reload_queue_panel(&self) {
        let imp = self.imp();
        let (Some(pool), Some(panel)) = (imp.pool.get(), imp.queue_panel.get()) else {
            return;
        };
        let rows = pool
            .open()
            .ok()
            .and_then(|conn| load_queue_display(&conn).ok())
            .unwrap_or_default();
        panel.set_rows(&rows);
    }

    pub(super) fn toggle_queue(&self) {
        if let Some(panel) = self.imp().queue_panel.get() {
            panel.toggle();
            if panel.revealer.reveals_child() {
                self.reload_queue_panel();
            }
        }
    }

    /// `Ctrl+Enter`: append the selected browse rows to the queue (DB tail +
    /// live engine tail), without disrupting playback.
    pub(super) fn queue_append_selection(&self) {
        let imp = self.imp();
        let (Some(pool), Some(leaf), Some(player), Some(root), Some(rt), Some(worker)) = (
            imp.pool.get(),
            imp.leaf.get(),
            imp.player.get(),
            imp.library_root.get(),
            imp.runtime.get(),
            imp.worker.get(),
        ) else {
            return;
        };

        let model = &leaf.selection;
        let n = model.n_items();
        let mut ordered_ids = Vec::new();
        let mut labels = Vec::new();
        for i in 0..n {
            if model.is_selected(i)
                && let Some(row) = model.item(i).and_then(|o| o.downcast::<TrackRow>().ok())
            {
                let brief = row.brief();
                ordered_ids.push(brief.id);
                labels.push((brief.id, (brief.title, brief.artist.unwrap_or_default())));
            }
        }
        if ordered_ids.is_empty() {
            return;
        }

        let Ok(conn) = pool.open() else { return };
        let tracks = get_tracks(&conn, &ordered_ids).unwrap_or_default();
        drop(conn);
        let (items, _start) =
            build_play_queue(&ordered_ids, 0, &tracks, root, &self.playback_config());
        if items.is_empty() {
            return;
        }

        let queue_ids: Vec<i64> = items.iter().map(|i| i.track_id).collect();
        log_worker_err(rt.block_on(worker.enqueue_tracks(queue_ids)));
        {
            let mut map = imp.now_labels.borrow_mut();
            for (id, lbl) in labels {
                map.insert(id, lbl);
            }
        }
        player.append(items);
        self.reload_queue_panel();
    }

    /// Play Next (Phase 16a): insert the selection just after the current item
    /// (or at the tail when nothing is playing). The DB queue and the live engine
    /// queue are inserted at the same index so they stay in lock-step (spec §4.3).
    pub(super) fn play_next_selection(&self) {
        let imp = self.imp();
        let (Some(pool), Some(leaf), Some(player), Some(root), Some(rt), Some(worker)) = (
            imp.pool.get(),
            imp.leaf.get(),
            imp.player.get(),
            imp.library_root.get(),
            imp.runtime.get(),
            imp.worker.get(),
        ) else {
            return;
        };

        let model = &leaf.selection;
        let n = model.n_items();
        let mut ordered_ids = Vec::new();
        let mut labels = Vec::new();
        for i in 0..n {
            if model.is_selected(i)
                && let Some(row) = model.item(i).and_then(|o| o.downcast::<TrackRow>().ok())
            {
                let brief = row.brief();
                ordered_ids.push(brief.id);
                labels.push((brief.id, (brief.title, brief.artist.unwrap_or_default())));
            }
        }
        if ordered_ids.is_empty() {
            return;
        }

        let Ok(conn) = pool.open() else { return };
        let tracks = get_tracks(&conn, &ordered_ids).unwrap_or_default();
        drop(conn);
        let (items, _start) =
            build_play_queue(&ordered_ids, 0, &tracks, root, &self.playback_config());
        if items.is_empty() {
            return;
        }

        let snap = player.snapshot();
        let at = match snap.current_index {
            Some(i) => i + 1,
            None => snap.queue_len,
        };

        let queue_ids: Vec<i64> = items.iter().map(|i| i.track_id).collect();
        log_worker_err(rt.block_on(worker.insert_queue_tracks_at(at as i64, queue_ids)));
        {
            let mut map = imp.now_labels.borrow_mut();
            for (id, lbl) in labels {
                map.insert(id, lbl);
            }
        }
        player.insert_items(at, items);
        self.reload_queue_panel();
    }

    /// Keep the drawer's playing-row highlight in step with the engine: when the
    /// current index changes, update the shared cell and (if the drawer is open)
    /// repopulate so the factory restyles.
    pub(super) fn refresh_queue_highlight(&self) {
        let imp = self.imp();
        let (Some(player), Some(cur)) = (imp.player.get(), imp.queue_current.get()) else {
            return;
        };
        let snap = player.snapshot();
        let want = if snap.ended {
            None
        } else {
            snap.current_index.map(|i| i as i64)
        };
        if cur.get() != want {
            cur.set(want);
            if let Some(panel) = imp.queue_panel.get()
                && panel.revealer.reveals_child()
            {
                self.reload_queue_panel();
            }
        }
    }

    /// A drag-and-drop reorder finished: apply `(from, to)` to both the DB queue
    /// and the live engine queue (identical, so positions stay aligned), then
    /// repopulate.
    pub(super) fn on_queue_reorder(&self, from: usize, to: usize) {
        let imp = self.imp();
        if let (Some(rt), Some(worker), Some(player)) =
            (imp.runtime.get(), imp.worker.get(), imp.player.get())
        {
            log_worker_err(rt.block_on(worker.reorder_queue(from as i64, to as i64)));
            player.move_item(from, to);
            // The highlight follows on the next snapshot poll (the engine's
            // current_index shifts in lock-step with the DB positions).
        }
        self.reload_queue_panel();
    }

    /// Remove the selected queue row from the DB and the engine.
    fn queue_remove_selected(&self) {
        let imp = self.imp();
        let (Some(rt), Some(worker), Some(player), Some(panel)) = (
            imp.runtime.get(),
            imp.worker.get(),
            imp.player.get(),
            imp.queue_panel.get(),
        ) else {
            return;
        };
        let sel = panel.selection.selected();
        if sel == gtk::INVALID_LIST_POSITION {
            return;
        }
        log_worker_err(rt.block_on(worker.remove_queue_item(sel as i64)));
        player.remove_item(sel as usize);
        self.reload_queue_panel();
    }

    /// Move the selected queue row by `delta` (the `Alt+↑/↓` reorder).
    fn queue_move_selected(&self, delta: i32) {
        let panel = match self.imp().queue_panel.get() {
            Some(p) => p,
            None => return,
        };
        let sel = panel.selection.selected();
        let len = panel.store.n_items();
        if sel == gtk::INVALID_LIST_POSITION || len == 0 {
            return;
        }
        let to = (sel as i32 + delta).clamp(0, len as i32 - 1) as u32;
        if to != sel {
            self.on_queue_reorder(sel as usize, to as usize);
            panel.selection.set_selected(to);
        }
    }

    /// Clear the queue (DB + engine) and stop playback.
    fn queue_clear(&self) {
        let imp = self.imp();
        if let (Some(rt), Some(worker), Some(player)) =
            (imp.runtime.get(), imp.worker.get(), imp.player.get())
        {
            log_worker_err(rt.block_on(worker.clear_queue()));
            player.clear_queue();
            if let Some(cur) = imp.queue_current.get() {
                cur.set(None);
            }
        }
        self.reload_queue_panel();
    }

    /// Install the queue-drawer right-click menu (Phase 16a): Remove from Queue /
    /// Clear Queue, reusing the keyboard-op methods (which read the selection). The
    /// popover is parented to the single, stable queue `ListView`.
    pub(super) fn install_queue_context_menu(&self, list: &gtk::ListView) {
        let imp = self.imp();

        let remove = gio::SimpleAction::new("queue-remove", None);
        let weak = self.downgrade();
        remove.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.queue_remove_selected();
            }
        });
        self.add_action(&remove);

        let clear = gio::SimpleAction::new("queue-clear", None);
        let weak = self.downgrade();
        clear.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.queue_clear();
            }
        });
        self.add_action(&clear);

        let menu = gio::Menu::new();
        menu.append(Some("Remove from Queue"), Some("win.queue-remove"));
        let danger = gio::Menu::new();
        danger.append(Some("Clear Queue"), Some("win.queue-clear"));
        menu.append_section(None, &danger);

        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(list);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        let _ = imp.queue_menu.set(popover);
    }

    /// Pop the queue context menu at the pointer (Phase 16a). Right-clicking a row
    /// selects it (the reused verbs act on the selection).
    pub(super) fn show_queue_context_menu(&self, pos: u32, x: f64, y: f64, cell: gtk::Widget) {
        let imp = self.imp();
        let (Some(panel), Some(popover)) = (imp.queue_panel.get(), imp.queue_menu.get()) else {
            return;
        };
        panel.selection.set_selected(pos);
        let (cx, cy) = cell
            .compute_point(&panel.list, &gtk::graphene::Point::new(x as f32, y as f32))
            .map(|p| (p.x() as i32, p.y() as i32))
            .unwrap_or((x as i32, y as i32));
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(cx, cy, 1, 1)));
        popover.popup();
    }

    /// Wire the queue keyboard shortcuts: `Ctrl+U` toggles the drawer (global);
    /// `Alt+↑/↓` reorder, `Delete` removes, `Ctrl+Shift+C` clears (on the list).
    pub(super) fn install_queue_keys(&self, list: &gtk::ListView) {
        let global = gtk::ShortcutController::new();
        global.set_scope(gtk::ShortcutScope::Global);
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>u"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.toggle_queue();
                }
                glib::Propagation::Stop
            })),
        ));
        // Escape walks stage 3 back down to stage 2. Deliberately Proceed when
        // the page is not up: Escape belongs to dialogs, the search entry and
        // the queue everywhere else, and a global handler that swallowed it
        // would break all of them to serve one surface.
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape"),
            Some(gtk::CallbackAction::new(move |_, _| {
                let Some(win) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if !win.now_playing_full_is_open() {
                    return glib::Propagation::Proceed;
                }
                win.close_now_playing_full();
                glib::Propagation::Stop
            })),
        ));
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>i"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.toggle_now_playing();
                }
                glib::Propagation::Stop
            })),
        ));
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>comma"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.open_preferences();
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+P toggles the track properties inspector (Phase 11a).
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>p"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.toggle_inspector();
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+M toggles stop-after-current; Ctrl+J jumps to the playing track
        // (Phase 11d). Both also live in the header primary menu.
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>m"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.toggle_stop_after_current();
                }
                glib::Propagation::Stop
            })),
        ));
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>j"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.jump_to_current();
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+R cycles the repeat mode Off → All → One (Phase 17a).
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>r"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.cycle_repeat();
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+K toggles shuffle (Phase 17b).
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>k"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.toggle_shuffle();
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+Shift+→/← skip to the next / previous chapter of the current item
        // (Phase 6c-iii-b); a no-op when it has no chapters.
        for (trigger, dir) in [
            ("<Control><Shift>Right", 1_i32),
            ("<Control><Shift>Left", -1_i32),
        ] {
            let weak = self.downgrade();
            global.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade()
                        && let Some(player) = win.imp().player.get()
                    {
                        player.skip_chapter(dir);
                    }
                    glib::Propagation::Stop
                })),
            ));
        }
        // Playback / navigation keys (Phase 13e-ii). Ctrl-modified so they do not
        // collide with list navigation or type-ahead; Space (play/pause) is the
        // separate capture controller below because it must beat list selection.
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>Right"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.next();
                }
                glib::Propagation::Stop
            })),
        ));
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>Left"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    player.previous();
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+Up / Ctrl+Down nudge the volume by 5 (clamped 0..=100); a manual
        // change also clears any active mute.
        for (trigger, delta) in [("<Control>Up", 5_i64), ("<Control>Down", -5_i64)] {
            let weak = self.downgrade();
            global.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade()
                        && let Some(player) = win.imp().player.get()
                    {
                        let vol = (player.snapshot().volume + delta).clamp(0, 100);
                        player.set_volume(vol);
                        win.imp().pre_mute_volume.set(None);
                    }
                    glib::Propagation::Stop
                })),
            ));
        }
        // Ctrl+0 toggles mute, remembering the level to restore.
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>0"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade()
                    && let Some(player) = win.imp().player.get()
                {
                    if let Some(prev) = win.imp().pre_mute_volume.take() {
                        player.set_volume(prev);
                    } else {
                        win.imp()
                            .pre_mute_volume
                            .set(Some(player.snapshot().volume));
                        player.set_volume(0);
                    }
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+L clears the filter bar (its coalescer re-runs the query).
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>l"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade()
                    && let Some(entry) = win.imp().filter_entry.get()
                {
                    entry.set_text("");
                }
                glib::Propagation::Stop
            })),
        ));
        // Ctrl+Q quits.
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>q"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    match win.application() {
                        Some(app) => app.quit(),
                        None => win.close(),
                    }
                }
                glib::Propagation::Stop
            })),
        ));
        // F1 opens the keyboard-shortcuts reference (Phase 13e-iii).
        let weak = self.downgrade();
        global.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("F1"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.show_shortcuts_window();
                }
                glib::Propagation::Stop
            })),
        ));
        self.add_controller(global);

        // `S` pops the Now-bar sleep-timer menu (Phase 6c-iii-d). A window-local
        // (non-global) controller so the bare letter does not fire while the filter
        // SearchEntry has focus: the entry consumes the keypress first.
        let sleep_keys = gtk::ShortcutController::new();
        let weak = self.downgrade();
        sleep_keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("s"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(win) = weak.upgrade()
                    && let Some(now) = win.imp().now_bar.get()
                    && now.sleep_btn.is_visible()
                {
                    now.sleep_btn.popup();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            })),
        ));
        self.add_controller(sleep_keys);

        // Space toggles play/pause everywhere except a text entry (Phase 13e-ii,
        // the foobar2000 rule). A capture-phase key controller so it intercepts
        // Space before a focused list consumes it for selection-toggle; it yields
        // to editables by checking the focused widget and proceeding when it is a
        // `gtk::Text` (the inner widget of every entry).
        let space = gtk::EventControllerKey::new();
        space.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = self.downgrade();
        space.connect_key_pressed(move |_, keyval, _, state| {
            if keyval != gtk::gdk::Key::space
                || state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                return glib::Propagation::Proceed;
            }
            let Some(win) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if gtk::prelude::GtkWindowExt::focus(&win).is_some_and(|w| w.is::<gtk::Text>()) {
                return glib::Propagation::Proceed;
            }
            if let Some(player) = win.imp().player.get() {
                player.toggle_pause();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.add_controller(space);

        let local = gtk::ShortcutController::new();
        for (trigger, action) in [
            ("<Alt>Up", QueueKey::MoveUp),
            ("<Alt>Down", QueueKey::MoveDown),
            ("Delete", QueueKey::Remove),
            ("<Control><Shift>c", QueueKey::Clear),
        ] {
            let weak = self.downgrade();
            local.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade() {
                        match action {
                            QueueKey::MoveUp => win.queue_move_selected(-1),
                            QueueKey::MoveDown => win.queue_move_selected(1),
                            QueueKey::Remove => win.queue_remove_selected(),
                            QueueKey::Clear => win.queue_clear(),
                        }
                    }
                    glib::Propagation::Stop
                })),
            ));
        }
        list.add_controller(local);
    }
}
