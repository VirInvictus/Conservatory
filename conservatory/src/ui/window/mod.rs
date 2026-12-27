//! The faceted browse window (Phase 3b/3c). A `gtk::ApplicationWindow` subclass
//! (programmatic children, no `.ui`; plain GTK4 since Phase 26) holding the
//! read pool, the single-writer worker, the facet panes, the filter bar, the
//! Perspectives sidebar, and the leaf list. Phase 3c adds the always-on filter
//! bar (spec §3.4: the panes filter, the grammar searches, they intersect on
//! the leaf) and Perspectives: named saved searches in the sidebar, saved
//! through the worker and reloaded by re-parsing their text.
//!
//! Phase 6b-i turned the single-view window into the multi-view shell of spec
//! §2.3: the music browse is one page of a `gtk::Stack`, with a text
//! `gtk::StackSwitcher` in the flat no-buttons titlebar and Podcasts /
//! Audiobooks plugin pages (feature-gated, lazy on `::map`). A width watcher
//! collapses the switcher to a bottom bar beneath the persistent Now-bar on
//! narrow widths. A music-only build keeps a single-page stack with no
//! switcher chrome.

mod browse;
mod editing;
mod playback;
mod playlists;
mod preferences;
mod queue;
mod sound_prefs;

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use conservatory_core::db::{MediaKind, Perspective, ReadPool, WorkerHandle, spawn_worker};
use conservatory_core::{PlayerHandle, mover};
use vir_gtk::widgets::Alert;

#[cfg(any(feature = "podcasts", feature = "audiobooks"))]
use crate::playqueue::PlaylistIdsCell;
use crate::playqueue::PlaylistIdsFn;
use crate::ui::coalescing::CoalescingQueue;
use crate::ui::facet_pane::{FacetPane, build_pane};
use crate::ui::inspector::{Inspector, build_inspector};
use crate::ui::now_bar::{NowBar, build_now_bar};
use crate::ui::now_playing_full::{NowPlayingFull, build_now_playing_full};
use crate::ui::now_playing_panel::{NowPlayingPanel, build_now_playing_panel};
use crate::ui::queue_panel::{QueuePanel, build_queue_panel};
use crate::ui::track_list::{Leaf, build_leaf};
use browse::FILTER_GRAMMAR_TIP;

type Coalescer = CoalescingQueue<usize, Box<dyn FnMut(Vec<usize>)>>;

type FilterCoalescer = CoalescingQueue<(), Box<dyn FnMut(Vec<()>)>>;

mod imp {
    use super::*;
    use std::cell::{Cell, OnceCell, RefCell};
    use std::collections::HashMap;

