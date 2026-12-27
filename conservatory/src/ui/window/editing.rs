//! Edits to tracks and their files: import by drop, ratings, bulk edit, moves, and tag write-back.

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk4 as gtk;

use conservatory_core::db::{MediaKind, get_album, get_artist, track_render_rows, writeback_rows};
use conservatory_core::mover::{MoveKind, MoveMode, MoveOp, organize_ops};
use conservatory_core::{
    Assignment, TagWrite, any_path_affecting, build_album_edit, build_track_edit, common_value,
    genres_assignment, mover, parse_assignment, rescan, write_track_tags,
};
use vir_gtk::widgets::{Alert, Appearance};

use super::ConservatoryWindow;
use crate::ui::fields::collect_assignments;
use crate::ui::log_worker_err;
use crate::ui::objects::TrackRow;

impl ConservatoryWindow {
    /// 19b-i: drag-drop file import. Dropping audio files or folders
    /// anywhere on the window imports them through the same
    /// `import_folder` pipeline the CLI uses, honoring the configured
    /// copy/move mode (Preferences → Library → Import mode). A drop is
    /// only meaningful with an open library; otherwise it toasts.
    pub(super) fn install_file_drop(&self) {
        let drop = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        let win = self.downgrade();
        drop.connect_drop(move |_, value, _x, _y| {
            let Some(win) = win.upgrade() else {
                return false;
            };
            let Ok(list) = value.get::<gtk::gdk::FileList>() else {
                return false;
            };
            let paths: Vec<std::path::PathBuf> =
                list.files().iter().filter_map(|f| f.path()).collect();
            if paths.is_empty() {
                return false;
            }
            win.import_dropped_paths(paths);
            true
        });
        self.add_controller(drop);
    }

