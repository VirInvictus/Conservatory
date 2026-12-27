//! The faceted browser: panes, filter, Perspectives, leaf list, and inspector.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use conservatory_core::db::{
    FacetField, FacetFilter, MediaKind, ReadPool, facet_rows, get_album, get_artist, get_track,
    list_perspectives, track_credits,
};
use vir_gtk::widgets::{Alert, Appearance};

use super::ConservatoryWindow;
use crate::query::{load_master, query_leaf_ids};
use crate::ui::fields::{credit_fields, inspector_fields};
use crate::ui::log_worker_err;
use crate::ui::objects::TrackRow;
use crate::ui::track_list::LeafFilter;

/// A facet-pane context-menu verb (Phase 16a): all three act on the pane's
/// narrowed track set (the whole leaf after the facet selection cascades).
#[derive(Clone, Copy)]
enum FacetVerb {
    Play,
    PlayNext,
    Queue,
}

/// The filter entry's resting tooltip (16.5b): a grammar primer, swapped for
/// the parser's live warnings while a query degrades (`refresh_leaf`).
pub(super) const FILTER_GRAMMAR_TIP: &str = "Search grammar: field:value with AND / OR / NOT.\n\
    Fields: artist: album: title: genre: shelfgenre: year: added: rating: bitrate: \
    duration: format: is:played is:starred is:queued vl:Perspective\n\
    Examples: genre:jazz rating:>=4 · year:1990..1999 · artist:~^aphex · \
    ambient NOT genre:rock sort:-added\n\
    Bare text searches title, artist, and album.";

impl ConservatoryWindow {
    /// Toggle the track properties inspector (Phase 11a) and refresh it on open.
    pub(super) fn toggle_inspector(&self) {
        let Some(inspector) = self.imp().inspector.get() else {
            return;
        };
        inspector.set_open(!inspector.is_open());
        self.refresh_inspector();
    }