    #[derive(Default)]
    pub struct ConservatoryWindow {
        pub pool: OnceCell<ReadPool>,
        pub panes: RefCell<Vec<FacetPane>>,
        pub leaf: OnceCell<Leaf>,
        pub coalescer: OnceCell<Coalescer>,
        pub filter_entry: OnceCell<gtk::SearchEntry>,
        pub filter_coalescer: OnceCell<FilterCoalescer>,
        pub sidebar_list: OnceCell<gtk::ListBox>,
        pub perspectives: RefCell<Vec<Perspective>>,
        pub suppress: Cell<bool>,
        // The volume to restore on un-mute (Phase 13e-ii, Ctrl+0); `None` when not
        // muted. Stored here rather than in the engine so the toggle is a pure GUI
        // convenience over the existing `set_volume`.
        pub pre_mute_volume: Cell<Option<i64>>,
        // Worker before runtime: on drop the handle closes the channel (the serve
        // loop exits cleanly) before the runtime it runs on is torn down.
        pub worker: OnceCell<WorkerHandle>,
        pub runtime: OnceCell<tokio::runtime::Runtime>,
        // Playback (Phase 4b-ii-a). `library_root` resolves the relative track
        // paths; `now_labels` maps the playing queue's track ids to title/artist
        // for the Now-bar; `last_shown` is the id the bar currently displays so
        // labels re-render only on change; `poll_source` is the 250 ms snapshot
        // timer, removed on close before the player shuts down.
        pub player: OnceCell<PlayerHandle>,
        pub library_root: OnceCell<PathBuf>,
        pub now_bar: OnceCell<NowBar>,
        pub poll_source: RefCell<Option<glib::SourceId>>,
        pub now_labels: RefCell<HashMap<i64, (String, String)>>,
        pub last_shown: Cell<Option<i64>>,
        // The queue slot currently displayed. Item-change detection keys on this
        // alongside `last_shown`: `track_id` alone is ambiguous (a track and an
        // episode can share an id), which left the drawer stale between songs.
        pub last_index: Cell<Option<usize>>,
        // The queue drawer (Phase 4b-ii-b). `queue_current` is the playing
        // position, shared with the panel's row factory for the highlight; the
        // window updates it from the snapshot and rebuilds the drawer.
        pub queue_panel: OnceCell<QueuePanel>,
        pub queue_current: OnceCell<Rc<Cell<Option<i64>>>>,
        // The bottom Now Playing drawer (v0.0.38): current-item metadata, the
        // future visualizer home. Refreshed on track change, toggled by the
        // Now-bar cover/title click, a header button, or Ctrl+I.
        pub now_playing: OnceCell<NowPlayingPanel>,
        /// Stage 3: the full Now Playing page, a view-stack page of its own.
        pub now_playing_full: OnceCell<NowPlayingFull>,
        /// The view the full page was opened from, so Escape can walk back
        /// to it rather than guessing at a default tab.
        pub view_before_full: RefCell<Option<String>>,
        pub inspector: OnceCell<Inspector>,
        // The status bar footer (Phase 11b, spec §3.2): `status_left` is the
        // playing track's technical line, `status_right` the active view's
        // (or selection's) "N tracks · playtime" aggregate. `last_play_state`
        // caches the (playing track id, paused) last applied to the leaf glyph
        // column, so the poll only walks the store when playback actually moves.
        pub status_left: OnceCell<gtk::Label>,
        pub status_right: OnceCell<gtk::Label>,
        pub last_play_state: Cell<Option<(Option<i64>, bool)>>,
        /// The window's authoritative shuffle flag. The engine snapshot is a
        /// ~100 ms-polled cache, so a toggle followed quickly by a double-click
        /// read a stale flag there and the play ran linearly ("shuffle doesn't
        /// work"); the window sets this itself at toggle and restore time.
        pub shuffle_on: Cell<bool>,
        // The stateful "stop after current" menu action (Phase 11d), held so the
        // poll can sync its checked state when the engine disarms at the boundary.
        pub stop_action: OnceCell<gio::SimpleAction>,
        // The playing track's static technical fields (format / sample-rate /
        // bitrate), cached on track change so the per-tick tech-line refresh
        // (which folds in the live mpv channel count) needs no DB read. `None`s
        // when nothing (or a non-track) is playing.
        pub tech_static: RefCell<(Option<String>, Option<i32>, Option<i32>)>,
        // The active view's (count, total seconds), cached on leaf populate so a
        // selection change can show the selection total without re-summing the
        // whole view.
        pub view_total: Cell<(usize, f64)>,
        // The top-level view stack (Phase 6b-i; plain gtk::Stack since 26k1):
        // Music first, plus the feature-gated Podcasts/Audiobooks plugin pages.
        // `Alt+1/2/3` switch its visible child by name.
        pub view_stack: OnceCell<gtk::Stack>,
        // The narrow-width chrome (26k1, replacing the AdwBreakpoint): the
        // header and the bottom switcher bar the size_allocate watcher toggles
        // at the 550px threshold, plus the cached side of the crossing so the
        // toggle fires only when the boundary is actually crossed. Gated like
        // the chrome itself: a music-only build has one tab and no switcher.
        #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
        pub chrome_header: OnceCell<gtk::Widget>,
        #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
        pub switcher_bar: OnceCell<gtk::Box>,
        #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
        pub narrow: Cell<bool>,
        // The toast host (Phase 13b; owned since Phase 26): brief, non-modal
        // confirmations for actions that would otherwise complete silently or
        // behind a modal "Done" dialog. An auto-hiding revealer over the content;
        // the pending hide is cancelled on re-show so a burst keeps the newest
        // message visible for its full window.
        pub toast_revealer: OnceCell<gtk::Revealer>,
        pub toast_label: OnceCell<gtk::Label>,
        pub toast_timeout: RefCell<Option<glib::SourceId>>,
        // The leaf right-click context menu (Phase 16a): a shared PopoverMenu
        // parented to the leaf ColumnView, and the row position last right-clicked
        // (so the "Play" verb starts from that row, not the selection anchor).
        pub track_menu: OnceCell<gtk::PopoverMenu>,
        pub context_row: Cell<Option<u32>>,
        // The facet-pane right-click menu (Phase 16a): a shared PopoverMenu
        // re-parented to the clicked pane's ColumnView (the panes differ), and the
        // pane index last right-clicked (its verbs act on that pane's narrowing).
        pub facet_menu: OnceCell<gtk::PopoverMenu>,
        pub context_pane: Cell<Option<usize>>,
        // The queue-drawer right-click menu (Phase 16a): parented to the (single,
        // stable) queue ListView, so no per-click re-parenting is needed.
        pub queue_menu: OnceCell<gtk::PopoverMenu>,
        // The Playlists sidebar section (Phase 16d-ii): the list widget and the
        // cached rows (parallel to `sidebar_list` / `perspectives`), plus the
        // dynamic "Add to Playlist" submenu of the track context menu, repopulated
        // from the static playlists whenever the playlist set changes.
        pub playlist_list: OnceCell<gtk::ListBox>,
        pub playlists: RefCell<Vec<conservatory_core::db::Playlist>>,
        pub add_to_playlist_menu: OnceCell<gio::Menu>,
        // The mixed-entry (1003) add-to-playlist surfaces for the other two
        // tabs: shared submenus rebuilt with the playlist set, plus the
        // selection readers the tab modules register at build time.
        pub episode_add_to_playlist_menu: OnceCell<gio::Menu>,
        pub book_add_to_playlist_menu: OnceCell<gio::Menu>,
        pub episode_playlist_ids: RefCell<Option<PlaylistIdsFn>>,
        pub book_playlist_ids: RefCell<Option<PlaylistIdsFn>>,
        // Music-only header controls (Phase 16f): stored so they can be hidden on
        // the Podcasts / Audiobooks tabs, where selection-editing and the track
        // properties inspector do not apply.
        pub header_edit_group: OnceCell<gtk::Box>,
        pub header_props_btn: OnceCell<gtk::Button>,
        // The running scrobble submitter's abort handle (Phase 9b), so a
        // Preferences change can tear it down and respawn with new settings.
        pub scrobble_submitter: RefCell<Option<tokio::task::AbortHandle>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ConservatoryWindow {
        const NAME: &'static str = "ConservatoryWindow";
        type Type = super::ConservatoryWindow;
        type ParentType = gtk::ApplicationWindow;
    }

    impl ObjectImpl for ConservatoryWindow {}
    impl WidgetImpl for ConservatoryWindow {
        // The AdwBreakpoint successor (26k1): watch the allocated width and
        // swap the header switcher for the bottom bar across the threshold.
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
            self.obj().update_narrow_chrome(width);
        }
    }
    impl WindowImpl for ConservatoryWindow {}
    impl ApplicationWindowImpl for ConservatoryWindow {}
}

glib::wrapper! {
    pub struct ConservatoryWindow(ObjectSubclass<imp::ConservatoryWindow>)
        @extends gtk::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gtk::gio::ActionGroup, gtk::gio::ActionMap, gtk::Accessible,
                    gtk::Buildable, gtk::ConstraintTarget, gtk::Native, gtk::Root,
                    gtk::ShortcutManager;
}

/// One sidebar row: a left-aligned, ellipsized name label. The tooltip carries
/// the full name, since the narrow sidebar ellipsizes long ones (16.5b).
/// A wall-clock-derived seed for the shuffle permutation (Phase 17b), mixing
/// seconds and nanoseconds so successive toggles differ. The same permutation is
/// sent to the engine and the DB, so the seed only lives here.
fn seed_now() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() << 20) ^ u64::from(d.subsec_nanos())
}

/// The width below which the header switcher yields to the bottom switcher
/// bar (26k1; the same 550 threshold the AdwBreakpoint used, in logical px).
/// Gated like its watcher: a music-only build has one tab and no switcher.
#[cfg(any(feature = "podcasts", feature = "audiobooks", test))]
const NARROW_WIDTH: i32 = 550;

impl ConservatoryWindow {
    pub fn new(
        app: &gtk::Application,
        db_path: Option<PathBuf>,
        library_root: Option<PathBuf>,
    ) -> Self {
        let win: Self = glib::Object::builder().property("application", app).build();
        win.set_title(Some("Conservatory"));
        win.set_default_size(1100, 700);
        if let Some(root) = library_root {
            let _ = win.imp().library_root.set(root);
        }
        win.build_contents(db_path);
        win
    }