    /// Run the dropped paths through the import pipeline off the GTK
    /// thread (the OPML-import bridge idiom: `rt.spawn` for the work,
    /// `glib::spawn_future_local` to land the report back in a toast +
    /// `populate_initial`). Sources are imported sequentially so their
    /// conflict checks see each other's rows.
    fn import_dropped_paths(&self, paths: Vec<std::path::PathBuf>) {
        let imp = self.imp();
        let (Some(rt), Some(worker), Some(pool), Some(root)) = (
            imp.runtime.get(),
            imp.worker.get().cloned(),
            imp.pool.get().cloned(),
            imp.library_root.get().cloned(),
        ) else {
            self.toast("Open a library before dropping files to import");
            return;
        };
        let mode = conservatory_core::config::load_default()
            .unwrap_or_default()
            .library
            .import_mode
            .to_move_mode();
        let opts = conservatory_core::import::ImportOptions {
            library_root: root,
            mode,
        };
        self.toast(&format!(
            "Importing {} dropped item(s)\u{2026}",
            paths.len()
        ));
        let handle = rt.spawn(async move {
            let mut tracks = 0usize;
            let mut skipped = 0usize;
            let mut conflicts = 0usize;
            for path in &paths {
                let report =
                    conservatory_core::import::import_folder(&worker, &pool, path, &opts).await?;
                tracks += report.tracks;
                skipped += report.skipped_unreadable;
                conflicts += report.conflicts.len();
            }
            Ok::<_, conservatory_core::errors::Error>((tracks, skipped, conflicts))
        });
        let win = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win.upgrade() else {
                return;
            };
            match handle.await {
                Ok(Ok((tracks, skipped, conflicts))) => {
                    let mut msg = format!("Imported {tracks} track(s)");
                    if skipped > 0 {
                        msg.push_str(&format!(", {skipped} unreadable skipped"));
                    }
                    if conflicts > 0 {
                        msg.push_str(&format!(", {conflicts} conflict(s) refused"));
                    }
                    win.toast(&msg);
                    win.populate_initial();
                }
                Ok(Err(e)) => win.toast(&format!("Import failed: {e}")),
                Err(e) => win.toast(&format!("Import task failed: {e}")),
            }
        });
    }

    /// Apply a rating (0..=5) across the selection (Phase 16a). Reuses the bulk-edit
    /// path, so it goes through the same worker write; rating is not path-affecting,
    /// so no move is triggered.
    pub(super) fn rate_selection(&self, rating: i32) {
        let ids = self.selected_track_ids();
        if ids.is_empty() {
            return;
        }
        match parse_assignment(&format!("rating={rating}")) {
            Ok(a) => self.apply_bulk_edit(&ids, vec![a]),
            Err(e) => eprintln!("conservatory: rating not applied: {e}"),
        }
    }

    /// Set one row's rating from a click on the star column (Phase 16b): write it
    /// through the worker and repaint just that row via its `rating` property, with
    /// no full reload. (The context-menu / bulk path stays `rate_selection`.)
    pub(super) fn set_row_rating(&self, pos: u32, rating: u8) {
        let imp = self.imp();
        let (Some(leaf), Some(rt), Some(worker)) =
            (imp.leaf.get(), imp.runtime.get(), imp.worker.get())
        else {
            return;
        };
        let Some(row) = leaf.selection.item(pos).and_downcast::<TrackRow>() else {
            return;
        };
        let id = row.brief().id;
        let Ok(a) = parse_assignment(&format!("rating={rating}")) else {
            return;
        };
        let edit = build_track_edit(&[a]);
        log_worker_err(rt.block_on(worker.update_track(id, edit)));
        row.update_rating(rating);
        // Keep the inspector's Rating field in step if it is showing this row.
        self.refresh_inspector();
    }

    /// Confirm and remove the selection from the library (Phase 16a). Destructive
    /// (drops the DB rows), but the files stay on disk and it is re-importable, so
    /// the confirm defaults to Cancel rather than blocking hard.
    pub(super) fn prompt_remove_from_library(&self) {
        let ids = self.selected_track_ids();
        if ids.is_empty() {
            return;
        }
        let body = format!(
            "Remove {} track(s) from the library? The files stay on disk, so you can re-import them.",
            ids.len()
        );
        let dialog = Alert::new(Some("Remove from library?"), Some(&body));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("remove", "Remove");
        dialog.set_response_appearance("remove", Appearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp == "remove"
                && let Some(win) = weak.upgrade()
            {
                win.remove_from_library(&ids);
            }
        });
        dialog.present(Some(self));
    }

    /// Delete the given tracks from the library through the worker, then refresh.
    /// The queue rows cascade away (`ON DELETE CASCADE`) and the playback cursor
    /// nulls (`ON DELETE SET NULL`). The live engine queue drops the same
    /// entries so it stays in lock-step with the DB queue (the 16a invariant
    /// every index-for-position call relies on); deleting the playing track
    /// advances playback to the next entry. The files themselves stay on disk.
    fn remove_from_library(&self, ids: &[i64]) {
        let imp = self.imp();
        let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
            return;
        };
        // Engine indexes of the doomed queue rows, read before the cascade
        // deletes them out from under us.
        let doomed = imp
            .pool
            .get()
            .map(|pool| {
                crate::playqueue::engine_indexes_where(pool, |r| {
                    r.kind == MediaKind::Track
                        && r.track_id.map(|t| ids.contains(&t)).unwrap_or(false)
                })
            })
            .unwrap_or_default();
        log_worker_err(rt.block_on(worker.delete_tracks(ids.to_vec())));
        if let Some(player) = imp.player.get() {
            crate::playqueue::remove_engine_items(player, &doomed);
        }
        self.toast(&format!("Removed {} track(s) from the library", ids.len()));
        self.populate_initial();
        self.reload_queue_panel();
    }

    /// The value shared across the selection for each bulk-edit field, or `None`
    /// when the tracks differ ("multiple values"), for pre-filling the dialog
    /// (Phase 16c). Best-effort: an unreadable source yields an all-empty common.
    /// Order is irrelevant (the collapse only checks for agreement).
    fn bulk_edit_commons(
        &self,
        ids: &[i64],
    ) -> std::collections::HashMap<&'static str, Option<String>> {
        use std::collections::{HashMap, HashSet};

        let mut out: HashMap<&'static str, Option<String>> = HashMap::new();
        let imp = self.imp();
        let (Some(pool), Some(leaf)) = (imp.pool.get(), imp.leaf.get()) else {
            return out;
        };
        let Ok(conn) = pool.open() else {
            return out;
        };
        let idset: HashSet<i64> = ids.iter().copied().collect();

        // Album-level (album artist, album, year, shelf genre) + track fields from
        // the render rows; the album artist display is resolved once per album.
        let (mut albumartist, mut album, mut year, mut shelfgenre, mut artist, mut title) =
            (vec![], vec![], vec![], vec![], vec![], vec![]);
        let mut aa: HashMap<i64, String> = HashMap::new();
        for r in track_render_rows(&conn)
            .unwrap_or_default()
            .iter()
            .filter(|r| idset.contains(&r.track_id))
        {
            let aa_name = match r.album_id {
                Some(aid) => aa
                    .entry(aid)
                    .or_insert_with(|| {
                        get_album(&conn, aid)
                            .ok()
                            .flatten()
                            .and_then(|al| al.album_artist_id)
                            .and_then(|artist_id| get_artist(&conn, artist_id).ok().flatten())
                            .map(|ar| ar.name)
                            .unwrap_or_default()
                    })
                    .clone(),
                None => String::new(),
            };
            albumartist.push(aa_name);
            album.push(r.album.clone().unwrap_or_default());
            year.push(r.year.map(|y| y.to_string()).unwrap_or_default());
            shelfgenre.push(r.shelf_genre.clone().unwrap_or_default());
            artist.push(r.track_artist.clone().unwrap_or_default());
            title.push(r.title.clone());
        }
        drop(conn);

        // Genres and rating live on the leaf briefs, not the render row.
        let (mut genre, mut rating) = (vec![], vec![]);
        let model = &leaf.selection;
        for i in 0..model.n_items() {
            if model.is_selected(i)
                && let Some(row) = model.item(i).and_then(|o| o.downcast::<TrackRow>().ok())
            {
                let b = row.brief();
                genre.push(b.genres);
                rating.push(b.rating.to_string());
            }
        }

        out.insert("albumartist", common_value(albumartist));
        out.insert("album", common_value(album));
        out.insert("year", common_value(year));
        out.insert("shelfgenre", common_value(shelfgenre));
        out.insert("artist", common_value(artist));
        out.insert("title", common_value(title));
        out.insert("genre", common_value(genre));
        out.insert("rating", common_value(rating));
        out
    }

    /// The bulk-edit dialog (Phase 5a-ii, spec §3.5; Phase 16c checkboxes + mixed
    /// values): a checkbox, label, and entry per field. The entry pre-fills the
    /// value shared across the selection, or reads "multiple values" when they
    /// differ (the foobar/MusicBee affordance). Only ticked fields are written;
    /// editing a field ticks it. Path-affecting edits are confirmed with a move
    /// preview after the values are written.
    pub(super) fn prompt_bulk_edit(&self) {
        self.prompt_bulk_edit_prefilled(None);
    }

    /// The dialog body, optionally pre-filled from a rejected attempt (Phase
    /// 16.5a): after a parse failure the dialog re-presents with the entered
    /// values and tick states intact, so fixing one bad field loses nothing.
    fn prompt_bulk_edit_prefilled(&self, prefill: Option<Vec<(String, bool, String)>>) {
        let ids = self.selected_track_ids();
        if ids.is_empty() {
            return;
        }
        let commons = self.bulk_edit_commons(&ids);
        let prefill: Option<std::collections::HashMap<String, (bool, String)>> = prefill.map(|p| {
            p.into_iter()
                .map(|(key, ticked, value)| (key, (ticked, value)))
                .collect()
        });

        // (field key as `edit::Field::parse` accepts it, display label).
        let fields: [(&str, &str); 8] = [
            ("albumartist", "Album artist"),
            ("album", "Album"),
            ("year", "Year"),
            ("shelfgenre", "Shelf genre"),
            ("artist", "Artist (track)"),
            ("title", "Title"),
            ("genre", "Genres (; separated)"),
            ("rating", "Rating (0-5)"),
        ];
        let grid = gtk::Grid::builder()
            .row_spacing(6)
            .column_spacing(12)
            .build();
        let mut entries: Vec<(String, gtk::CheckButton, gtk::Entry)> = Vec::new();
        for (r, (key, label)) in fields.iter().enumerate() {
            let check = gtk::CheckButton::builder()
                .tooltip_text(
                    "Write this field to every selected track (overwrites differing values)",
                )
                .valign(gtk::Align::Center)
                .build();
            let lbl = gtk::Label::builder().label(*label).xalign(1.0).build();
            let entry = gtk::Entry::builder().hexpand(true).build();
            // Pre-fill the shared value; hint "multiple values" when they differ.
            match commons.get(*key).cloned().flatten() {
                Some(v) if !v.is_empty() => {
                    entry.set_text(&v);
                    entry.set_placeholder_text(Some("unchanged"));
                }
                Some(_) => entry.set_placeholder_text(Some("unchanged")),
                None => entry.set_placeholder_text(Some("multiple values")),
            }
            // A rejected attempt's entered text overrides the shared value.
            let prefilled = prefill.as_ref().and_then(|p| p.get(*key));
            if let Some((_, value)) = prefilled {
                entry.set_text(value);
            }
            // Editing a field ticks its checkbox. Connected after the pre-fill so
            // the initial `set_text` does not tick it.
            let check_edit = check.clone();
            entry.connect_changed(move |_| check_edit.set_active(true));
            // Restore the attempt's tick state (after the changed hook, so an
            // untouched-but-prefilled field stays authoritative either way).
            if let Some((ticked, _)) = prefilled {
                check.set_active(*ticked);
            }
            grid.attach(&check, 0, r as i32, 1, 1);
            grid.attach(&lbl, 1, r as i32, 1, 1);
            grid.attach(&entry, 2, r as i32, 1, 1);
            entries.push(((*key).to_string(), check, entry));
        }

        let dialog = Alert::new(
            Some("Edit metadata"),
            Some(&format!(
                "Apply to {} selected track(s). Tick a field to write it; shared values are \
                 shown, differing ones read \u{201c}multiple values\u{201d}.",
                ids.len()
            )),
        );
        dialog.set_extra_child(Some(&grid));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("apply", "Apply");
        dialog.set_response_appearance("apply", Appearance::Suggested);
        dialog.set_default_response(Some("apply"));
        dialog.set_close_response("cancel");

        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "apply" {
                return;
            }
            let Some(win) = weak.upgrade() else { return };
            let entered: Vec<(String, bool, String)> = entries
                .iter()
                .map(|(key, check, entry)| {
                    (key.clone(), check.is_active(), entry.text().to_string())
                })
                .collect();
            let (assignments, errors) = collect_assignments(&entered);
            if !errors.is_empty() {
                // Reject the whole set rather than apply a partly-valid edit;
                // the error dialog re-presents this one pre-filled (16.5a).
                win.present_bulk_edit_errors(errors, entered);
                return;
            }
            if !assignments.is_empty() {
                win.apply_bulk_edit(&ids, assignments);
            }
        });
        dialog.present(Some(self));
    }

    /// List the parse failures that rejected a bulk edit, then reopen the edit
    /// dialog pre-filled with the attempt so the fix loses nothing (16.5a).
    fn present_bulk_edit_errors(&self, errors: Vec<String>, entered: Vec<(String, bool, String)>) {
        let dialog = Alert::new(Some("Edit not applied"), Some(&errors.join("\n")));
        dialog.add_response("ok", "Fix Values");
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("ok");
        let weak = self.downgrade();
        dialog.connect_response(move |_| {
            if let Some(win) = weak.upgrade() {
                win.prompt_bulk_edit_prefilled(Some(entered.clone()));
            }
        });
        dialog.present(Some(self));
    }

    /// Apply parsed assignments across the selected tracks through the worker,
    /// then handle a path-affecting move and refresh the browse.
    fn apply_bulk_edit(&self, track_ids: &[i64], assignments: Vec<Assignment>) {
        let imp = self.imp();
        let (Some(rt), Some(worker), Some(pool)) =
            (imp.runtime.get(), imp.worker.get(), imp.pool.get())
        else {
            return;
        };

        // Map the selected tracks to their distinct albums (for album-level edits
        // and the scoped move) via the render rows.
        let albums: Vec<i64> = {
            let Ok(conn) = pool.open() else { return };
            let rows = track_render_rows(&conn).unwrap_or_default();
            let idset: std::collections::HashSet<i64> = track_ids.iter().copied().collect();
            let mut albums = Vec::new();
            for r in &rows {
                if idset.contains(&r.track_id)
                    && let Some(a) = r.album_id
                    && !albums.contains(&a)
                {
                    albums.push(a);
                }
            }
            albums
        };

        let track_edit = build_track_edit(&assignments);
        let album_edit = build_album_edit(&assignments);
        let genres = genres_assignment(&assignments);

        // Batched worker calls: one round-trip (and one transaction) per kind,
        // never one per row — a Ctrl+A bulk edit must not freeze the GTK thread.
        if !track_edit.is_empty() {
            log_worker_err(
                rt.block_on(worker.update_tracks(track_ids.to_vec(), track_edit.clone())),
            );
        }
        if let Some(g) = &genres {
            log_worker_err(rt.block_on(worker.set_tracks_genres(track_ids.to_vec(), g.clone())));
        }
        if !album_edit.is_empty() {
            for &aid in &albums {
                log_worker_err(rt.block_on(worker.update_album(aid, album_edit.clone())));
            }
        }

        self.toast(&format!("Updated {} track(s)", track_ids.len()));

        if any_path_affecting(&assignments) {
            match imp.library_root.get() {
                Some(root) => {
                    self.confirm_and_move(&albums, root.clone());
                    return; // the confirm dialog refreshes when it closes
                }
                None => eprintln!(
                    "conservatory: the edit changed the tree layout, but no library root \
                     is set (launch as `conservatory <db> <root>`); files not moved"
                ),
            }
        }
        self.populate_initial();
    }

    /// Preview the move a path-affecting edit implies and, on confirm, run it.
    fn confirm_and_move(&self, albums: &[i64], root: std::path::PathBuf) {
        let imp = self.imp();
        let (Some(pool), Some(rt), Some(worker)) =
            (imp.pool.get(), imp.runtime.get(), imp.worker.get())
        else {
            return;
        };
        // A failed recovery used to be swallowed silently; surface it and stop
        // rather than journal a new move on top of a wedged one (the CLI's
        // `organize --jobs` / `--cancel-job` can inspect and clear it).
        if let Err(e) = rt.block_on(mover::recover(worker, pool)) {
            self.toast(&format!(
                "Move recovery failed, files not moved: {e} (see `conservatory organize --jobs`)"
            ));
            self.populate_initial();
            return;
        }

        let preview = mover::plan(self.build_scoped_ops(albums, &root));
        if preview.ops.is_empty() {
            self.populate_initial();
            return;
        }
        let body = if preview.conflicts.is_empty() {
            format!("{} file(s) will move to match the edit.", preview.ops.len())
        } else {
            format!(
                "{} file(s) will move; {} conflict(s) will be skipped.",
                preview.ops.len(),
                preview.conflicts.len()
            )
        };
        let dialog = Alert::new(Some("Move files?"), Some(&body));
        dialog.add_response("cancel", "Keep in place");
        dialog.add_response("move", "Move");
        dialog.set_response_appearance("move", Appearance::Suggested);
        dialog.set_default_response(Some("move"));
        dialog.set_close_response("cancel");

        let weak = self.downgrade();
        let albums = albums.to_vec();
        dialog.connect_response(move |resp| {
            let Some(win) = weak.upgrade() else { return };
            if resp == "move" {
                // The move runs off-thread; its completion closure refreshes
                // the browse (an immediate populate here would show the
                // pre-move tree and freeze on it).
                win.run_scoped_move(&albums, &root);
            } else {
                win.populate_initial();
            }
        });
        dialog.present(Some(self));
    }

    /// Build the `organize` move ops for the given albums (re-render from the DB).
    fn build_scoped_ops(&self, albums: &[i64], root: &std::path::Path) -> Vec<MoveOp> {
        let imp = self.imp();
        let Some(pool) = imp.pool.get() else {
            return Vec::new();
        };
        let Ok(conn) = pool.open() else {
            return Vec::new();
        };
        let rows = track_render_rows(&conn).unwrap_or_default();
        organize_ops(&rows, root, Some(albums))
    }

    fn run_scoped_move(&self, albums: &[i64], root: &std::path::Path) {
        let imp = self.imp();
        let (Some(rt), Some(worker), Some(pool)) = (
            imp.runtime.get(),
            imp.worker.get().cloned(),
            imp.pool.get().cloned(),
        ) else {
            return;
        };
        // The preview promised conflicts are skipped, not fatal, so feed
        // `apply` only the plan's actionable ops. The plan here is rebuilt
        // fresh from the DB, and `apply`'s own conflict refusal stays as the
        // backstop for anything that appeared since the dialog opened.
        let plan = mover::plan(self.build_scoped_ops(albums, root));
        let skipped = plan.conflicts.len();
        if plan.ops.is_empty() {
            if skipped > 0 {
                self.error_dialog(
                    "Nothing moved",
                    &format!("{skipped} conflict(s); no file could be moved."),
                );
            }
            return;
        }
        let moved = plan.ops.len();
        let created_at = chrono::Utc::now().timestamp();
        let root = root.to_path_buf();
        // Off the GTK thread (the drop-import bridge idiom): a scoped move can
        // run for minutes on a big batch, and a `block_on` here froze the
        // whole window for the duration. Moving files is the headline risk
        // (CLAUDE.md), so failures surface in the completion closure; covers
        // stay best-effort, logged when they fail rather than swallowed.
        let handle = rt.spawn(async move {
            let result = mover::apply(
                &worker,
                &pool,
                MoveKind::Organize,
                MoveMode::Move,
                &root,
                created_at,
                plan.ops,
            )
            .await;
            if result.is_ok()
                && let Err(e) =
                    conservatory_core::covers::resync_album_covers(&worker, &pool, &root).await
            {
                tracing::warn!(error = %e, "album cover resync after move failed");
            }
            result
        });
        let win = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win.upgrade() else {
                return;
            };
            match handle.await {
                Ok(Ok(_job)) => {
                    if skipped > 0 {
                        win.toast(&format!(
                            "Moved {moved} file(s); {skipped} conflict(s) left in place"
                        ));
                    }
                    win.populate_initial();
                }
                Ok(Err(e)) => win.error_dialog("Move failed", &e.to_string()),
                Err(e) => win.error_dialog("Move failed", &format!("move task failed to run: {e}")),
            }
        });
    }

    /// Embed the curated DB metadata into the selected files (Phase 5b-ii, spec
    /// §5.5): an explicit action (not auto-on-edit), behind a confirm.
    pub(super) fn prompt_embed_tags(&self) {
        let ids = self.selected_track_ids();
        if ids.is_empty() {
            return;
        }
        if self.imp().library_root.get().is_none() {
            let dialog = Alert::new(
                Some("No library root"),
                Some("Launch as `conservatory <db> <root>` to write tags into the files."),
            );
            dialog.add_response("ok", "OK");
            dialog.present(Some(self));
            return;
        }
        let dialog = Alert::new(
            Some("Embed metadata into files?"),
            Some(&format!(
                "Write the database metadata into {} file(s) on disk. The files become \
                 self-describing; the database stays the source of truth.",
                ids.len()
            )),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("write", "Write");
        dialog.set_response_appearance("write", Appearance::Suggested);
        dialog.set_default_response(Some("write"));
        dialog.set_close_response("cancel");

        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "write" {
                return;
            }
            if let Some(win) = weak.upgrade() {
                win.run_embed_tags(&ids);
            }
        });
        dialog.present(Some(self));
    }

    fn run_embed_tags(&self, ids: &[i64]) {
        let imp = self.imp();
        let (Some(pool), Some(root)) = (imp.pool.get(), imp.library_root.get()) else {
            return;
        };
        let rows = {
            let Ok(conn) = pool.open() else { return };
            writeback_rows(&conn, ids).unwrap_or_default()
        };
        let (mut written, mut errors) = (0usize, 0usize);
        for r in &rows {
            let path = root.join(&r.file_path);
            let recorded = rescan::is_recorded(pool, root, &r.file_path).unwrap_or(false);
            match write_track_tags(&path, &TagWrite::from(r)) {
                Ok(()) => {
                    written += 1;
                    // Keep the move journal aware of our own rewrite, so a
                    // later undo still recognises the file, and `update` from
                    // taking it for an outside edit.
                    if let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) {
                        if let Err(e) = rt.block_on(mover::refresh_identity(worker, pool, &path)) {
                            eprintln!("embed-tags: {}: move journal: {e}", r.file_path);
                        }
                        if let Err(e) = rt.block_on(rescan::record_own_write(
                            worker,
                            pool,
                            root,
                            &r.file_path,
                            recorded,
                        )) {
                            eprintln!("embed-tags: {}: file state: {e}", r.file_path);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("embed-tags: {}: {e}", r.file_path);
                    errors += 1;
                }
            }
        }
        // A toast rather than a modal "Done" dialog (Phase 13b): a successful
        // write needs an acknowledgement, not an interruption. Errors still get a
        // toast (the per-file detail is on the terminal).
        let body = if errors == 0 {
            format!("Embedded tags into {written} file(s)")
        } else {
            format!("Embedded {written} file(s); {errors} failed (see terminal)")
        };
        self.toast(&body);
    }

    /// Refresh the status bar's right-hand aggregate (Phase 11b): the selection
    /// total when two or more leaf rows are selected, else the whole view's
    /// cached total. The selection sum walks only the selected rows.
    /// Edit/Embed act on the selection, so they follow it: insensitive when
    /// nothing is selected (16.5b; they used to silently no-op).
    pub(super) fn refresh_edit_sensitivity(&self) {
        let imp = self.imp();
        if let Some(g) = imp.header_edit_group.get() {
            g.set_sensitive(!self.selected_track_ids().is_empty());
        }
    }
}
