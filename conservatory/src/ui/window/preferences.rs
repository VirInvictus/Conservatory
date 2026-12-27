//! The Preferences window: General, Library, and Sync pages.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;

use conservatory_core::db::FacetField;
use conservatory_core::{Config, ImportMode, ScrobbleService};

use super::ConservatoryWindow;
use crate::ui::rows;

impl ConservatoryWindow {
    /// (Re)sync scrobbling from `[scrobble]` (Phase 9b/9c): tell the engine whether
    /// to enqueue completed plays, and (re)start the background submitter. Called
    /// at startup and whenever Preferences → Sync changes. The outbox is
    /// local-first, so the engine enqueues whenever scrobbling is enabled even
    /// before a token is stored; the submitter only runs once a token/session is
    /// present, and drains the backlog then. Both ListenBrainz and Last.fm are
    /// wired; Last.fm additionally needs its app key + secret in `[scrobble]`.
    pub(super) fn refresh_scrobbling(&self) {
        let imp = self.imp();
        let config = conservatory_core::config::load_default().unwrap_or_default();
        let service = ScrobbleService::parse(&config.scrobble.service);
        // The Last.fm app credentials (config-backed); moved into the task below.
        let lastfm_key = config.scrobble.lastfm_api_key.clone();
        let lastfm_secret = config.scrobble.lastfm_api_secret.clone();

        // Gate the engine's enqueue on the enabled flag.
        if let Some(player) = imp.player.get() {
            player.set_scrobble(config.scrobble.enabled.then_some(service));
        }

        // Tear down any running submitter; a fresh one starts below if enabled.
        if let Some(handle) = imp.scrobble_submitter.borrow_mut().take() {
            handle.abort();
        }
        if !config.scrobble.enabled {
            return;
        }
        let (Some(rt), Some(worker), Some(pool)) =
            (imp.runtime.get(), imp.worker.get(), imp.pool.get())
        else {
            return;
        };
        let worker = worker.clone();
        let pool = pool.clone();
        let join = rt.spawn(async move {
            // Best-effort creds (the podcast idiom): no secret service or no
            // stored token just leaves the submitter idle; enqueued listens wait.
            let Ok(store) = conservatory_core::CredentialStore::secret_service().await else {
                tracing::info!("scrobble: no secret service; submitter idle");
                return;
            };
            let token = match store.get(service.token_ref()).await {
                Ok(Some(t)) => t,
                _ => {
                    tracing::info!("scrobble: no token stored; submitter idle until one is set");
                    return;
                }
            };
            match service {
                ScrobbleService::ListenBrainz => {
                    let client = conservatory_core::scrobble::ListenBrainzClient::new(token);
                    let _ = conservatory_core::scrobble::run(worker, pool, service, client).await;
                }
                ScrobbleService::Lastfm => {
                    // `token` is the stored session key; Last.fm also needs the
                    // config app credentials. Missing either leaves it idle.
                    let (Some(key), Some(secret)) = (lastfm_key, lastfm_secret) else {
                        tracing::info!(
                            "scrobble: no Last.fm app key/secret in [scrobble]; submitter idle"
                        );
                        return;
                    };
                    let client = conservatory_core::scrobble::LastfmClient::new(key, secret, token);
                    let _ = conservatory_core::scrobble::run(worker, pool, service, client).await;
                }
            }
        });
        *imp.scrobble_submitter.borrow_mut() = Some(join.abort_handle());
    }