    fn build_contents(&self, db_path: Option<PathBuf>) {
        let imp = self.imp();

        if let Some(path) = db_path.filter(|p| p.exists()) {
            // The single-writer worker comes up first: spawning it runs the
            // migrations (adding the perspectives table), so the read pool then
            // opens onto the migrated schema. The runtime drives the worker's
            // blocking task and the brief block_on writes from the GTK thread.
            if let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
            {
                let spawned = {
                    let _guard = rt.enter();
                    spawn_worker(path.clone())
                };
                if let Ok(worker) = spawned {
                    let _ = imp.worker.set(worker);
                    let _ = imp.runtime.set(rt);
                    // Stand up the player engine on the same runtime (Phase
                    // 4b-ii-a). A libmpv init failure leaves the player unset and
                    // the transport inert; browse still works.
                    if let (Some(rt), Some(worker)) = (imp.runtime.get(), imp.worker.get()) {
                        match conservatory_core::player::spawn(worker.clone(), rt.handle().clone())
                        {
                            Ok(player) => {
                                let _ = imp.player.set(player);
                            }
                            Err(e) => {
                                eprintln!("player engine unavailable; transport disabled: {e}")
                            }
                        }
                    }
                }
            }
            if let Ok(pool) = ReadPool::new(path, 3) {
                let _ = imp.pool.set(pool);
            }

            // Startup roll-forward recovery (docs/mover.md's contract; the
            // CLI gates every mutating verb behind it): drive any job a
            // crash left in_progress to a consistent state before the first
            // read, so browse shows the recovered library. A failed recovery
            // is surfaced with the CLI's escape-hatch message and browse
            // still comes up (the in-session path re-runs recovery before
            // any move, so nothing new is journaled on top of a wedged job).
            if let (Some(rt), Some(worker), Some(pool)) =
                (imp.runtime.get(), imp.worker.get(), imp.pool.get())
                && let Err(e) = rt.block_on(mover::recover(worker, pool))
            {
                eprintln!(
                    "startup move recovery failed: {e} (a stuck job? \
                     `conservatory-cli organize --jobs` lists it, \
                     `conservatory-cli organize --cancel-job <ID>` clears it)"
                );
            }

            // Serve MPRIS2 + the suspend inhibitor on the runtime (Phase 4c-i):
            // media keys, the GNOME overlay/lock screen, and don't-suspend-while-
            // playing. Torn down with the runtime at app exit.
            if let (Some(rt), Some(player), Some(pool)) =
                (imp.runtime.get(), imp.player.get(), imp.pool.get())
            {
                // The root resolves the album cover into mpris:artUrl (Phase 5d).
                let root = imp.library_root.get().cloned().unwrap_or_default();
                rt.spawn(conservatory_core::mpris::run(
                    player.clone(),
                    pool.clone(),
                    root,
                ));
            }

            // Sync the engine's scrobble state from [scrobble] and start the
            // background submitter if enabled (Phase 9b). Off by default, so this
            // is inert until the user turns it on in Preferences → Sync.
            self.refresh_scrobbling();
        }

        // The browse panes come from `config.toml [browse].panes` (Phase 10c),
        // resolved to facets (unknown keys dropped, capped at 5, default
        // hierarchy when empty). The cascade is already N-pane generic.
        let config = conservatory_core::config::load_default().unwrap_or_default();
        let panes: Vec<FacetPane> =
            conservatory_core::db::FacetField::panes_from_config(&config.browse.panes)
                .into_iter()
                .enumerate()
                .map(|(i, field)| {
                    let weak = self.downgrade();
                    build_pane(
                        field,
                        Rc::new(move |pos, x, y, cell| {
                            if let Some(win) = weak.upgrade() {
                                win.show_facet_context_menu(i, pos, x, y, cell);
                            }
                        }),
                    )
                })
                .collect();
        let weak = self.downgrade();
        let ctx_weak = weak.clone();
        let leaf = build_leaf(
            imp.library_root.get().cloned(),
            &config.browse.columns,
            config.browse.row_style,
            Rc::new(move |pos, x, y, cell| {
                if let Some(win) = ctx_weak.upgrade() {
                    win.show_track_context_menu(pos, x, y, cell);
                }
            }),
            Rc::new(move |pos, rating| {
                if let Some(win) = weak.upgrade() {
                    win.set_row_rating(pos, rating);
                }
            }),
        );

        // Facet panes in a row on top; the track table below (a draggable split,
        // the deadbeef-cui layout).
        let facet_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        facet_row.set_hexpand(true);
        for (i, pane) in panes.iter().enumerate() {
            if i > 0 {
                facet_row.append(&gtk::Separator::new(gtk::Orientation::Vertical));
            }
            facet_row.append(&pane.view);
        }

        let split = gtk::Paned::new(gtk::Orientation::Vertical);
        split.set_start_child(Some(&facet_row));
        split.set_end_child(Some(&leaf.stack));
        // Growth goes to the track list, never the facet panes: with both
        // resize flags set, a window that opens small (tiled beside another
        // window) and later grows hands the new height to the *facets*,
        // leaving the track list a sliver at the bottom. The facet row keeps
        // its set height; the user can still drag the divider.
        split.set_resize_start_child(false);
        split.set_resize_end_child(true);
        split.set_position(300);
        // Fill both axes so the browse grows into space freed by a collapsing
        // side / bottom revealer (see the expand-sink note on `body`).
        split.set_hexpand(true);
        split.set_vexpand(true);

        let sidebar = self.build_sidebar();
        let body = gtk::Paned::new(gtk::Orientation::Horizontal);
        body.set_start_child(Some(&sidebar));
        body.set_end_child(Some(&split));
        body.set_resize_start_child(false);
        body.set_shrink_start_child(false);
        body.set_position(190);
        // The browse body is the expand-sink: when a right-docked revealer (queue /
        // inspector) or the bottom Now Playing drawer collapses, its freed space
        // must flow back here, not sit empty. The whole container chain up to the
        // stack page must carry both expand flags or the browse parks at its
        // natural size in the top-left and the freed space reads as a dead gap.
        body.set_hexpand(true);
        body.set_vexpand(true);

        // The always-on filter bar (spec §3.4); Ctrl+F focuses it, no search mode.
        let filter = gtk::SearchEntry::builder()
            .placeholder_text("Filter: genre:ambient  rating:>=4  vl:Favourites")
            .tooltip_text(FILTER_GRAMMAR_TIP)
            .hexpand(true)
            .build();
        let filter_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        filter_bar.add_css_class("toolbar");
        filter_bar.append(&filter);

        // The persistent Now-bar transport (Phase 4b-ii-a), wired to the engine.
        let now_bar = build_now_bar(imp.player.get().cloned());

        // The slide-in queue drawer (Phase 4b-ii-b). The shared `current` cell
        // drives the playing-row highlight; a finished drag is delegated back.
        let queue_current: Rc<Cell<Option<i64>>> = Rc::new(Cell::new(None));
        let weak = self.downgrade();
        let on_reorder: Rc<dyn Fn(usize, usize)> = Rc::new(move |from, to| {
            if let Some(win) = weak.upgrade() {
                win.on_queue_reorder(from, to);
            }
        });
        let weak = self.downgrade();
        let on_queue_context: crate::ui::track_list::RowContextFn =
            Rc::new(move |pos, x, y, cell| {
                if let Some(win) = weak.upgrade() {
                    win.show_queue_context_menu(pos, x, y, cell);
                }
            });
        let queue_panel = build_queue_panel(queue_current.clone(), on_reorder, on_queue_context);

        // The right-docked track properties inspector (Phase 11a), the twin of
        // the queue drawer; collapsed until toggled.
        let inspector = build_inspector();

        // Body + the queue drawer + the inspector, side by side.
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        content.set_vexpand(true);
        content.set_hexpand(true);
        content.append(&body);
        content.append(&queue_panel.revealer);
        content.append(&inspector.revealer);

        // The Music view: the always-on filter bar over the body. The filter bar
        // lives *inside* the page (not as a global top bar) so it does not show
        // over the Podcasts tab (spec §2.3). This is the only layout change to
        // the music browse; its behaviour is unchanged.
        let music_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        music_page.set_hexpand(true);
        music_page.set_vexpand(true);
        music_page.append(&filter_bar);
        music_page.append(&content);

        // The top-level view stack (spec §2.2, §2.3; plain gtk::Stack since
        // 26k1, tabs are text-only per §2.4): Music first; the Podcasts (and
        // later Audiobooks) plugin pages are added, feature-gated, below. Set
        // to fill explicitly so the page never parks at its natural size and
        // the browse can grow into freed revealer space.
        let stack = gtk::Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        // Which sections this launch shows (Phase 16e): a runtime toggle over what
        // is compiled in. A disabled section adds no page; Music stays as the
        // fallback when nothing else is enabled, so the window is never empty.
        let podcasts_on = cfg!(feature = "podcasts") && config.sections.podcasts;
        let audiobooks_on = cfg!(feature = "audiobooks") && config.sections.audiobooks;
        let show_music = config.sections.music || (!podcasts_on && !audiobooks_on);
        if show_music {
            stack.add_titled(&music_page, Some("music"), "Music");
        }

        // The bottom Now Playing drawer (v0.0.38): built here so the toolbar
        // content can stack it above the Now-bar (it slides up from the bottom).
        let now_playing = build_now_playing_panel();
        // Stage 3 (19b-ii). A page of the view stack rather than a second
        // window: 1 -> 2 -> 3 reads as one surface expanding, and Escape
        // walks back down the same way it came.
        let now_playing_full = build_now_playing_full();

        // The slim flat headerbar (26k2, spec §2.4): a real titlebar with no
        // window buttons; closing is Ctrl+Q plus the compositor's own binds.
        let header = gtk::HeaderBar::new();
        header.set_show_title_buttons(false);

        // The header buttons grouped into clusters (Phase 13b) for visual
        // hierarchy: the panel-toggle trio (queue / props / info) reads as one
        // linked segment, the selection-edit pair (edit / embed) as another, and
        // the utility buttons (prefs / output / menu) sit apart on the far end.
        let queue_btn = gtk::Button::from_icon_name("view-list-symbolic");
        queue_btn.set_tooltip_text(Some("Show / hide the queue (Ctrl+U)"));
        let weak = self.downgrade();
        queue_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.toggle_queue();
            }
        });
        let props_btn = gtk::Button::from_icon_name("document-properties-symbolic");
        props_btn.set_tooltip_text(Some("Track properties (Ctrl+P)"));
        let weak = self.downgrade();
        props_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.toggle_inspector();
            }
        });
        let info_btn = gtk::Button::from_icon_name("dialog-information-symbolic");
        info_btn.set_tooltip_text(Some("Now Playing details (Ctrl+I)"));
        let weak = self.downgrade();
        info_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.toggle_now_playing();
            }
        });
        let panel_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        panel_group.add_css_class("linked");
        panel_group.append(&queue_btn);
        panel_group.append(&props_btn);
        panel_group.append(&info_btn);
        let _ = imp.header_props_btn.set(props_btn.clone());

        let prefs_btn = gtk::Button::from_icon_name("preferences-system-symbolic");
        prefs_btn.set_tooltip_text(Some("Preferences (Ctrl+comma)"));
        let weak = self.downgrade();
        prefs_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.open_preferences();
            }
        });
        // Utility cluster on the far right (right-to-left as packed): menu, output,
        // prefs, then the panel-toggle segment to their left.
        header.pack_end(&self.build_primary_menu());
        header.pack_end(&self.build_output_menu_button());
        header.pack_end(&prefs_btn);
        header.pack_end(&panel_group);

        let edit_btn = gtk::Button::from_icon_name("document-edit-symbolic");
        edit_btn.set_tooltip_text(Some("Edit selected tracks (Ctrl+E / Alt+Enter)"));
        let weak = self.downgrade();
        edit_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.prompt_bulk_edit();
            }
        });
        let embed_btn = gtk::Button::from_icon_name("document-save-symbolic");
        embed_btn.set_tooltip_text(Some(
            "Write library metadata into the selected audio files on disk",
        ));
        let weak = self.downgrade();
        embed_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.prompt_embed_tags();
            }
        });
        let edit_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        edit_group.add_css_class("linked");
        edit_group.append(&edit_btn);
        edit_group.append(&embed_btn);
        // Both verbs act on the selection, so they start insensitive and follow
        // it (16.5b); before this they silently no-opped with nothing selected.
        edit_group.set_sensitive(false);
        header.pack_start(&edit_group);
        let _ = imp.header_edit_group.set(edit_group);

        // The toolbar content is the view stack with the Now Playing drawer
        // stacked beneath it: the drawer slides up from the bottom of the content
        // area, above the persistent Now-bar (v0.0.38).
        let content_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content_box.append(&stack);
        content_box.append(&now_playing.revealer);

        // The status bar footer (Phase 11b, spec §3.2): the playing track's
        // technical line on the left, the active view's count + playtime on the
        // right. A thin bottom bar that sits directly above the Now-bar.
        let status_left = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .margin_start(12)
            .css_classes(["caption", "dim-label", "tech"])
            .build();
        // Ellipsized like the left side (16.5i): under the 550sp breakpoint the
        // two lines share one row, so neither may force the window wider.
        let status_right = gtk::Label::builder()
            .xalign(1.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .margin_end(12)
            .css_classes(["caption", "dim-label"])
            .build();
        let status_bar = gtk::CenterBox::builder()
            .margin_top(2)
            .margin_bottom(2)
            .css_classes(["status-bar"])
            .build();
        status_bar.set_start_widget(Some(&status_left));
        status_bar.set_end_widget(Some(&status_right));

        // The toast host (Phase 13b) wraps the main content area, so confirmations
        // float at the bottom of the browse, above the status / Now-bar chrome.
        let toast_label = gtk::Label::builder()
            .css_classes(["toast"])
            .wrap(true)
            .build();
        let toast_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_bottom(12)
            .can_target(false)
            .child(&toast_label)
            .build();
        let toast_overlay = gtk::Overlay::new();
        toast_overlay.set_child(Some(&content_box));
        toast_overlay.add_overlay(&toast_revealer);

        // The window body (a plain vertical box since 26k2, replacing
        // AdwToolbarView; the header is a real titlebar): content, then the
        // status bar above the Now-bar, which is the stable innermost bottom
        // bar (spec §2.3); the adaptive view-switcher bar sits *beneath* the
        // Now-bar (appended in `install_view_chrome`).
        self.set_titlebar(Some(&header));
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        toast_overlay.set_vexpand(true);
        body.append(&toast_overlay);
        body.append(&status_bar);
        body.append(&now_bar.root);

        // The Now-bar cover/title cluster toggles the drawer (the click handle).
        let click = gtk::GestureClick::new();
        let weak = self.downgrade();
        click.connect_released(move |_, _, _, _| {
            if let Some(win) = weak.upgrade() {
                win.toggle_now_playing();
            }
        });
        now_bar.left.add_controller(click);

        // The transport's spoken-word affordance opens the playing item's
        // playback settings right by play/pause: the episode's show settings,
        // or (16.5f) the playing book's per-book settings.
        let weak = self.downgrade();
        now_bar.podcast_btn.connect_clicked(move |btn| {
            if let Some(win) = weak.upgrade() {
                let kind = win.imp().player.get().map(|p| p.snapshot().kind);
                match kind {
                    Some(Some(MediaKind::Audiobook)) => win.open_playing_book_settings(btn),
                    _ => win.open_playing_show_settings(btn),
                }
            }
        });

        // Repeat toggle (Phase 17a): cycle Off → All → One, apply to the engine,
        // and persist to `audio_state`; also bound to Ctrl+R.
        let weak = self.downgrade();
        now_bar.repeat_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.cycle_repeat();
            }
        });

        // Shuffle toggle (Phase 17b): reorder the upcoming queue in place, apply to
        // the engine, and persist to `audio_state`; also bound to Ctrl+K.
        let weak = self.downgrade();
        now_bar.shuffle_btn.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.toggle_shuffle();
            }
        });

        // The plugin pages (lazily built) plus the shared multi-view chrome
        // (switcher in the header, the adaptive bottom switcher bar, the
        // breakpoint), which exists only when a second view is compiled in. A
        // music-only build (`--no-default-features`) keeps a single-page stack
        // with no switcher: visually unchanged.
        #[cfg(feature = "podcasts")]
        if podcasts_on {
            self.attach_podcasts_view(&stack);
        }
        #[cfg(feature = "audiobooks")]
        if audiobooks_on {
            self.attach_audiobooks_view(&stack);
        }
        // The view chrome (switcher / bottom bar / breakpoint) is only useful when
        // more than one tab is actually showing this launch.
        #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
        if podcasts_on || audiobooks_on {
            self.install_view_chrome(&stack, &header, &body);
        }

        self.set_child(Some(&body));
        stack.add_named(&now_playing_full.root, Some("nowplaying-full"));
        let _ = imp.view_stack.set(stack);
        let _ = imp.toast_revealer.set(toast_revealer);
        let _ = imp.toast_label.set(toast_label);

        // Music-only header controls follow the active tab (Phase 16f): only
        // compiled when a second tab exists (a music-only build never switches).
        #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
        if let Some(view_stack) = imp.view_stack.get() {
            let weak = self.downgrade();
            view_stack.connect_visible_child_notify(move |_| {
                if let Some(win) = weak.upgrade() {
                    win.update_header_for_view();
                }
            });
            self.update_header_for_view();
        }

        *imp.panes.borrow_mut() = panes;
        let _ = imp.leaf.set(leaf);
        let _ = imp.filter_entry.set(filter.clone());
        let _ = imp.now_bar.set(now_bar);
        let weak = self.downgrade();
        now_playing.expand.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.open_now_playing_full();
            }
        });
        let weak = self.downgrade();
        now_playing_full.back.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.close_now_playing_full();
            }
        });
        let _ = imp.now_playing.set(now_playing);
        let _ = imp.now_playing_full.set(now_playing_full);
        let _ = imp.inspector.set(inspector);
        let _ = imp.status_left.set(status_left);
        let _ = imp.status_right.set(status_right);
        let _ = imp.queue_current.set(queue_current);
        self.install_queue_keys(&queue_panel.list);
        self.install_view_keys();
        self.install_queue_context_menu(&queue_panel.list);
        self.install_file_drop();
        let _ = imp.queue_panel.set(queue_panel);

        // Double-click / Enter on a track plays the visible list from that row
        // (spec §3.6, the deadbeef idiom).
        if let Some(leaf) = imp.leaf.get() {
            let weak = self.downgrade();
            leaf.column_view.connect_activate(move |_, pos| {
                if let Some(win) = weak.upgrade() {
                    win.on_track_activated(pos);
                }
            });

            // Refresh the properties inspector (Phase 11a) as the selection
            // moves; a no-op while the panel is closed.
            let weak = self.downgrade();
            leaf.selection.connect_selection_changed(move |_, _, _| {
                if let Some(win) = weak.upgrade() {
                    win.refresh_inspector();
                    win.refresh_status_aggregate();
                    win.refresh_edit_sensitivity();
                }
            });

            // Ctrl+Enter appends the selection (plain Enter / double-click
            // replaces, via `connect_activate` above).
            let append = gtk::ShortcutController::new();
            let weak = self.downgrade();
            append.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string("<Control>Return"),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade() {
                        win.queue_append_selection();
                    }
                    glib::Propagation::Stop
                })),
            ));
            // Ctrl+E and Alt+Enter open the bulk-edit dialog over the selection
            // (spec §3.5; Alt+Enter since the 1.0 hands-on pass retired the
            // click-to-edit cell gesture so double-click stays play).
            let weak = self.downgrade();
            append.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string("<Control>e"),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade() {
                        win.prompt_bulk_edit();
                    }
                    glib::Propagation::Stop
                })),
            ));
            let weak = self.downgrade();
            append.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string("<Alt>Return"),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade() {
                        win.prompt_bulk_edit();
                    }
                    glib::Propagation::Stop
                })),
            ));
            leaf.column_view.add_controller(append);

            // The right-click context menus (Phase 16a): actions + the shared
            // PopoverMenus for the leaf and the facet panes.
            self.install_track_context_menu();
            self.install_facet_context_menu();
        }

        // Window-scoped feedback actions (16.5c): the self-contained tab
        // modules (podcasts / audiobooks) reach the toast overlay and the
        // queue drawer through the widget tree (`activate_action("win.…")`)
        // without holding a window reference.
        let toast_action = gio::SimpleAction::new("toast", Some(glib::VariantTy::STRING));
        let weak = self.downgrade();
        toast_action.connect_activate(move |_, param| {
            if let (Some(win), Some(msg)) = (weak.upgrade(), param.and_then(|p| p.str())) {
                win.toast(msg);
            }
        });
        self.add_action(&toast_action);
        let reload_queue = gio::SimpleAction::new("reload-queue", None);
        let weak = self.downgrade();
        reload_queue.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.reload_queue_panel();
            }
        });
        self.add_action(&reload_queue);

        // The debounced cascade: a burst of selection changes flushes once,
        // recomputing from the earliest changed pane.
        let weak = self.downgrade();
        let coalescer: Coalescer = CoalescingQueue::new(
            Duration::from_millis(120),
            Duration::from_secs(2),
            Box::new(move |batch: Vec<usize>| {
                if let (Some(win), Some(earliest)) = (weak.upgrade(), batch.into_iter().min()) {
                    win.recompute_from(earliest);
                }
            }),
        );
        let _ = imp.coalescer.set(coalescer);

        // The filter bar debounces the same way; a flush just re-narrows the leaf
        // (the panes are unaffected by the grammar).
        let weak = self.downgrade();
        let filter_coalescer: FilterCoalescer = CoalescingQueue::new(
            Duration::from_millis(180),
            Duration::from_secs(2),
            Box::new(move |_: Vec<()>| {
                if let Some(win) = weak.upgrade() {
                    win.set_leaf();
                }
            }),
        );
        let _ = imp.filter_coalescer.set(filter_coalescer);

        for (i, pane) in imp.panes.borrow().iter().enumerate() {
            let weak = self.downgrade();
            pane.selection.connect_selection_changed(move |_, _, _| {
                if let Some(win) = weak.upgrade() {
                    win.on_pane_changed(i);
                }
            });
            // Double-click / Enter on a facet value plays its filtered set
            // (Phase 13e-i, deadbeef-cui activate-to-play).
            let weak = self.downgrade();
            pane.column_view.connect_activate(move |_, _| {
                if let Some(win) = weak.upgrade() {
                    win.on_facet_activated(i);
                }
            });
        }

        let weak = self.downgrade();
        filter.connect_search_changed(move |_| {
            if let Some(win) = weak.upgrade()
                && let Some(c) = win.imp().filter_coalescer.get()
            {
                c.add(());
            }
        });

        self.install_filter_shortcut(&filter);

        // Poll the player snapshot to refresh the Now-bar (a sampled transport
        // display; ~4×/s is plenty). The SourceId is removed on close.
        if imp.player.get().is_some() {
            let weak = self.downgrade();
            let id =
                glib::timeout_add_local(Duration::from_millis(250), move || match weak.upgrade() {
                    Some(win) => {
                        win.refresh_now_bar();
                        win.refresh_queue_highlight();
                        win.refresh_play_glyphs();
                        glib::ControlFlow::Continue
                    }
                    None => glib::ControlFlow::Break,
                });
            *imp.poll_source.borrow_mut() = Some(id);
        }

        // Teardown order on close: stop the poll (so no tick hits a dead handle),
        // then shut down + join the player (its terminal flush block_on's the
        // worker, still alive), then the worker/runtime drop as the window is
        // finalized.
        let weak = self.downgrade();
        self.connect_close_request(move |_| {
            if let Some(win) = weak.upgrade() {
                let imp = win.imp();
                if let Some(id) = imp.poll_source.borrow_mut().take() {
                    id.remove();
                }
                if let Some(player) = imp.player.get() {
                    player.shutdown();
                }
                // A manually-parented PopoverMenu must be unparented before the
                // window finalizes, or GTK warns about a disposed widget with a
                // parent (Phase 16a).
                if let Some(menu) = imp.track_menu.get() {
                    menu.unparent();
                }
                if let Some(menu) = imp.facet_menu.get() {
                    menu.unparent();
                }
                if let Some(menu) = imp.queue_menu.get() {
                    menu.unparent();
                }
            }
            glib::Propagation::Proceed
        });

        if imp.pool.get().is_some() {
            self.populate_initial();
            self.refresh_perspectives();
            self.refresh_playlists();
            self.run_facet_bench();
        }
        // Debug mode (Phase 14): a one-shot RSS sample once the library is loaded,
        // then a periodic sampler, so `--debug` can be checked against the spec §13
        // memory budget. No-ops when debug mode is off.
        conservatory_core::debug::log_memory("library-loaded");
        if let Some(rt) = imp.runtime.get() {
            conservatory_core::debug::spawn_memory_sampler(rt.handle());
        }
        // Apply the persisted equalizer so it is active from the first track
        // (Phase 5.5b-ii).
        self.apply_persisted_eq();
        // Apply the persisted DSP / output config so they are active from the
        // first track (Phase 5.5c-ii). The playback defaults (ReplayGain / gapless)
        // are not pushed here: they are resolved per-queue via `playback_config`.
        self.apply_persisted_audio();
        // Load the saved queue paused at the cursor (Phase 4b-ii-c).
        self.resume_saved_queue();
    }

    /// Present a simple error dialog (used for the file-move failure path).
    fn error_dialog(&self, title: &str, body: &str) {
        let dialog = Alert::new(Some(title), Some(body));
        dialog.add_response("ok", "OK");
        dialog.present(Some(self));
    }

    /// Show a brief, non-modal confirmation (Phase 13b; owned revealer since
    /// Phase 26). A no-op before the overlay is built (it is set at the end of
    /// `build_contents`). Newest wins: the pending hide is cancelled so a burst
    /// of toasts keeps the last message up for its full four seconds.
    fn toast(&self, message: &str) {
        let imp = self.imp();
        let (Some(revealer), Some(label)) = (imp.toast_revealer.get(), imp.toast_label.get())
        else {
            return;
        };
        label.set_label(message);
        revealer.set_reveal_child(true);
        if let Some(id) = imp.toast_timeout.take() {
            id.remove();
        }
        let weak = self.downgrade();
        let id = glib::timeout_add_local_once(Duration::from_secs(4), move || {
            if let Some(win) = weak.upgrade() {
                win.imp().toast_timeout.replace(None);
                if let Some(revealer) = win.imp().toast_revealer.get() {
                    revealer.set_reveal_child(false);
                }
            }
        });
        imp.toast_timeout.replace(Some(id));
    }

    /// Add the lazily-built Podcasts page to the view stack (Phase 6b-i). The
    /// shared multi-view chrome (switcher, bottom bar, breakpoint) is built once
    /// by [`install_view_chrome`], so this only owns the page. Compiled only with
    /// the `podcasts` feature.
    #[cfg(feature = "podcasts")]
    fn attach_podcasts_view(&self, stack: &gtk::Stack) {
        // Lazy construction (spec §2.3): the page's child is built on its first
        // `::map`, not eagerly at startup, so switching to it is what pays for
        // it. Reads go through the pool; triage actions write through the worker
        // (dispatched on the runtime, the GUI write idiom). The host is a plain
        // box (the adw::Bin successor, 26k1); the view is appended exactly once.
        let podcasts_host = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let built = Cell::new(false);
        let weak = self.downgrade();
        podcasts_host.connect_map(move |host| {
            if built.replace(true) {
                return;
            }
            if let Some(win) = weak.upgrade() {
                let imp = win.imp();
                if let (Some(pool), Some(worker), Some(rt)) =
                    (imp.pool.get().cloned(), imp.worker.get(), imp.runtime.get())
                {
                    let episode_menu = gio::Menu::new();
                    let _ = imp.episode_add_to_playlist_menu.set(episode_menu.clone());
                    let cell: PlaylistIdsCell = Rc::new(std::cell::RefCell::new(None));
                    imp.episode_playlist_ids.borrow_mut().replace({
                        let cell = cell.clone();
                        Rc::new(move || cell.borrow().as_ref().map(|f| f()).unwrap_or_default())
                    });
                    let view = crate::ui::podcasts::build_podcasts_view(
                        pool,
                        worker.clone(),
                        rt.handle().clone(),
                        imp.player.get().cloned(),
                        imp.library_root.get().cloned(),
                        Some(episode_menu),
                        cell,
                    );
                    // The shared submenus were last rebuilt at startup, before
                    // this lazily-built tab existed; fill the fresh menu now.
                    win.rebuild_add_to_playlist_menu();
                    view.set_hexpand(true);
                    view.set_vexpand(true);
                    host.append(&view);
                }
            }
        });
        stack.add_titled(&podcasts_host, Some("podcasts"), "Podcasts");
    }

    /// Add the lazily-built Audiobooks page to the view stack (Phase 7b-i), the
    /// `attach_podcasts_view` mirror. The cover shelf + detail pane are built on
    /// first `::map`; the shared chrome is [`install_view_chrome`]'s job. Compiled
    /// only with the `audiobooks` feature.
    #[cfg(feature = "audiobooks")]
    fn attach_audiobooks_view(&self, stack: &gtk::Stack) {
        let books_host = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let built = Cell::new(false);
        let weak = self.downgrade();
        books_host.connect_map(move |host| {
            if built.replace(true) {
                return;
            }
            if let Some(win) = weak.upgrade() {
                let imp = win.imp();
                if let (Some(pool), Some(worker), Some(rt)) =
                    (imp.pool.get().cloned(), imp.worker.get(), imp.runtime.get())
                {
                    let book_menu = gio::Menu::new();
                    let _ = imp.book_add_to_playlist_menu.set(book_menu.clone());
                    let cell: PlaylistIdsCell = Rc::new(std::cell::RefCell::new(None));
                    imp.book_playlist_ids.borrow_mut().replace({
                        let cell = cell.clone();
                        Rc::new(move || cell.borrow().as_ref().map(|f| f()).unwrap_or_default())
                    });
                    let view = crate::ui::audiobooks::build_audiobooks_view(
                        pool,
                        worker.clone(),
                        rt.handle().clone(),
                        imp.player.get().cloned(),
                        imp.library_root.get().cloned(),
                        Some(book_menu),
                        cell,
                    );
                    win.rebuild_add_to_playlist_menu();
                    view.set_hexpand(true);
                    view.set_vexpand(true);
                    host.append(&view);
                }
            }
        });
        stack.add_titled(&books_host, Some("audiobooks"), "Audiobooks");
    }

    /// Build the shared multi-view chrome (Phase 6b-i): the header view switcher,
    /// the adaptive bottom switcher bar, and the narrow breakpoint. Installed once
    /// when *any* second view (podcasts or audiobooks) is compiled in; a music-only
    /// build (`--no-default-features`) keeps a single-page stack with no switcher.
    #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
    fn install_view_chrome(&self, stack: &gtk::Stack, header: &gtk::HeaderBar, body: &gtk::Box) {
        // The header switcher (a text-only gtk::StackSwitcher since 26k1, the
        // spec §2.4 posture).
        let switcher = gtk::StackSwitcher::builder().stack(stack).build();
        header.set_title_widget(Some(&switcher));

        // The adaptive bottom bar: hidden when wide, shown beneath the Now-bar
        // when narrow (the spec §2.3 stacking call). A second switcher on the
        // same stack, centered in its own bar.
        let bar_switcher = gtk::StackSwitcher::builder()
            .stack(stack)
            .halign(gtk::Align::Center)
            .build();
        let switcher_bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .halign(gtk::Align::Center)
            .margin_top(4)
            .margin_bottom(4)
            .visible(false)
            .build();
        switcher_bar.append(&bar_switcher);
        body.append(&switcher_bar);

        // The width watcher (the AdwBreakpoint successor): size_allocate feeds
        // update_narrow_chrome, which swaps header for bar across 550px.
        let imp = self.imp();
        let _ = imp.chrome_header.set(header.clone().upcast());
        let _ = imp.switcher_bar.set(switcher_bar);
    }

    /// Swap the header (and its switcher) for the bottom switcher bar when the
    /// window is narrower than the threshold, and back (26k1; the exact
    /// behavior of the AdwBreakpoint it replaces). Only touches visibility on
    /// a boundary crossing, so steady-state allocations cost two loads.
    #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
    fn update_narrow_chrome(&self, width: i32) {
        let imp = self.imp();
        let (Some(header), Some(bar)) = (imp.chrome_header.get(), imp.switcher_bar.get()) else {
            return;
        };
        let narrow = is_narrow(width);
        if imp.narrow.replace(narrow) == narrow {
            return;
        }
        header.set_visible(!narrow);
        bar.set_visible(narrow);
    }

    /// `Alt+1/2/3` switch the top-level view (spec §2.3; the tab-view `Alt+N`
    /// convention, leaving `Ctrl+N` free for the 6b-ii triage lists).
    fn install_view_keys(&self) {
        let controller = gtk::ShortcutController::new();
        controller.set_scope(gtk::ShortcutScope::Global);
        for n in 1u8..=3 {
            let weak = self.downgrade();
            controller.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(&format!("<Alt>{n}")),
                Some(gtk::CallbackAction::new(move |_, _| {
                    if let Some(win) = weak.upgrade()
                        && let Some(name) = view_page_name(n)
                    {
                        win.switch_view(name);
                    }
                    glib::Propagation::Stop
                })),
            ));
        }
        self.add_controller(controller);
    }

    /// Switch to a named view if it exists (a no-op for a page not compiled in,
    /// e.g. `Alt+2` in a music-only build).
    fn switch_view(&self, name: &str) {
        if let Some(stack) = self.imp().view_stack.get()
            && stack.child_by_name(name).is_some()
        {
            stack.set_visible_child_name(name);
        }
    }

    /// Show the music-only header controls (Edit / Embed tags / Properties) on the
    /// Music tab and hide them on Podcasts / Audiobooks, where selection editing
    /// and the track-properties inspector do not apply (Phase 16f). Only built when
    /// a second tab is compiled in (a music-only build never switches views).
    #[cfg(any(feature = "podcasts", feature = "audiobooks"))]
    fn update_header_for_view(&self) {
        let imp = self.imp();
        let is_music = imp
            .view_stack
            .get()
            .and_then(|s| s.visible_child_name())
            .map(|n| n == "music")
            .unwrap_or(true);
        if let Some(g) = imp.header_edit_group.get() {
            g.set_visible(is_music);
        }
        if let Some(b) = imp.header_props_btn.get() {
            b.set_visible(is_music);
        }
        // The status bar's right side follows the tab (16.5i): Music keeps its
        // live view aggregate; the other tabs report coarse counts, recomputed
        // on each switch (two cheap pool reads; the reads are core-owned).
        if is_music {
            self.refresh_status_aggregate();
        } else if let (Some(stack), Some(label), Some(pool)) =
            (imp.view_stack.get(), imp.status_right.get(), imp.pool.get())
        {
            let name = stack.visible_child_name().unwrap_or_default();
            let text = match (name.as_str(), pool.open()) {
                ("podcasts", Ok(conn)) => conservatory_core::db::podcast_sidebar_counts(&conn)
                    .map(|c| crate::statusbar::podcast_status(c.inbox, c.queue, c.played))
                    .unwrap_or_default(),
                ("audiobooks", Ok(conn)) => conservatory_core::db::list_book_rows(&conn)
                    .map(|rows| {
                        let finished = rows.iter().filter(|r| r.finished).count();
                        crate::statusbar::book_status(rows.len(), finished)
                    })
                    .unwrap_or_default(),
                _ => String::new(),
            };
            label.set_text(&text);
        }
    }

    /// The keyboard-shortcuts reference (Phase 13e-iii, `F1`; hand-rolled plain
    /// GTK since Phase 26). The curated table lives in `ui/shortcuts.rs`.
    fn show_shortcuts_window(&self) {
        crate::ui::shortcuts::present(self);
    }

    /// The header primary menu (Phase 11d): the transport conveniences that are
    /// keyboard-first but want a visible home (spec §3.1). Registers the backing
    /// window actions and returns the `MenuButton`.
    fn build_primary_menu(&self) -> gtk::MenuButton {
        // Stop-after-current: a stateful toggle (rendered with a checkmark).
        let stop = gio::SimpleAction::new_stateful("stop-after-current", None, &false.to_variant());
        let weak = self.downgrade();
        stop.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.toggle_stop_after_current();
            }
        });
        self.add_action(&stop);
        let _ = self.imp().stop_action.set(stop);

        let jump = gio::SimpleAction::new("jump-to-current", None);
        let weak = self.downgrade();
        jump.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.jump_to_current();
            }
        });
        self.add_action(&jump);

        // Keyboard Shortcuts (Phase 13e-iii): also bound to F1.
        let shortcuts = gio::SimpleAction::new("show-shortcuts", None);
        let weak = self.downgrade();
        shortcuts.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.show_shortcuts_window();
            }
        });
        self.add_action(&shortcuts);

        // About (16.5b): the GNOME-convention dialog, version from the crate.
        let about = gio::SimpleAction::new("show-about", None);
        let weak = self.downgrade();
        about.connect_activate(move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.show_about_dialog();
            }
        });
        self.add_action(&about);

        let menu = gio::Menu::new();
        menu.append(Some("Stop After Current"), Some("win.stop-after-current"));
        menu.append(Some("Jump to Current Track"), Some("win.jump-to-current"));
        let help = gio::Menu::new();
        help.append(Some("Keyboard Shortcuts"), Some("win.show-shortcuts"));
        help.append(Some("About Conservatory"), Some("win.show-about"));
        menu.append_section(None, &help);

        gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Menu")
            .menu_model(&menu)
            .build()
    }

    /// The About dialog (16.5b; plain GTK since Phase 26): version from the
    /// crate, GPL-3.0-or-later (the librubberband chain, spec §11), repo link.
    fn show_about_dialog(&self) {
        let about = gtk::AboutDialog::builder()
            .program_name("Conservatory")
            .logo_icon_name("audio-x-generic")
            .version(env!("CARGO_PKG_VERSION"))
            .authors(vec!["Brandon LaRocque"])
            .license_type(gtk::License::Gpl30)
            .website("https://github.com/VirInvictus/Conservatory")
            .comments(
                "Calibre for audio: a library manager and player for music, \
                 podcasts, and audiobooks that owns its files.",
            )
            .modal(true)
            .build();
        about.set_transient_for(Some(self));
        about.present();
    }
}

