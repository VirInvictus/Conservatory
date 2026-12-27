//! Sidebar playlists: static, smart, and the reorder window.

use std::rc::Rc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use conservatory_core::db::{
    MediaKind, Playlist, PlaylistKind, PlaylistOrder, get_tracks, list_playlists,
    load_playlist_display, show_settings_map, static_playlist_track_ids,
};
use vir_gtk::widgets::{Alert, Appearance};

use super::{ConservatoryWindow, seed_now};
use crate::playqueue::{MixedQueueRow, build_mixed_queue, build_play_queue, shuffle_play_order};
use crate::query::materialize_smart;
use crate::ui::log_worker_err;

impl ConservatoryWindow {
    // --- Playlists sidebar (Phase 16d-ii) ---

    /// Reload the Playlists list from storage (the `refresh_perspectives` twin).
    /// Also repopulates the track menu's "Add to Playlist" submenu so new static
    /// playlists appear there.
    pub(super) fn refresh_playlists(&self) {
        let imp = self.imp();
        let (Some(pool), Some(list)) = (imp.pool.get(), imp.playlist_list.get()) else {
            return;
        };
        let playlists = pool
            .open()
            .ok()
            .and_then(|conn| list_playlists(&conn).ok())
            .unwrap_or_default();
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        for p in &playlists {
            list.append(&playlist_row(&p.name, p.kind == PlaylistKind::Smart));
        }
        *imp.playlists.borrow_mut() = playlists;
        self.rebuild_add_to_playlist_menu();
    }

    /// Activating a playlist row plays it: materialise its tracks and replace the
    /// queue (the `play_leaf_from` path, from an id list rather than the leaf).
    pub(super) fn on_playlist_activated(&self, index: i32) {
        if index < 0 {
            return;
        }
        let pl = self.imp().playlists.borrow().get(index as usize).cloned();
        if let Some(pl) = pl {
            self.play_playlist(&pl);
        }
    }

    /// A playlist's ordered track ids: static from its entries, smart from the
    /// query (through the GUI materialiser, which has the search grammar).
    fn materialize_playlist_ids(&self, pl: &Playlist) -> Vec<i64> {
        let Some(pool) = self.imp().pool.get() else {
            return Vec::new();
        };
        match pl.kind {
            PlaylistKind::Static => pool
                .open()
                .ok()
                .and_then(|conn| static_playlist_track_ids(&conn, pl.id).ok())
                .unwrap_or_default(),
            PlaylistKind::Smart => {
                let order = pl.order_by.unwrap_or(PlaylistOrder::Added);
                let today = chrono::Utc::now().date_naive();
                materialize_smart(
                    pool,
                    pl.query.as_deref().unwrap_or(""),
                    order,
                    pl.limit_n,
                    today,
                )
            }
        }
    }