    /// Open the Preferences window (Phase 5.5b-ii / 10b; a plain modal window
    /// over owned pages since 26i). The General + Library pages edit
    /// `config.toml` (the 10a loader); the Sound page hosts the 10-band graphic
    /// equalizer plus the ReplayGain / DSP / output groups, which persist to the
    /// DB singletons. Built fresh each open from the stored state.
    pub(super) fn open_preferences(&self) {
        // The config-backed pages (Phase 10b) edit config.toml, not the library
        // DB, so Preferences must open even before a library exists. Gating the
        // whole window on a live read pool is what left the gear dead on a first
        // `cargo run` with no library.db yet: `imp.pool` was unset, so this
        // returned early and nothing opened. The Sound page (DB-backed EQ / DSP)
        // is attached separately below, only when a library is open.
        let stack = gtk::Stack::new();
        let config = Rc::new(RefCell::new(
            conservatory_core::config::load_default().unwrap_or_default(),
        ));
        stack.add_titled(
            &self.build_general_page(&config),
            Some("general"),
            "General",
        );
        stack.add_titled(
            &self.build_library_page(&config),
            Some("library"),
            "Library",
        );
        stack.add_titled(&self.build_sync_page(&config), Some("sync"), "Sync");
        let switcher = gtk::StackSwitcher::builder()
            .stack(&stack)
            .halign(gtk::Align::Center)
            .margin_top(10)
            .build();
        let column = gtk::Box::new(gtk::Orientation::Vertical, 10);
        column.append(&switcher);
        column.append(&stack);
        let dialog = gtk::Window::builder()
            .title("Preferences")
            .transient_for(self)
            .modal(true)
            .default_width(640)
            .default_height(560)
            .child(&column)
            .build();
        crate::ui::close_on_escape(&dialog);
        {
            let config = config.clone();
            let weak = self.downgrade();
            dialog.connect_close_request(move |_| {
                if let Err(e) = conservatory_core::config::save_default(&config.borrow()) {
                    tracing::warn!("saving config failed: {e}");
                }
                // Apply the [scrobble] change now that the config is on disk: sync
                // the engine's enqueue flag and (re)start the submitter (Phase 9b).
                if let Some(win) = weak.upgrade() {
                    win.refresh_scrobbling();
                }
                glib::Propagation::Proceed
            });
        }

        // The Sound page (10-band EQ + ReplayGain / DSP / output) reads and
        // writes the library DB and drives the live player, so it appears only
        // when a library is open; with none, Preferences is the three config
        // pages above.
        self.attach_sound_page(&stack, &dialog);

        dialog.present();
    }