/// Map an `Alt+N` view-switch key to the stack page name (spec §2.3). `None`
/// for an out-of-range key. Switching to a page that is not compiled in is a
/// no-op (handled in `switch_view`), so this stays a pure key→name mapping.
fn view_page_name(n: u8) -> Option<&'static str> {
    match n {
        1 => Some("music"),
        2 => Some("podcasts"),
        3 => Some("audiobooks"),
        _ => None,
    }
}

/// Pure crossing test for the narrow-chrome watcher.
#[cfg(any(feature = "podcasts", feature = "audiobooks", test))]
fn is_narrow(width: i32) -> bool {
    width <= NARROW_WIDTH
}

#[cfg(test)]
mod tests {
    use super::{is_narrow, view_page_name};

    #[test]
    fn narrow_crossing_matches_the_old_breakpoint() {
        assert!(is_narrow(320));
        assert!(is_narrow(550)); // MaxWidth 550 was inclusive
        assert!(!is_narrow(551));
        assert!(!is_narrow(1100));
    }

    #[test]
    fn view_keys_map_to_page_names() {
        assert_eq!(view_page_name(1), Some("music"));
        assert_eq!(view_page_name(2), Some("podcasts"));
        assert_eq!(view_page_name(3), Some("audiobooks"));
        assert_eq!(view_page_name(0), None);
        assert_eq!(view_page_name(4), None);
    }
}