    fn play_playlist(&self, pl: &Playlist) {
        let imp = self.imp();
        let (Some(pool), Some(player), Some(root)) =
            (imp.pool.get(), imp.player.get(), imp.library_root.get())
        else {
            return;
        };
        // Static playlists materialise through the mixed path (the 1003
        // mixed entries): episode and book entries ride the same launch-resume
        // rebuild, so one playlist interleaves all three kinds. Smart
        // playlists stay track-only (their materialisation is query-based).
        if pl.kind == PlaylistKind::Static {
            let Ok(conn) = pool.open() else {
                return;
            };
            let rows = load_playlist_display(&conn, pl.id).unwrap_or_default();
            if rows.is_empty() {
                return;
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
            let (mut items, start) = build_mixed_queue(
                &mixed,
                &tracks,
                MediaKind::Track,
                None,
                root,
                &self.playback_config(),
                &settings,
            );
            crate::playqueue::attach_episode_chapters(&mut items, pool);
            crate::playqueue::attach_book_chapters(&mut items, pool, root);
            if items.is_empty() {
                return;
            }
            let queue_items: Vec<(MediaKind, i64)> =
                items.iter().map(|i| (i.kind, i.track_id)).collect();
            if let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) {
                log_worker_err(rt.block_on(worker.replace_queue_mixed(queue_items)));
            }
            imp.last_shown.set(None);
            imp.last_index.set(None);
            if let Some(cur) = imp.queue_current.get() {
                cur.set(Some(start as i64));
            }
            player.play_queue(items, start);
            self.reload_queue_panel();
            return;
        }
        let ids = self.materialize_playlist_ids(pl);
        if ids.is_empty() {
            return;
        }
        let Ok(conn) = pool.open() else {
            return;
        };
        let tracks = get_tracks(&conn, &ids).unwrap_or_default();
        drop(conn);
        let (mut items, mut start) =
            build_play_queue(&ids, 0, &tracks, root, &self.playback_config());
        if items.is_empty() {
            return;
        }
        // Shuffle-on (Phase 17b): the playlist plays shuffled (its first entry
        // leads, the rest shuffled), the DB queue mirroring it by construction.
        // The window's own flag; the polled snapshot lags a pump cycle.
        if imp.shuffle_on.get() && items.len() > 1 {
            let perm = shuffle_play_order(items.len(), start, seed_now());
            items = perm.iter().map(|&o| items[o].clone()).collect();
            start = 0;
        }
        let queue_ids: Vec<i64> = items.iter().map(|i| i.track_id).collect();
        if let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) {
            log_worker_err(rt.block_on(worker.replace_queue_with_tracks(queue_ids)));
        }
        // The Now-bar resolves title/artist from the DB on item change, so no
        // `now_labels` seeding is needed here.
        imp.last_shown.set(None);
        imp.last_index.set(None);
        if let Some(cur) = imp.queue_current.get() {
            cur.set(Some(start as i64));
        }
        player.play_queue(items, start);
        self.reload_queue_panel();
    }

    /// Create a playlist through the worker, then refresh the sidebar.
    fn create_playlist(
        &self,
        name: String,
        kind: PlaylistKind,
        query: Option<String>,
        limit: Option<i64>,
        order: Option<PlaylistOrder>,
    ) {
        let imp = self.imp();
        let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
            return;
        };
        let now = chrono::Utc::now().timestamp();
        log_worker_err(rt.block_on(worker.create_playlist(name, kind, query, limit, order, now)));
        self.refresh_playlists();
    }

    pub(super) fn prompt_new_static_playlist(&self) {
        if self.imp().worker.get().is_none() {
            return;
        }
        let name_entry = gtk::Entry::builder()
            .placeholder_text("Playlist name")
            .activates_default(true)
            .build();
        let dialog = Alert::new(
            Some("New Static Playlist"),
            Some(
                "A frozen, hand-ordered list. Add tracks with the right-click \u{201c}Add to \
                 Playlist\u{201d} menu.",
            ),
        );
        dialog.set_extra_child(Some(&name_entry));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("create", "Create");
        dialog.set_response_appearance("create", Appearance::Suggested);
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        let entry_weak = name_entry.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "create" {
                return;
            }
            let (Some(win), Some(e)) = (weak.upgrade(), entry_weak.upgrade()) else {
                return;
            };
            let name = e.text().trim().to_string();
            if !name.is_empty() {
                win.create_playlist(name, PlaylistKind::Static, None, None, None);
            }
        });
        dialog.present(Some(self));
    }

    /// The smart-playlist rule builder: name, a query pre-filled from the current
    /// filter (so it doubles as "save current search"), an optional limit, and an
    /// order picker. Not a full condition-row builder yet, but not query-only-JSON.
    pub(super) fn prompt_new_smart_playlist(&self) {
        let imp = self.imp();
        if imp.worker.get().is_none() {
            return;
        }
        let current_filter = imp
            .filter_entry
            .get()
            .map(|e| e.text().to_string())
            .unwrap_or_default();

        let name_entry = gtk::Entry::builder()
            .placeholder_text("Playlist name")
            .build();
        let query_entry = gtk::Entry::builder()
            .placeholder_text("rating:>=4 AND genre:jazz")
            .text(&current_filter)
            .hexpand(true)
            .build();
        let limit_entry = gtk::Entry::builder().placeholder_text("no limit").build();
        let orders = [
            "Added (newest first)",
            "Rating (highest first)",
            "Least recently played",
            "Title",
            "Artist",
        ];
        let order_dd = gtk::DropDown::from_strings(&orders);

        let grid = gtk::Grid::builder()
            .row_spacing(6)
            .column_spacing(12)
            .build();
        for (r, (label, widget)) in [
            ("Name", name_entry.clone().upcast::<gtk::Widget>()),
            ("Query", query_entry.clone().upcast()),
            ("Limit", limit_entry.clone().upcast()),
            ("Order", order_dd.clone().upcast()),
        ]
        .into_iter()
        .enumerate()
        {
            let lbl = gtk::Label::builder().label(label).xalign(1.0).build();
            grid.attach(&lbl, 0, r as i32, 1, 1);
            grid.attach(&widget, 1, r as i32, 1, 1);
        }

        let dialog = Alert::new(
            Some("New Smart Playlist"),
            Some(
                "A live rule: a search that resolves fresh each time, with an optional limit and order.",
            ),
        );
        dialog.set_extra_child(Some(&grid));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("create", "Create");
        dialog.set_response_appearance("create", Appearance::Suggested);
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "create" {
                return;
            }
            let Some(win) = weak.upgrade() else {
                return;
            };
            let name = name_entry.text().trim().to_string();
            let query = query_entry.text().trim().to_string();
            if name.is_empty() || query.is_empty() {
                return;
            }
            let limit = limit_entry
                .text()
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0);
            let order = match order_dd.selected() {
                1 => PlaylistOrder::Rating,
                2 => PlaylistOrder::LastPlayed,
                3 => PlaylistOrder::Title,
                4 => PlaylistOrder::Artist,
                _ => PlaylistOrder::Added,
            };
            win.create_playlist(name, PlaylistKind::Smart, Some(query), limit, Some(order));
        });
        dialog.present(Some(self));
    }

    /// Confirm, then delete the selected playlist (16.5a: a curated static
    /// playlist is not reconstructible, so it gets the destructive confirm).
    /// The static-playlist reorder dialog (the 1003 drag-reorder): an owned
    /// modal listing the entries in position order, each row draggable
    /// (the queue-drawer DnD idiom) with a remove button. Every change
    /// commits through the worker immediately, so closing the dialog can
    /// never lose an edit.
    pub(super) fn open_playlist_reorder(&self) {
        let imp = self.imp();
        let Some(list) = imp.playlist_list.get() else {
            return;
        };
        let Some(row) = list.selected_row() else {
            self.toast("Select a playlist to reorder");
            return;
        };
        let index = row.index();
        let Some(pl) = imp.playlists.borrow().get(index as usize).cloned() else {
            return;
        };
        if pl.kind != PlaylistKind::Static {
            self.toast("Smart playlists are live queries; nothing to reorder");
            return;
        }
        // Owned handles: the dialog's callbacks outlive this method.
        let (Some(pool), Some(runtime), Some(worker)) =
            (imp.pool.get(), imp.runtime.get(), imp.worker.get())
        else {
            return;
        };
        let pool = pool.clone();
        let rt = runtime.handle().clone();
        let worker = worker.clone();

        let window = gtk::Window::builder()
            .title(format!("Reorder: {}", pl.name))
            .modal(true)
            .default_width(430)
            .default_height(480)
            .transient_for(self)
            .build();

        // Rebuilt after every change: positions shift under any move, and a
        // re-read keeps positions current. The window owns the rebuild callback.
        // Its weak links let the window and its rows go away together.
        let list_box = gtk::ListBox::new();
        list_box.add_css_class("navigation-sidebar");
        type RebuildFn = Rc<dyn Fn()>;
        let rebuild_cell: Rc<std::cell::RefCell<Option<RebuildFn>>> =
            Rc::new(std::cell::RefCell::new(None));
        let rebuild = {
            let list_box = list_box.downgrade();
            let pool = pool.clone();
            let rt = rt.clone();
            let worker = worker.clone();
            let cell = Rc::downgrade(&rebuild_cell);
            move || {
                let (Some(list_box), Some(cell)) = (list_box.upgrade(), cell.upgrade()) else {
                    return;
                };
                let rebuild = match cell.borrow().as_ref() {
                    Some(f) => f.clone(),
                    None => return,
                };
                while let Some(child) = list_box.first_child() {
                    list_box.remove(&child);
                }
                let Ok(conn) = pool.open() else { return };
                let rows = load_playlist_display(&conn, pl.id).unwrap_or_default();
                drop(conn);
                for r in &rows {
                    let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let glyph = gtk::Image::from_icon_name(match r.kind {
                        MediaKind::Track => "audio-x-generic-symbolic",
                        MediaKind::Episode => "podcast-symbolic",
                        MediaKind::Audiobook => "book-symbolic",
                    });
                    row_box.append(&glyph);
                    let label = gtk::Label::builder()
                        .label(&r.title)
                        .hexpand(true)
                        .xalign(0.0)
                        .ellipsize(gtk::pango::EllipsizeMode::End)
                        .build();
                    row_box.append(&label);

                    let del = gtk::Button::from_icon_name("user-trash-symbolic");
                    del.add_css_class("flat");
                    {
                        let rt = rt.clone();
                        let worker = worker.clone();
                        let rebuild = rebuild.clone();
                        let pid = pl.id;
                        let position = r.position;
                        del.connect_clicked(move |_| {
                            log_worker_err(
                                rt.block_on(worker.remove_playlist_entry(pid, position)),
                            );
                            rebuild();
                        });
                    }
                    row_box.append(&del);

                    let row_widget = gtk::ListBoxRow::new();
                    row_widget.set_child(Some(&row_box));
                    row_widget.set_selectable(false);

                    // The queue-drawer DnD pair: the source carries this row's
                    // position; the target computes Above/Below from the cursor.
                    let from = r.position;
                    let drag = gtk::DragSource::builder()
                        .actions(gtk::gdk::DragAction::MOVE)
                        .build();
                    drag.connect_prepare(move |_, _, _| {
                        Some(gtk::gdk::ContentProvider::for_value(&from.to_value()))
                    });
                    row_widget.add_controller(drag);

                    let drop = gtk::DropTarget::new(i64::static_type(), gtk::gdk::DragAction::MOVE);
                    {
                        let rt = rt.clone();
                        let worker = worker.clone();
                        let rebuild = rebuild.clone();
                        let pid = pl.id;
                        let count = rows.len();
                        drop.connect_drop(move |target, value, _x, y| {
                            if let Ok(src) = value.get::<i64>() {
                                if src != from {
                                    let height =
                                        target.widget().map(|w| w.height()).unwrap_or(0).max(1);
                                    let bias = if y < f64::from(height) / 2.0 {
                                        crate::playqueue::DropBias::Above
                                    } else {
                                        crate::playqueue::DropBias::Below
                                    };
                                    let to = crate::playqueue::drop_target_position(
                                        src as usize,
                                        from as usize,
                                        bias,
                                        count,
                                    ) as i64;
                                    let result =
                                        rt.block_on(worker.reorder_playlist_entry(pid, src, to));
                                    let moved = result.is_ok();
                                    log_worker_err(result);
                                    rebuild();
                                    return moved;
                                }
                                return true;
                            }
                            false
                        });
                    }
                    row_widget.add_controller(drop);

                    list_box.append(&row_widget);
                }
            }
        };
        *rebuild_cell.borrow_mut() = Some(Rc::new(rebuild));
        if let Some(f) = rebuild_cell.borrow().as_ref() {
            f();
        }

        let scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list_box)
            .build();
        window.set_child(Some(&scroller));
        window.connect_close_request(move |_| {
            rebuild_cell.borrow_mut().take();
            glib::Propagation::Proceed
        });
        crate::ui::close_on_escape(&window);
        window.present();
    }

    pub(super) fn delete_selected_playlist(&self) {
        let imp = self.imp();
        let Some(list) = imp.playlist_list.get() else {
            return;
        };
        let Some(row) = list.selected_row() else {
            return;
        };
        let index = row.index();
        if index < 0 {
            return;
        }
        let Some((id, name)) = imp
            .playlists
            .borrow()
            .get(index as usize)
            .map(|p| (p.id, p.name.clone()))
        else {
            return;
        };
        let body = format!("Delete the playlist \u{201c}{name}\u{201d}? This cannot be undone.");
        let dialog = Alert::new(Some("Delete Playlist?"), Some(&body));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("delete", "Delete");
        dialog.set_response_appearance("delete", Appearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        dialog.connect_response(move |resp| {
            if resp == "delete"
                && let Some(win) = weak.upgrade()
            {
                let imp = win.imp();
                let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
                    return;
                };
                log_worker_err(rt.block_on(worker.delete_playlist(id)));
                win.refresh_playlists();
            }
        });
        dialog.present(Some(self));
    }

    /// Repopulate the track menu's "Add to Playlist" submenu from the static
    /// playlists (smart playlists can't be hand-added to).
    pub(super) fn rebuild_add_to_playlist_menu(&self) {
        let imp = self.imp();
        let Some(menu) = imp.add_to_playlist_menu.get() else {
            return;
        };
        menu.remove_all();
        // The mixed-entry (1003) twins rebuild from the same set: same
        // playlists, one action name per media surface.
        let episode_menu = imp.episode_add_to_playlist_menu.get();
        let book_menu = imp.book_add_to_playlist_menu.get();
        for p in imp.playlists.borrow().iter() {
            if p.kind != PlaylistKind::Static {
                continue;
            }
            let item = gio::MenuItem::new(Some(&p.name), None);
            item.set_action_and_target_value(
                Some("win.track-add-to-playlist"),
                Some(&p.id.to_variant()),
            );
            menu.append_item(&item);
            if let Some(m) = episode_menu {
                let item = gio::MenuItem::new(Some(&p.name), None);
                item.set_action_and_target_value(
                    Some("win.episode-add-to-playlist"),
                    Some(&p.id.to_variant()),
                );
                m.append_item(&item);
            }
            if let Some(m) = book_menu {
                let item = gio::MenuItem::new(Some(&p.name), None);
                item.set_action_and_target_value(
                    Some("win.book-add-to-playlist"),
                    Some(&p.id.to_variant()),
                );
                m.append_item(&item);
            }
        }
    }

    /// Append the track-list selection to a static playlist (the context verb).
    pub(super) fn append_selection_to_playlist(&self, playlist_id: i64) {
        let ids = self.selected_track_ids();
        if ids.is_empty() {
            return;
        }
        let imp = self.imp();
        let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
            return;
        };
        let n = ids.len();
        log_worker_err(rt.block_on(worker.append_playlist_tracks(playlist_id, ids)));
        self.toast(&format!("Added {n} track(s) to the playlist"));
    }
}

/// A Playlists-sidebar row (Phase 16d-ii): a kind icon (static list vs smart
/// query) beside the name.
fn playlist_row(name: &str, is_smart: bool) -> gtk::ListBoxRow {
    let icon = gtk::Image::from_icon_name(if is_smart {
        "system-search-symbolic"
    } else {
        "view-list-symbolic"
    });
    icon.add_css_class("dim-label");
    let label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .hexpand(true)
        .build();
    let bx = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    bx.set_margin_top(6);
    bx.set_margin_bottom(6);
    bx.set_margin_start(12);
    bx.set_margin_end(12);
    bx.append(&icon);
    bx.append(&label);
    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&bx));
    row.set_tooltip_text(Some(name));
    row
}