    /// The library root, import mode and enabled sections. The dialog writes
    /// them to config.toml on close, ready for the next launch.
    pub(super) fn build_general_page(&self, config: &Rc<RefCell<Config>>) -> gtk::ScrolledWindow {
        let (page, content) = pref_page();

        // The dialog edits config.toml on disk; the running app keeps its
        // startup snapshot, so every config-backed setting is next-launch.
        let lib_group = rows::group(
            Some("Library"),
            Some("These settings take effect on the next launch."),
        );

        let current = config.borrow().library.root.clone();
        let choose = gtk::Button::with_label("Choose…");
        let (root_row, root_sub) = rows::action_row(
            "Library root",
            Some(
                &current
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(none)".to_string()),
            ),
            Some(choose.upcast_ref()),
        );
        {
            let config = config.clone();
            let weak = self.downgrade();
            choose.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                let chooser = gtk::FileDialog::new();
                chooser.set_title("Choose library root");
                let config = config.clone();
                let root_sub = root_sub.clone();
                chooser.select_folder(Some(&win), gtk::gio::Cancellable::NONE, move |res| {
                    if let Ok(file) = res
                        && let Some(path) = file.path()
                    {
                        root_sub.set_label(&path.display().to_string());
                        config.borrow_mut().library.root = Some(path);
                    }
                });
            });
        }
        lib_group.add(&root_row);

        let (import_row, import) = rows::combo_row(
            "Import mode",
            Some("Copy leaves originals; Move consumes them"),
            &["Copy", "Move"],
        );
        import.set_selected(import_mode_index(config.borrow().library.import_mode));
        {
            let config = config.clone();
            import.connect_selected_notify(move |r| {
                config.borrow_mut().library.import_mode = import_mode_from_index(r.selected());
            });
        }
        lib_group.add(&import_row);

        content.append(lib_group.widget());

        // Sections (Phase 16e): which media tabs to show. Disabling one skips
        // building its tab and starting its subsystem at the next launch. The
        // Podcasts / Audiobooks toggles appear only when those plugins are compiled
        // in (a music-only build shows just Music).
        let sections_group = rows::group(
            Some("Sections"),
            Some("Which media tabs to show. Takes effect on the next launch."),
        );
        let (music_row, music_sw) = rows::switch_row("Music", None);
        music_sw.set_active(config.borrow().sections.music);
        {
            let config = config.clone();
            music_sw.connect_active_notify(move |s| {
                config.borrow_mut().sections.music = s.is_active();
            });
        }
        sections_group.add(&music_row);
        #[cfg(feature = "podcasts")]
        {
            let (podcasts_row, podcasts_sw) = rows::switch_row("Podcasts", None);
            podcasts_sw.set_active(config.borrow().sections.podcasts);
            let config = config.clone();
            podcasts_sw.connect_active_notify(move |s| {
                config.borrow_mut().sections.podcasts = s.is_active();
            });
            sections_group.add(&podcasts_row);
        }
        #[cfg(feature = "audiobooks")]
        {
            let (audiobooks_row, audiobooks_sw) = rows::switch_row("Audiobooks", None);
            audiobooks_sw.set_active(config.borrow().sections.audiobooks);
            let config = config.clone();
            audiobooks_sw.connect_active_notify(move |s| {
                config.borrow_mut().sections.audiobooks = s.is_active();
            });
            sections_group.add(&audiobooks_row);
        }
        content.append(sections_group.widget());

        page
    }

    /// The Sync preferences page (Phase 9b): the `[scrobble]` section. Enable
    /// scrobbling and pick the service (config-backed, applied on dialog close via
    /// `refresh_scrobbling`); the ListenBrainz token is stored in libsecret, never
    /// config.toml, and validated against the service. Last.fm's own connect flow
    /// arrives at Phase 9c.
    fn build_sync_page(&self, config: &Rc<RefCell<Config>>) -> gtk::ScrolledWindow {
        let (page, content) = pref_page();

        let group = rows::group(
            Some("Listening history (scrobbling)"),
            Some(
                "Submit completed music tracks and podcast episodes to a history service. \
                 Off by default and local-first: nothing is sent until you enable it, and a \
                 completed play is queued on your machine first so a listen is never lost. \
                 Applies on close.",
            ),
        );

        let (enable_row, enable) = rows::switch_row("Enable scrobbling", None);
        enable.set_active(config.borrow().scrobble.enabled);
        {
            let config = config.clone();
            enable.connect_active_notify(move |s| {
                config.borrow_mut().scrobble.enabled = s.is_active();
            });
        }
        group.add(&enable_row);

        let services = ["ListenBrainz", "Last.fm"];
        let (service_row, service) = rows::combo_row("Service", None, &services);
        service.set_selected(
            match ScrobbleService::parse(&config.borrow().scrobble.service) {
                ScrobbleService::ListenBrainz => 0,
                ScrobbleService::Lastfm => 1,
            },
        );
        {
            let config = config.clone();
            service.connect_selected_notify(move |c| {
                let svc = if c.selected() == 1 {
                    "lastfm"
                } else {
                    "listenbrainz"
                };
                config.borrow_mut().scrobble.service = svc.to_string();
            });
        }
        group.add(&service_row);
        content.append(group.widget());

        // The ListenBrainz token (stored in libsecret). Validate resolves the user
        // name so a bad paste is caught before a play is ever scrobbled.
        let lb_group = rows::group(
            Some("ListenBrainz"),
            Some(
                "Paste your user token from listenbrainz.org/profile, then Validate. \
                 Leave the field blank and Validate to check the token already stored.",
            ),
        );
        let (token_row, token) = rows::entry_row(Some("User token"), None, Some(""), None);
        lb_group.add(&token_row);

        let status = gtk::Label::new(None);
        status.add_css_class("caption");
        status.add_css_class("dim-label");
        status.set_halign(gtk::Align::Start);
        status.set_wrap(true);
        status.set_margin_start(4);

        let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        btns.set_margin_top(4);
        let validate = gtk::Button::with_label("Validate & save");
        let clear = gtk::Button::with_label("Clear");
        btns.append(&validate);
        btns.append(&clear);
        lb_group.add(&btns);
        lb_group.add(&status);
        content.append(lb_group.widget());

        {
            let weak = self.downgrade();
            let token = token.clone();
            let status = status.clone();
            validate.connect_clicked(move |btn| {
                let Some(win) = weak.upgrade() else { return };
                let Some(rt) = win.imp().runtime.get() else {
                    return;
                };
                let entered = token.text().trim().to_string();
                btn.set_sensitive(false);
                status.set_text("Validating…");
                // A blank field validates the stored token; a filled one stores it
                // first, then validates.
                let handle = rt.spawn(async move {
                    let store = conservatory_core::CredentialStore::secret_service()
                        .await
                        .map_err(|e| e.to_string())?;
                    let key = ScrobbleService::ListenBrainz.token_ref();
                    let tok = if entered.is_empty() {
                        store
                            .get(key)
                            .await
                            .map_err(|e| e.to_string())?
                            .ok_or_else(|| "No token entered or stored.".to_string())?
                    } else {
                        store.set(key, &entered).await.map_err(|e| e.to_string())?;
                        entered
                    };
                    let client = conservatory_core::scrobble::ListenBrainzClient::new(tok);
                    client.validate_token().await.map_err(|e| e.to_string())
                });
                let status = status.clone();
                let btn = btn.clone();
                glib::spawn_future_local(async move {
                    let msg = match handle.await {
                        Ok(Ok(Some(user))) => format!("Token saved. Validated as {user}."),
                        Ok(Ok(None)) => "Invalid token.".to_string(),
                        Ok(Err(e)) => format!("Could not validate: {e}"),
                        Err(_) => "Validation task failed.".to_string(),
                    };
                    status.set_text(&msg);
                    btn.set_sensitive(true);
                });
            });
        }
        {
            let weak = self.downgrade();
            let token = token.clone();
            let status = status.clone();
            clear.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                let Some(rt) = win.imp().runtime.get() else {
                    return;
                };
                let handle = rt.spawn(async move {
                    let store = conservatory_core::CredentialStore::secret_service()
                        .await
                        .map_err(|e| e.to_string())?;
                    store
                        .delete(ScrobbleService::ListenBrainz.token_ref())
                        .await
                        .map_err(|e| e.to_string())
                });
                let token = token.clone();
                let status = status.clone();
                glib::spawn_future_local(async move {
                    match handle.await {
                        Ok(Ok(())) => {
                            token.set_text("");
                            status.set_text("Token cleared.");
                        }
                        Ok(Err(e)) => status.set_text(&format!("Could not clear: {e}")),
                        Err(_) => status.set_text("Clear task failed."),
                    }
                });
            });
        }

        // The Last.fm group (Phase 9c). The app key + secret are config-backed
        // (spec §14 / roadmap: not baked into the binary), so they live in
        // config.toml; the per-user session key comes from the web-auth flow and
        // is stored in libsecret. Connect fetches a request token and opens the
        // browser to approve; Finish exchanges the approved token for a session.
        let lf_group = rows::group(
            Some("Last.fm"),
            Some(
                "Add your Last.fm API key and shared secret to the [scrobble] section of \
                 config.toml, then Connect. Connect opens last.fm in your browser to approve \
                 access; return here and click Finish to store your session.",
            ),
        );

        let lf_status = gtk::Label::new(None);
        lf_status.add_css_class("caption");
        lf_status.add_css_class("dim-label");
        lf_status.set_halign(gtk::Align::Start);
        lf_status.set_wrap(true);
        lf_status.set_margin_start(4);

        let lf_btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        lf_btns.set_margin_top(4);
        let connect = gtk::Button::with_label("Connect Last.fm");
        let finish = gtk::Button::with_label("Finish");
        let disconnect = gtk::Button::with_label("Disconnect");
        finish.set_sensitive(false); // enabled after a successful Connect
        lf_btns.append(&connect);
        lf_btns.append(&finish);
        lf_btns.append(&disconnect);
        lf_group.add(&lf_btns);
        lf_group.add(&lf_status);
        content.append(lf_group.widget());

        // Without the app credentials in config.toml, guide the user and keep
        // Connect disabled (there is nothing to sign a request with).
        let has_lf_creds = {
            let c = config.borrow();
            c.scrobble.lastfm_api_key.is_some() && c.scrobble.lastfm_api_secret.is_some()
        };
        if !has_lf_creds {
            lf_status.set_text(
                "Add lastfm_api_key and lastfm_api_secret to [scrobble] in config.toml to enable Last.fm.",
            );
            connect.set_sensitive(false);
        }

        // The request token, shared between Connect (fetch) and Finish (exchange).
        let pending = Rc::new(RefCell::new(None::<String>));

        {
            let weak = self.downgrade();
            let config = config.clone();
            let status = lf_status.clone();
            let finish = finish.clone();
            let pending = pending.clone();
            connect.connect_clicked(move |btn| {
                let Some(win) = weak.upgrade() else { return };
                let Some(rt) = win.imp().runtime.get() else {
                    return;
                };
                let (Some(key), Some(secret)) = ({
                    let c = config.borrow();
                    (
                        c.scrobble.lastfm_api_key.clone(),
                        c.scrobble.lastfm_api_secret.clone(),
                    )
                }) else {
                    status.set_text("Missing Last.fm app credentials in config.toml.");
                    return;
                };
                btn.set_sensitive(false);
                status.set_text("Requesting a token…");
                let handle = rt.spawn(async move {
                    let client =
                        conservatory_core::scrobble::LastfmClient::new(key, secret, String::new());
                    let token = client.get_token().await.map_err(|e| e.to_string())?;
                    Ok::<(String, String), String>((token.clone(), client.auth_url(&token)))
                });
                let status = status.clone();
                let finish = finish.clone();
                let pending = pending.clone();
                let btn = btn.clone();
                let win = win.clone();
                glib::spawn_future_local(async move {
                    match handle.await {
                        Ok(Ok((token, url))) => {
                            *pending.borrow_mut() = Some(token);
                            // Open the approval page in the user's browser.
                            gtk::UriLauncher::new(&url).launch(
                                Some(&win),
                                gio::Cancellable::NONE,
                                |_| {},
                            );
                            status.set_text("Approve access in your browser, then click Finish.");
                            finish.set_sensitive(true);
                            btn.set_sensitive(true);
                        }
                        Ok(Err(e)) => {
                            status.set_text(&format!("Could not start Last.fm connect: {e}"));
                            btn.set_sensitive(true);
                        }
                        Err(_) => {
                            status.set_text("Connect task failed.");
                            btn.set_sensitive(true);
                        }
                    }
                });
            });
        }
        {
            let weak = self.downgrade();
            let config = config.clone();
            let status = lf_status.clone();
            let pending = pending.clone();
            finish.connect_clicked(move |btn| {
                let Some(win) = weak.upgrade() else { return };
                let Some(rt) = win.imp().runtime.get() else {
                    return;
                };
                let Some(token) = pending.borrow().clone() else {
                    status.set_text("Click Connect first.");
                    return;
                };
                let (Some(key), Some(secret)) = ({
                    let c = config.borrow();
                    (
                        c.scrobble.lastfm_api_key.clone(),
                        c.scrobble.lastfm_api_secret.clone(),
                    )
                }) else {
                    status.set_text("Missing Last.fm app credentials in config.toml.");
                    return;
                };
                btn.set_sensitive(false);
                status.set_text("Finishing…");
                let handle = rt.spawn(async move {
                    let client =
                        conservatory_core::scrobble::LastfmClient::new(key, secret, String::new());
                    let (session_key, name) = client
                        .get_session(&token)
                        .await
                        .map_err(|e| e.to_string())?;
                    let store = conservatory_core::CredentialStore::secret_service()
                        .await
                        .map_err(|e| e.to_string())?;
                    store
                        .set(ScrobbleService::Lastfm.token_ref(), &session_key)
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok::<String, String>(name)
                });
                let status = status.clone();
                let btn = btn.clone();
                let pending = pending.clone();
                glib::spawn_future_local(async move {
                    match handle.await {
                        Ok(Ok(name)) => {
                            *pending.borrow_mut() = None;
                            let who = if name.is_empty() {
                                String::new()
                            } else {
                                format!(" as {name}")
                            };
                            status.set_text(&format!(
                                "Connected{who}. Enable scrobbling above and pick Last.fm."
                            ));
                            btn.set_sensitive(false);
                        }
                        Ok(Err(e)) => {
                            status.set_text(&format!("Could not finish: {e}"));
                            btn.set_sensitive(true);
                        }
                        Err(_) => {
                            status.set_text("Finish task failed.");
                            btn.set_sensitive(true);
                        }
                    }
                });
            });
        }
        {
            let weak = self.downgrade();
            let status = lf_status.clone();
            disconnect.connect_clicked(move |_| {
                let Some(win) = weak.upgrade() else { return };
                let Some(rt) = win.imp().runtime.get() else {
                    return;
                };
                let handle = rt.spawn(async move {
                    let store = conservatory_core::CredentialStore::secret_service()
                        .await
                        .map_err(|e| e.to_string())?;
                    store
                        .delete(ScrobbleService::Lastfm.token_ref())
                        .await
                        .map_err(|e| e.to_string())
                });
                let status = status.clone();
                glib::spawn_future_local(async move {
                    match handle.await {
                        Ok(Ok(())) => status.set_text("Disconnected."),
                        Ok(Err(e)) => status.set_text(&format!("Could not disconnect: {e}")),
                        Err(_) => status.set_text("Disconnect task failed."),
                    }
                });
            });
        }

        page
    }

    /// Browse pane and track column settings, available in every build.
    pub(super) fn build_library_page(&self, config: &Rc<RefCell<Config>>) -> gtk::ScrolledWindow {
        let (page, content) = pref_page();

        // Browse panes (Phase 10c): five ordered slots, each a facet field or
        // "(none)". The non-empty slots, top to bottom, become `[browse].panes`.
        let browse_group = rows::group(
            Some("Browse panes"),
            Some(
                "Choose up to five browse columns, top to bottom. Takes effect on the next launch.",
            ),
        );
        let mut items: Vec<&str> = vec!["(none)"];
        items.extend(FacetField::ALL.iter().map(|f| f.title()));
        let current = FacetField::panes_from_config(&config.borrow().browse.panes);
        let mut combo_rows = Vec::with_capacity(5);
        for slot in 0..5 {
            let (row, dropdown) = rows::combo_row(&format!("Pane {}", slot + 1), None, &items);
            let selected = current
                .get(slot)
                .and_then(|f| FacetField::ALL.iter().position(|x| x == f))
                .map(|i| i as u32 + 1)
                .unwrap_or(0);
            dropdown.set_selected(selected);
            browse_group.add(&row);
            combo_rows.push(dropdown);
        }
        let combo_rows = Rc::new(combo_rows);
        for row in combo_rows.iter() {
            let config = config.clone();
            let combo_rows = combo_rows.clone();
            row.connect_selected_notify(move |_| {
                let panes: Vec<String> = combo_rows
                    .iter()
                    .filter_map(|r| {
                        r.selected()
                            .checked_sub(1)
                            .and_then(|k| FacetField::ALL.get(k as usize))
                            .map(|f| f.as_key().to_string())
                    })
                    .collect();
                config.borrow_mut().browse.panes = panes;
            });
        }
        content.append(browse_group.widget());

        // Browse columns (Phase 18b): a switch per catalog column; the enabled
        // ones, in catalog order, become `[browse].columns`. Reordering is a
        // follow-on (the config accepts any order; this editor toggles visibility).
        let columns_group = rows::group(
            Some("Browse columns"),
            Some("Choose which columns the track list shows. Takes effect on the next launch."),
        );
        let enabled: std::collections::HashSet<String> =
            config.borrow().browse.columns.iter().cloned().collect();
        let switches: Vec<(&'static str, gtk::Switch)> = crate::ui::track_list::COLUMN_CATALOG
            .iter()
            .map(|(id, title)| {
                let (row, switch) = rows::switch_row(title, None);
                switch.set_active(enabled.contains(*id));
                columns_group.add(&row);
                (*id, switch)
            })
            .collect();
        let switches = Rc::new(switches);
        for (_, row) in switches.iter() {
            let config = config.clone();
            let switches = switches.clone();
            row.connect_active_notify(move |_| {
                // Rebuild in catalog order from the active switches.
                let cols: Vec<String> = switches
                    .iter()
                    .filter(|(_, r)| r.is_active())
                    .map(|(id, _)| id.to_string())
                    .collect();
                config.borrow_mut().browse.columns = cols;
            });
        }
        // Row scannability (the post-0.3.0 follow-on): none (the clean default)
        // / a faint row line / subtle zebra striping on the track list. Joins
        // the Browse columns group; it is a leaf-look option like them.
        let (row_style_row, row_style) = rows::combo_row(
            "Row lines",
            Some("Faint separators or zebra shading in the track list"),
            &["None", "Line", "Zebra"],
        );
        row_style.set_selected(config.borrow().browse.row_style as u32);
        {
            let config = config.clone();
            row_style.connect_selected_notify(move |r| {
                config.borrow_mut().browse.row_style = match r.selected() {
                    1 => conservatory_core::config::RowStyle::Line,
                    2 => conservatory_core::config::RowStyle::Zebra,
                    _ => conservatory_core::config::RowStyle::None,
                };
            });
        }
        columns_group.add(&row_style_row);
        content.append(columns_group.widget());

        page
    }
}