    /// Repopulate the inspector from the first selected track (Phase 11a). A
    /// no-op while the panel is closed, so selection churn costs nothing then.
    pub(super) fn refresh_inspector(&self) {
        let imp = self.imp();
        let (Some(inspector), Some(leaf), Some(pool)) =
            (imp.inspector.get(), imp.leaf.get(), imp.pool.get())
        else {
            return;
        };
        if !inspector.is_open() {
            return;
        }
        let selected = leaf.selection.selection();
        if selected.size() == 0 {
            inspector.clear();
            return;
        }
        // Multi-select aggregate (the :778 easy half; channels stays deferred).
        if selected.size() > 1 {
            self.refresh_inspector_aggregate(inspector, leaf, pool, &selected);
            return;
        }
        let Some(obj) = leaf.selection.item(selected.nth(0)) else {
            inspector.clear();
            return;
        };
        let Ok(row) = obj.downcast::<TrackRow>() else {
            return;
        };
        let Ok(conn) = pool.open() else { return };
        let Ok(Some(track)) = get_track(&conn, row.brief().id) else {
            inspector.clear();
            return;
        };
        let album = track
            .album_id
            .and_then(|id| get_album(&conn, id).ok().flatten());
        let artist = track
            .artist_id
            .and_then(|id| get_artist(&conn, id).ok().flatten());
        let root = imp.library_root.get();
        let file_size = root
            .map(|r| r.join(&track.file_path))
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());
        let fields = inspector_fields(
            &track,
            album.as_ref(),
            artist.as_ref().map(|a| a.name.as_str()),
            file_size,
        );
        // The credits section (19b-iii): role-then-sort rows after the metadata.
        let mut fields = fields;
        if let Ok(credits) = track_credits(&conn, track.id) {
            fields.extend(credit_fields(&credits));
        }
        let cover_abs = root
            .zip(album.as_ref().and_then(|a| a.cover_path.as_deref()))
            .map(|(r, cover)| r.join(cover));
        let accent = album.as_ref().and_then(|a| a.accent_rgb);
        inspector.show(&track.title, &fields, cover_abs.as_deref(), accent);
    }

    /// The multi-select inspector: one aggregate panel over the selection.
    /// Commons rule as the bulk edit (shared value or "multiple values"),
    /// sums for duration / size / plays; the cover panel only appears when
    /// every selected track shares one album. File-size stats are capped
    /// (a Ctrl+A on a 50k library must not stat 50k files on the GTK
    /// thread); past the cap the row is skipped.
    fn refresh_inspector_aggregate(
        &self,
        inspector: &crate::ui::inspector::Inspector,
        leaf: &crate::ui::track_list::Leaf,
        pool: &ReadPool,
        selection: &gtk::Bitset,
    ) {
        use conservatory_core::db::{Album, Track, get_tracks};
        use std::collections::HashMap;

        const STAT_CAP: usize = 200;
        let n = selection.size();
        let mut ids = Vec::with_capacity(n as usize);
        // The bitset holds the SELECTED positions; `nth(k)` walks them. (The
        // GUI pass caught the first version indexing the model 0..n instead,
        // which aggregated the view's first rows.)
        for k in 0..n {
            let Some(obj) = leaf.selection.item(selection.nth(k as u32)) else {
                continue;
            };
            let Ok(row) = obj.downcast::<TrackRow>() else {
                continue;
            };
            ids.push(row.brief().id);
        }
        let Ok(conn) = pool.open() else { return };
        let Ok(tracks) = get_tracks(&conn, &ids) else {
            inspector.clear();
            return;
        };
        // Resolve each distinct artist / album once; the aggregate only needs
        // display names.
        let mut artist_names: HashMap<i64, String> = HashMap::new();
        let mut albums: HashMap<i64, Album> = HashMap::new();
        for t in &tracks {
            if let Some(aid) = t.artist_id {
                artist_names.entry(aid).or_insert_with(|| {
                    get_artist(&conn, aid)
                        .ok()
                        .flatten()
                        .map(|a| a.name)
                        .unwrap_or_default()
                });
            }
            if let Some(alid) = t.album_id
                && !albums.contains_key(&alid)
                && let Ok(Some(al)) = get_album(&conn, alid)
            {
                albums.insert(alid, al);
            }
        }
        let album_keys: Vec<Option<i64>> = tracks.iter().map(|t| t.album_id).collect();
        let one_album = album_keys
            .iter()
            .all(|a| *a == album_keys.first().copied().flatten());
        let rows: Vec<(&Track, Option<&Album>, Option<&str>)> = tracks
            .iter()
            .map(|t| {
                (
                    t,
                    t.album_id.and_then(|id| albums.get(&id)),
                    t.artist_id
                        .and_then(|id| artist_names.get(&id))
                        .map(|s| s.as_str()),
                )
            })
            .collect();
        let total_size: Option<u64> = (tracks.len() <= STAT_CAP).then(|| {
            self.imp()
                .library_root
                .get()
                .map(|root| {
                    tracks
                        .iter()
                        .filter_map(|t| std::fs::metadata(root.join(&t.file_path)).ok())
                        .map(|m| m.len())
                        .sum()
                })
                .unwrap_or(0)
        });
        let fields = crate::ui::fields::inspector_aggregate(&rows, total_size);
        // The cover panel only when the whole selection shares one album.
        let (cover_abs, accent) = if one_album && album_keys.len() == tracks.len() {
            album_keys
                .first()
                .copied()
                .flatten()
                .and_then(|id| albums.get(&id))
                .map(|al| {
                    let cover = self
                        .imp()
                        .library_root
                        .get()
                        .zip(al.cover_path.as_deref())
                        .map(|(r, c)| r.join(c));
                    (cover, al.accent_rgb)
                })
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        let title = if one_album && album_keys.len() == tracks.len() {
            albums
                .get(&album_keys.first().copied().flatten().unwrap_or(0))
                .map(|a| a.title.clone())
                .unwrap_or_else(|| format!("{n} tracks selected"))
        } else {
            format!("{n} tracks selected")
        };
        inspector.show(&title, &fields, cover_abs.as_deref(), accent);
    }

    /// The track ids currently selected in the leaf list (display order).
    pub(super) fn selected_track_ids(&self) -> Vec<i64> {
        let imp = self.imp();
        let Some(leaf) = imp.leaf.get() else {
            return Vec::new();
        };
        let model = &leaf.selection;
        let n = model.n_items();
        let mut ids = Vec::new();
        for i in 0..n {
            if model.is_selected(i)
                && let Some(row) = model.item(i).and_then(|o| o.downcast::<TrackRow>().ok())
            {
                ids.push(row.brief().id);
            }
        }
        ids
    }

    /// Install the leaf right-click context menu (Phase 16a, spec §3.1: every
    /// gesture has a keyboard equivalent, so each verb reuses an existing action /
    /// shortcut path). The `PopoverMenu` is parented to the leaf `ColumnView` once
    /// and re-pointed per click; the `win.`-prefixed actions drive the verbs.
    pub(super) fn install_track_context_menu(&self) {
        let imp = self.imp();
        let Some(leaf) = imp.leaf.get() else {
            return;
        };

        // Play from the right-clicked row (the deadbeef "play from here"); the row
        // position is stashed by `show_track_context_menu`.
        let play = gio::SimpleAction::new("track-play", None);
        let weak = self.downgrade();
        play.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                let pos = win.imp().context_row.get().unwrap_or(0);
                win.play_leaf_from(pos);
            }
        });
        self.add_action(&play);

        let play_next = gio::SimpleAction::new("track-play-next", None);
        let weak = self.downgrade();
        play_next.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.play_next_selection();
            }
        });
        self.add_action(&play_next);

        let queue = gio::SimpleAction::new("track-queue", None);
        let weak = self.downgrade();
        queue.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.queue_append_selection();
            }
        });
        self.add_action(&queue);

        let edit = gio::SimpleAction::new("track-edit", None);
        let weak = self.downgrade();
        edit.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.prompt_bulk_edit();
            }
        });
        self.add_action(&edit);

        // Rating: a parameterised action, 0..=5, applied across the selection.
        let rate = gio::SimpleAction::new("track-rate", Some(glib::VariantTy::INT32));
        let weak = self.downgrade();
        rate.connect_activate(move |_, param| {
            if let (Some(win), Some(n)) = (weak.upgrade(), param.and_then(|p| p.get::<i32>())) {
                win.rate_selection(n);
            }
        });
        self.add_action(&rate);

        let reveal = gio::SimpleAction::new("track-reveal", None);
        let weak = self.downgrade();
        reveal.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.reveal_selected();
            }
        });
        self.add_action(&reveal);

        let remove = gio::SimpleAction::new("track-remove", None);
        let weak = self.downgrade();
        remove.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.prompt_remove_from_library();
            }
        });
        self.add_action(&remove);

        // Add to Playlist: a parameterised action (the target is the playlist id).
        let add_to_playlist =
            gio::SimpleAction::new("track-add-to-playlist", Some(glib::VariantTy::INT64));
        let weak = self.downgrade();
        add_to_playlist.connect_activate(move |_, param| {
            if let (Some(win), Some(id)) = (weak.upgrade(), param.and_then(|p| p.get::<i64>())) {
                win.append_selection_to_playlist(id);
            }
        });
        self.add_action(&add_to_playlist);

        // The mixed-entry (1003) twins: the Podcasts / Audiobooks tabs register
        // their selection readers, these actions route the menu target to them.
        for (name, kind) in [
            ("episode-add-to-playlist", MediaKind::Episode),
            ("book-add-to-playlist", MediaKind::Audiobook),
        ] {
            let action = gio::SimpleAction::new(name, Some(glib::VariantTy::INT64));
            let weak = self.downgrade();
            action.connect_activate(move |_action, param| {
                let Some(win) = weak.upgrade() else { return };
                let Some(id) = param.and_then(|p| p.get::<i64>()) else {
                    return;
                };
                let imp = win.imp();
                let reader = match kind {
                    MediaKind::Episode => imp.episode_playlist_ids.borrow().clone(),
                    _ => imp.book_playlist_ids.borrow().clone(),
                };
                let Some(reader) = reader else { return };
                let ids = reader();
                if ids.is_empty() {
                    return;
                }
                let n = ids.len();
                let entries: Vec<(MediaKind, i64)> = ids.into_iter().map(|i| (kind, i)).collect();
                let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
                    return;
                };
                log_worker_err(rt.block_on(worker.append_playlist_entries(id, entries)));
                win.toast(&format!("Added {n} item(s) to the playlist"));
            });
            self.add_action(&action);
        }

        // The model, grouped so the transient queue reads distinctly from saved
        // playlists (17d): a "Play queue" section (Play / Play Next / Add to Queue,
        // all act on the now-playing queue), then metadata (Edit / Rating), then a
        // labeled "Playlists" section (Add to Playlist, a saved named list), then
        // Reveal, then the destructive verb.
        let menu = gio::Menu::new();
        let top = gio::Menu::new();
        top.append(Some("Play"), Some("win.track-play"));
        top.append(Some("Play Next"), Some("win.track-play-next"));
        top.append(Some("Add to Queue"), Some("win.track-queue"));
        menu.append_section(Some("Play queue"), &top);

        let mid = gio::Menu::new();
        mid.append(Some("Edit\u{2026}"), Some("win.track-edit"));
        let ratings = gio::Menu::new();
        for n in 0i32..=5 {
            let label = if n == 0 {
                "No rating".to_string()
            } else {
                "\u{2605}".repeat(n as usize)
            };
            let item = gio::MenuItem::new(Some(&label), None);
            item.set_action_and_target_value(Some("win.track-rate"), Some(&n.to_variant()));
            ratings.append_item(&item);
        }
        mid.append_submenu(Some("Rating"), &ratings);
        menu.append_section(None, &mid);

        // Playlists: a saved, named collection, kept in its own labeled section so
        // "Add to Playlist" does not read as a synonym of the transient "Add to
        // Queue" above (17d). The submenu is repopulated by `refresh_playlists`;
        // stash the gio::Menu so it can be rebuilt as playlists come and go.
        let playlists = gio::Menu::new();
        let add_menu = gio::Menu::new();
        playlists.append_submenu(Some("Add to Playlist"), &add_menu);
        let _ = imp.add_to_playlist_menu.set(add_menu);
        menu.append_section(Some("Playlists"), &playlists);

        let bottom = gio::Menu::new();
        bottom.append(Some("Reveal in Files"), Some("win.track-reveal"));
        menu.append_section(None, &bottom);

        // A separate trailing section for the one destructive verb.
        let danger = gio::Menu::new();
        danger.append(
            Some("Remove from Library\u{2026}"),
            Some("win.track-remove"),
        );
        menu.append_section(None, &danger);

        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(&leaf.column_view);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        let _ = imp.track_menu.set(popover);
    }

    /// Pop the leaf context menu at the pointer (Phase 16a). A right-click on a row
    /// outside the current selection selects just that row first (the familiar
    /// file-manager behaviour); a right-click inside a multi-selection keeps it.
    pub(super) fn show_track_context_menu(&self, pos: u32, x: f64, y: f64, cell: gtk::Widget) {
        let imp = self.imp();
        let (Some(leaf), Some(popover)) = (imp.leaf.get(), imp.track_menu.get()) else {
            return;
        };
        imp.context_row.set(Some(pos));
        if !leaf.selection.is_selected(pos) {
            leaf.selection.select_item(pos, true);
        }
        // The pointer arrives in the clicked cell's space; the popover is parented
        // to the ColumnView, so translate before pointing.
        let (cx, cy) = cell
            .compute_point(
                &leaf.column_view,
                &gtk::graphene::Point::new(x as f32, y as f32),
            )
            .map(|p| (p.x() as i32, p.y() as i32))
            .unwrap_or((x as i32, y as i32));
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(cx, cy, 1, 1)));
        popover.popup();
    }

    /// Install the facet-pane right-click menu (Phase 16a): Play / Play Next / Add
    /// to Queue over the facet's narrowed set. The popover is re-parented per click
    /// (each pane is a distinct ColumnView), so it is built parentless here.
    pub(super) fn install_facet_context_menu(&self) {
        let imp = self.imp();

        let play = gio::SimpleAction::new("facet-play", None);
        let weak = self.downgrade();
        play.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.facet_apply(FacetVerb::Play);
            }
        });
        self.add_action(&play);

        let play_next = gio::SimpleAction::new("facet-play-next", None);
        let weak = self.downgrade();
        play_next.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.facet_apply(FacetVerb::PlayNext);
            }
        });
        self.add_action(&play_next);

        let queue = gio::SimpleAction::new("facet-queue", None);
        let weak = self.downgrade();
        queue.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.facet_apply(FacetVerb::Queue);
            }
        });
        self.add_action(&queue);

        let menu = gio::Menu::new();
        menu.append(Some("Play"), Some("win.facet-play"));
        menu.append(Some("Play Next"), Some("win.facet-play-next"));
        menu.append(Some("Add to Queue"), Some("win.facet-queue"));

        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        let _ = imp.facet_menu.set(popover);
    }

    /// Pop the facet context menu at the pointer (Phase 16a). Right-clicking a
    /// facet value selects just it (so the cascade narrows the leaf to it), then
    /// the menu's verbs act on that narrowing.
    pub(super) fn show_facet_context_menu(
        &self,
        pane: usize,
        pos: u32,
        x: f64,
        y: f64,
        cell: gtk::Widget,
    ) {
        let imp = self.imp();
        let Some(popover) = imp.facet_menu.get() else {
            return;
        };
        {
            let panes = imp.panes.borrow();
            let Some(p) = panes.get(pane) else {
                return;
            };
            if !p.selection.is_selected(pos) {
                p.selection.select_item(pos, true);
            }
        }
        imp.context_pane.set(Some(pane));
        // The panes are distinct ColumnViews, so re-parent to the clicked one.
        if let Some(cv) = cell.ancestor(gtk::ColumnView::static_type()) {
            popover.unparent();
            popover.set_parent(&cv);
            if let Some(pt) =
                cell.compute_point(&cv, &gtk::graphene::Point::new(x as f32, y as f32))
            {
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                    pt.x() as i32,
                    pt.y() as i32,
                    1,
                    1,
                )));
            }
        }
        popover.popup();
    }

    /// Apply a facet verb (Phase 16a): narrow the leaf to the right-clicked facet
    /// value (synchronously, ahead of the debounced cascade), then act on the set.
    /// Play plays the whole narrowed leaf; the queue verbs select it all first and
    /// reuse the selection-based paths.
    fn facet_apply(&self, verb: FacetVerb) {
        let Some(pane) = self.imp().context_pane.get() else {
            return;
        };
        self.recompute_from(pane);
        match verb {
            FacetVerb::Play => self.play_leaf_from(0),
            FacetVerb::PlayNext => {
                self.select_all_leaf();
                self.play_next_selection();
            }
            FacetVerb::Queue => {
                self.select_all_leaf();
                self.queue_append_selection();
            }
        }
    }

    /// Select every row in the leaf (used by the facet queue verbs, which act on
    /// the whole narrowed set rather than a manual selection).
    fn select_all_leaf(&self) {
        if let Some(leaf) = self.imp().leaf.get() {
            leaf.selection.select_all();
        }
    }

    /// Open the first selected track's folder in the file manager (Phase 16a).
    fn reveal_selected(&self) {
        let imp = self.imp();
        let (Some(pool), Some(root)) = (imp.pool.get(), imp.library_root.get()) else {
            return;
        };
        let ids = self.selected_track_ids();
        let Some(&id) = ids.first() else {
            return;
        };
        let Ok(conn) = pool.open() else {
            return;
        };
        let track = get_track(&conn, id).ok().flatten();
        drop(conn);
        let Some(track) = track else {
            return;
        };
        let path = root.join(&track.file_path);
        let target = path.parent().unwrap_or(&path);
        if let Err(e) = std::process::Command::new("xdg-open").arg(target).spawn() {
            eprintln!("conservatory: could not reveal {}: {e}", target.display());
        }
    }

    pub(super) fn refresh_status_aggregate(&self) {
        let imp = self.imp();
        let (Some(leaf), Some(label)) = (imp.leaf.get(), imp.status_right.get()) else {
            return;
        };
        let selected = leaf.selection.selection();
        let (count, total, is_sel) = if selected.size() >= 2 {
            let mut total = 0.0;
            let mut n = 0usize;
            if let Some((iter, first)) = gtk::BitsetIter::init_first(&selected) {
                let mut push = |pos: u32| {
                    if let Some(row) = leaf.selection.item(pos).and_downcast::<TrackRow>() {
                        total += row.brief().duration.unwrap_or(0.0);
                        n += 1;
                    }
                };
                push(first);
                for pos in iter {
                    push(pos);
                }
            }
            (n, total, true)
        } else {
            let (c, t) = imp.view_total.get();
            (c, t, false)
        };
        label.set_text(&crate::statusbar::aggregate_label(count, total, is_sel));
    }

    /// The left Perspectives column: each section is a header row (label +
    /// inline flat actions, anchored where they act) over its list. Floating
    /// mid-rail toolbars read as orphans in the flat idiom, so the actions
    /// live in the headers instead.
    pub(super) fn build_sidebar(&self) -> gtk::Widget {
        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar.set_width_request(170);
        sidebar.add_css_class("background");

        let heading = gtk::Label::builder()
            .label("Perspectives")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();

        let list = gtk::ListBox::new();
        list.add_css_class("navigation-sidebar");
        list.set_selection_mode(gtk::SelectionMode::Single);
        let weak = self.downgrade();
        list.connect_row_activated(move |_, row| {
            if let Some(win) = weak.upgrade() {
                win.on_perspective_activated(row.index());
            }
        });
        let list_scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build();

        let save_btn = gtk::Button::from_icon_name("document-save-symbolic");
        save_btn.set_tooltip_text(Some("Save the current filter as a Perspective"));
        save_btn.add_css_class("flat");
        let del_btn = gtk::Button::from_icon_name("user-trash-symbolic");
        del_btn.set_tooltip_text(Some("Delete the selected Perspective"));
        del_btn.add_css_class("flat");
        let weak = self.downgrade();
        save_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.prompt_save_perspective();
            }
        });
        let weak = self.downgrade();
        del_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.delete_selected_perspective();
            }
        });
        let header =
            sidebar_section_header(&heading, &[save_btn.upcast_ref(), del_btn.upcast_ref()]);

        sidebar.append(&header);
        sidebar.append(&list_scroller);
        let _ = self.imp().sidebar_list.set(list);

        // --- Playlists section (Phase 16d-ii): below Perspectives, sharing the
        // vertical space. Static + smart playlists; activating one plays it. ---
        sidebar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let pl_heading = gtk::Label::builder()
            .label("Playlists")
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["heading"])
            .build();

        let pl_list = gtk::ListBox::new();
        pl_list.add_css_class("navigation-sidebar");
        pl_list.set_selection_mode(gtk::SelectionMode::Single);
        let weak = self.downgrade();
        pl_list.connect_row_activated(move |_, row| {
            if let Some(win) = weak.upgrade() {
                win.on_playlist_activated(row.index());
            }
        });
        let pl_scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&pl_list)
            .build();

        // The "+" create menu and a delete button.
        let new_static = gio::SimpleAction::new("playlist-new-static", None);
        let weak = self.downgrade();
        new_static.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.prompt_new_static_playlist();
            }
        });
        self.add_action(&new_static);
        let new_smart = gio::SimpleAction::new("playlist-new-smart", None);
        let weak = self.downgrade();
        new_smart.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.prompt_new_smart_playlist();
            }
        });
        self.add_action(&new_smart);

        let create_menu = gio::Menu::new();
        create_menu.append(
            Some("New Static Playlist\u{2026}"),
            Some("win.playlist-new-static"),
        );
        create_menu.append(
            Some("New Smart Playlist\u{2026}"),
            Some("win.playlist-new-smart"),
        );
        let pl_create = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New playlist")
            .menu_model(&create_menu)
            .css_classes(["flat"])
            .build();
        let pl_del = gtk::Button::from_icon_name("user-trash-symbolic");
        pl_del.set_tooltip_text(Some("Delete the selected playlist"));
        pl_del.add_css_class("flat");
        let weak = self.downgrade();
        pl_del.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.delete_selected_playlist();
            }
        });
        // The static-playlist reorder dialog (the 1003 drag-reorder), beside
        // the delete verb: select a playlist row, then open its editor.
        let pl_reorder = gtk::Button::from_icon_name("view-list-ordered-symbolic");
        pl_reorder.set_tooltip_text(Some("Reorder the selected playlist"));
        pl_reorder.add_css_class("flat");
        let weak = self.downgrade();
        pl_reorder.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.open_playlist_reorder();
            }
        });
        let pl_header = sidebar_section_header(
            &pl_heading,
            &[
                pl_create.upcast_ref(),
                pl_reorder.upcast_ref(),
                pl_del.upcast_ref(),
            ],
        );

        sidebar.append(&pl_header);
        sidebar.append(&pl_scroller);
        let _ = self.imp().playlist_list.set(pl_list);

        sidebar.upcast()
    }

    /// Ctrl+F focuses the filter bar (spec §3.4: no separate search mode).
    pub(super) fn install_filter_shortcut(&self, filter: &gtk::SearchEntry) {
        let target = filter.downgrade();
        let shortcut = gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>f"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(entry) = target.upgrade() {
                    entry.grab_focus();
                }
                glib::Propagation::Stop
            })),
        );
        let controller = gtk::ShortcutController::new();
        controller.set_scope(gtk::ShortcutScope::Global);
        controller.add_shortcut(shortcut);
        self.add_controller(controller);
    }

    pub(super) fn on_pane_changed(&self, pane: usize) {
        if self.imp().suppress.get() {
            return; // programmatic repopulate, not a user action
        }
        if let Some(c) = self.imp().coalescer.get() {
            c.add(pane);
        }
    }

    /// A sidebar row was chosen: row 0 is Default (clears the filter); the rest
    /// load their saved expression into the filter bar, which re-parses it.
    fn on_perspective_activated(&self, index: i32) {
        let imp = self.imp();
        let Some(entry) = imp.filter_entry.get() else {
            return;
        };
        if index <= 0 {
            entry.set_text("");
            return;
        }
        let text = imp
            .perspectives
            .borrow()
            .get((index - 1) as usize)
            .map(|p| p.expression.clone());
        if let Some(text) = text {
            entry.set_text(&text);
        }
    }

    fn prompt_save_perspective(&self) {
        let imp = self.imp();
        if imp.worker.get().is_none() {
            return;
        }
        let current = imp
            .filter_entry
            .get()
            .map(|e| e.text().to_string())
            .unwrap_or_default();

        let name_entry = gtk::Entry::builder()
            .placeholder_text("Perspective name")
            .activates_default(true)
            .build();
        let dialog = Alert::new(
            Some("Save Perspective"),
            Some("Save the current filter as a named, reloadable search."),
        );
        dialog.set_extra_child(Some(&name_entry));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("save", "Save");
        dialog.set_response_appearance("save", Appearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");

        let weak = self.downgrade();
        let entry_weak = name_entry.downgrade();
        dialog.connect_response(move |resp| {
            if resp != "save" {
                return;
            }
            let (Some(win), Some(name_entry)) = (weak.upgrade(), entry_weak.upgrade()) else {
                return;
            };
            let name = name_entry.text().trim().to_string();
            if !name.is_empty() {
                win.save_perspective(&name, &current);
            }
        });
        dialog.present(Some(self));
    }

    fn save_perspective(&self, name: &str, expression: &str) {
        let imp = self.imp();
        let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) else {
            return;
        };
        let now = chrono::Utc::now().timestamp();
        log_worker_err(rt.block_on(worker.save_perspective(
            name.to_string(),
            expression.to_string(),
            "tracks".to_string(),
            now,
        )));
        self.refresh_perspectives();
    }

    /// Confirm, then delete the selected Perspective (16.5a: deletion is
    /// permanent, so it gets the destructive-confirm idiom).
    fn delete_selected_perspective(&self) {
        let imp = self.imp();
        let Some(list) = imp.sidebar_list.get() else {
            return;
        };
        let Some(row) = list.selected_row() else {
            return;
        };
        let index = row.index();
        if index <= 0 {
            return; // Default is not deletable
        }
        let Some((id, name)) = imp
            .perspectives
            .borrow()
            .get((index - 1) as usize)
            .map(|p| (p.id, p.name.clone()))
        else {
            return;
        };
        let body = format!("Delete the Perspective \u{201c}{name}\u{201d}? This cannot be undone.");
        let dialog = Alert::new(Some("Delete Perspective?"), Some(&body));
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
                log_worker_err(rt.block_on(worker.delete_perspective(id)));
                win.refresh_perspectives();
            }
        });
        dialog.present(Some(self));
    }

    /// Reload the sidebar from storage: Default on top, then saved Perspectives.
    pub(super) fn refresh_perspectives(&self) {
        let imp = self.imp();
        let (Some(pool), Some(list)) = (imp.pool.get(), imp.sidebar_list.get()) else {
            return;
        };
        let perspectives = pool
            .open()
            .ok()
            .and_then(|conn| list_perspectives(&conn).ok())
            .unwrap_or_default();

        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        list.append(&perspective_row("Default"));
        for p in &perspectives {
            list.append(&perspective_row(&p.name));
        }
        *imp.perspectives.borrow_mut() = perspectives;
    }

    pub(super) fn recompute_from(&self, earliest: usize) {
        self.imp().suppress.set(true);
        self.cascade(earliest);
        self.imp().suppress.set(false);
    }

    /// The facet-switch bench (`CONSERVATORY_BENCH=1`, docs/debugging.md): the
    /// §13 "facet selection-change to track-list repaint" cost measured on the
    /// real models at whatever scale the launched library is. One narrowing
    /// (facet id query + in-memory filter apply + aggregate) and the lift back
    /// to `[All]` (the worst case: every master row becomes visible), plus one
    /// master rebuild (the data-refresh path). The model work only; the frame
    /// paints the ~30 visible rows afterwards, off this clock. Reported to
    /// stderr; a no-op without the env var.
    pub(super) fn run_facet_bench(&self) {
        if std::env::var_os("CONSERVATORY_BENCH").is_none() {
            return;
        }
        let imp = self.imp();
        let (Some(pool), Some(leaf)) = (imp.pool.get(), imp.leaf.get()) else {
            return;
        };
        let Ok(conn) = pool.open() else {
            return;
        };
        let Some(sample) = facet_rows(&conn, FacetField::Genre, &[])
            .unwrap_or_default()
            .into_iter()
            .next()
            .map(|r| r.value)
        else {
            eprintln!("bench: no genre facet values to narrow with");
            return;
        };
        drop(conn);
        let filters = vec![FacetFilter {
            field: FacetField::Genre,
            values: vec![sample],
        }];
        // The downstream pane recompute the cascade also runs (two GROUP BYs
        // under the same filter here): part of the switch's total work, so
        // the report carries it alongside the leaf's share.
        {
            let conn = pool.open();
            if let Ok(conn) = conn {
                let t0 = std::time::Instant::now();
                let artist_rows =
                    facet_rows(&conn, FacetField::AlbumArtist, &filters).unwrap_or_default();
                let t1 = std::time::Instant::now();
                let album_rows = facet_rows(&conn, FacetField::Album, &filters).unwrap_or_default();
                let t2 = std::time::Instant::now();
                eprintln!(
                    "bench: pane recompute: artist {:?} ({} rows) + album {:?} ({} rows)",
                    t1 - t0,
                    artist_rows.len(),
                    t2 - t1,
                    album_rows.len()
                );
            }
        }
        let today = chrono::Utc::now().date_naive();
        eprintln!("bench: master rows = {}", leaf.store.n_items());
        for run in 0..5 {
            let t0 = std::time::Instant::now();
            let (facet_ids, query_ids, _) = query_leaf_ids(pool, &filters, "", today);
            let t1 = std::time::Instant::now();
            leaf.apply_filter(LeafFilter {
                facet_ids,
                query_ids,
            });
            let t2 = std::time::Instant::now();
            let (n, total) = leaf.aggregate();
            let t3 = std::time::Instant::now();
            eprintln!(
                "bench: narrow #{run}: id query {:?} + filter apply {:?} + aggregate {:?} ({} rows, {:.0}s)",
                t1 - t0,
                t2 - t1,
                t3 - t2,
                n,
                total
            );
        }
        let t0 = std::time::Instant::now();
        leaf.apply_filter(LeafFilter::default());
        let t1 = std::time::Instant::now();
        let (n, _) = leaf.aggregate();
        let t2 = std::time::Instant::now();
        eprintln!(
            "bench: lift to [All]: filter apply {:?} + aggregate {:?} ({} rows)",
            t1 - t0,
            t2 - t1,
            n
        );
        // A second lift tells first-time cost (filter priming, model warm-up)
        // from the steady-state insertion cost.
        let (facet_ids, query_ids, _) = query_leaf_ids(pool, &filters, "", today);
        leaf.apply_filter(LeafFilter {
            facet_ids,
            query_ids,
        });
        let t0 = std::time::Instant::now();
        leaf.apply_filter(LeafFilter::default());
        let t1 = std::time::Instant::now();
        eprintln!("bench: lift to [All] again: filter apply {:?}", t1 - t0);
        let t0 = std::time::Instant::now();
        self.reload_master();
        let t1 = std::time::Instant::now();
        eprintln!("bench: master rebuild {:?}", t1 - t0);

        // The legacy switch, simulated for comparison: the pre-#10 shape
        // re-projected every row per switch (the full `facet_tracks`) and
        // rebuilt fresh row objects into the store. Same two steps, timed
        // against this library.
        let t0 = std::time::Instant::now();
        let tracks = load_master(pool);
        let t1 = std::time::Instant::now();
        let legacy: gio::ListStore = gio::ListStore::new::<TrackRow>();
        let rows: Vec<TrackRow> = tracks.iter().map(TrackRow::new).collect();
        legacy.splice(0, 0, &rows);
        let t2 = std::time::Instant::now();
        eprintln!(
            "bench: legacy switch (projection {:?} + row rebuild {:?}) = {:?}",
            t1 - t0,
            t2 - t1,
            t2 - t0
        );
        drop(rows);
        drop(tracks);
        drop(legacy);

        // Leave the browse as populate_initial left it: everything visible.
        leaf.apply_filter(LeafFilter::default());
    }

    pub(super) fn populate_initial(&self) {
        self.imp().suppress.set(true);
        self.reload_master();
        self.cascade_pane0();
        self.cascade(0);
        self.imp().suppress.set(false);
    }

    /// The master-load half of a browse refresh: re-query the whole library
    /// into the leaf's master store (the only path that rebuilds it; issue
    /// #10). Startup runs it once, and every data-affecting refresh (edits,
    /// moves, imports, deletes) funnels through `populate_initial`, so facet
    /// and query switches never re-project the rows.
    fn reload_master(&self) {
        let imp = self.imp();
        let (Some(pool), Some(leaf)) = (imp.pool.get(), imp.leaf.get()) else {
            return;
        };
        leaf.set_master(&load_master(pool));
        imp.last_play_state.set(None);
        self.refresh_play_glyphs();
    }

    fn cascade_pane0(&self) {
        let imp = self.imp();
        let Some(pool) = imp.pool.get() else { return };
        let Ok(conn) = pool.open() else { return };
        let panes = imp.panes.borrow();
        let Some(first) = panes.first() else { return };
        let rows = facet_rows(&conn, first.field, &[]).unwrap_or_default();
        let total = rows.iter().map(|r| r.count).sum();
        first.set_rows(&rows, total);
    }

    /// The current effective facet filters across all panes (empty panes, i.e.
    /// `[All]`, contribute no constraint).
    fn current_filters(&self) -> Vec<FacetFilter> {
        self.imp()
            .panes
            .borrow()
            .iter()
            .filter_map(|pane| {
                let values = pane.effective_values();
                (!values.is_empty()).then_some(FacetFilter {
                    field: pane.field,
                    values,
                })
            })
            .collect()
    }

    /// Recompute the leaf from the current facet filters and filter-bar text,
    /// intersected (spec §3.4), and tint the bar when the grammar degraded.
    /// The narrowing is id sets over the master store (issue #10): the switch
    /// runs one id query per active surface and re-runs the in-memory filter,
    /// never the full row projection.
    pub(super) fn set_leaf(&self) {
        let imp = self.imp();
        let Some(leaf) = imp.leaf.get() else {
            return;
        };
        let query = imp
            .filter_entry
            .get()
            .map(|e| e.text().to_string())
            .unwrap_or_default();
        let today = chrono::Utc::now().date_naive();
        let filters = self.current_filters();
        let (facet_ids, query_ids, warnings) = match imp.pool.get() {
            Some(pool) => query_leaf_ids(pool, &filters, &query, today),
            None => (None, None, Vec::new()),
        };
        leaf.apply_filter(LeafFilter {
            facet_ids,
            query_ids,
        });
        // Cache the view aggregate for the status bar (Phase 11b) and refresh it.
        let aggregate = leaf.aggregate();
        imp.view_total.set(aggregate);
        self.refresh_status_aggregate();
        // A narrowing resets the selection, so re-derive the header Edit/Embed
        // sensitivity rather than trust the last signal (16.5b).
        self.refresh_edit_sensitivity();
        // Rows persist across a narrowing now (the master store), so the
        // playing glyph each row carries is already correct; the old
        // reset-and-reapply walk existed because every switch rebuilt the
        // rows (issue #10).
        if let Some(entry) = imp.filter_entry.get() {
            // The yellow tint alone said nothing about *what* degraded (16.5b):
            // the tooltip carries the parser's warnings while they exist, and
            // reverts to the grammar hint when the query is clean again.
            if warnings.is_empty() {
                entry.remove_css_class("filter-warn");
                entry.set_tooltip_text(Some(FILTER_GRAMMAR_TIP));
            } else {
                entry.add_css_class("filter-warn");
                entry.set_tooltip_text(Some(&warnings.join("\n")));
            }
        }
    }

    /// Recompute panes after `earliest` and the leaf, from the selections of
    /// panes `0..=earliest` (downstream panes reset to `[All]`).
    fn cascade(&self, earliest: usize) {
        let imp = self.imp();
        let Some(pool) = imp.pool.get() else { return };
        let Ok(conn) = pool.open() else { return };
        {
            let panes = imp.panes.borrow();
            if panes.is_empty() {
                return;
            }
            let last_upstream = earliest.min(panes.len() - 1);

            let mut filters = Vec::new();
            for pane in panes.iter().take(last_upstream + 1) {
                let values = pane.effective_values();
                if !values.is_empty() {
                    filters.push(FacetFilter {
                        field: pane.field,
                        values,
                    });
                }
            }

            for pane in panes.iter().skip(last_upstream + 1) {
                let rows = facet_rows(&conn, pane.field, &filters).unwrap_or_default();
                let total = rows.iter().map(|r| r.count).sum();
                pane.set_rows(&rows, total);
            }
        }

        // Leaf goes through the filter-bar path so the active grammar still
        // applies after a facet change.
        self.set_leaf();
    }
}

fn perspective_row(name: &str) -> gtk::ListBoxRow {
    let label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .build();
    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&label));
    row.set_tooltip_text(Some(name));
    row
}

/// A sidebar section header: the heading label with its actions inline on the
/// right, anchored to the section they act on (no floating toolbars — those
/// read as orphans in the flat idiom). The buttons arrive flat, quiet until
/// hovered.
fn sidebar_section_header(heading: &gtk::Label, actions: &[&gtk::Widget]) -> gtk::Box {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    header.set_margin_top(6);
    header.set_margin_bottom(2);
    header.set_margin_start(12);
    header.set_margin_end(6);
    header.append(heading);
    for action in actions {
        header.append(*action);
    }
    header
}