/// One Preferences page (Phase 26i): a scrolling column of `rows::Group`s.
/// The scroller goes into the page stack; groups append to the returned box.
pub(super) fn pref_page() -> (gtk::ScrolledWindow, gtk::Box) {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&content)
        .build();
    (scroller, content)
}

/// The import-mode `ComboRow` index for an [`ImportMode`] (Copy = 0, Move = 1),
/// and its inverse (Phase 10b). The one non-trivial config-row projection.
pub(super) fn import_mode_index(mode: ImportMode) -> u32 {
    match mode {
        ImportMode::Copy => 0,
        ImportMode::Move => 1,
    }
}

pub(super) fn import_mode_from_index(index: u32) -> ImportMode {
    match index {
        1 => ImportMode::Move,
        _ => ImportMode::Copy,
    }
}

#[cfg(test)]
mod tests {
    use super::{ImportMode, import_mode_from_index, import_mode_index};

    #[test]
    #[ignore = "requires a GTK display"]
    fn preferences_show_active_library_settings() {
        use super::{Config, ConservatoryWindow, Rc, RefCell, glib, gtk};
        use gtk::prelude::*;

        fn label_texts(widget: &gtk::Widget, labels: &mut Vec<String>) {
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                labels.push(label.text().to_string());
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                label_texts(&widget, labels);
                child = widget.next_sibling();
            }
        }

        gtk::init().unwrap();
        let window: ConservatoryWindow = glib::Object::new();
        let config = Rc::new(RefCell::new(Config::default()));
        let general = window.build_general_page(&config);
        let library = window.build_library_page(&config);
        let mut labels = Vec::new();
        label_texts(general.upcast_ref(), &mut labels);
        label_texts(library.upcast_ref(), &mut labels);
        for active in ["Library root", "Import mode", "Sections", "Browse panes"] {
            assert!(labels.iter().any(|label| label == active), "{active}");
        }
        for hidden in [
            "Music path template",
            "Embed tags on edit",
            "Default unknown genre",
            "Library subfolder",
            "Max concurrent downloads",
            "Path template",
            "Default speed",
            "Smart Speed",
            "Voice Boost",
        ] {
            assert!(!labels.iter().any(|label| label == hidden), "{hidden}");
        }
    }

    #[test]
    fn import_mode_index_round_trips() {
        for mode in [ImportMode::Copy, ImportMode::Move] {
            assert_eq!(import_mode_from_index(import_mode_index(mode)), mode);
        }
        // Out-of-range index degrades to the safe Copy default.
        assert_eq!(import_mode_from_index(99), ImportMode::Copy);
    }
}
