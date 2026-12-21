//! Persisted user configuration (spec §10, Phase 10a).
//!
//! The file holds the library root, import mode, browse layout, enabled tabs
//! and scrobbling settings. The older music template, tag write-back, genre,
//! podcast and audiobook defaults still round-trip for compatibility.
//!
//! Audio state stays in the SQLite singletons (`audio_state`, `eq_state`).
//! The Sound page changes those records and applies settings to the engine.
//!
//! Every section uses `#[serde(default)]`, so a partial or absent file loads to
//! the documented defaults and a round-trip is lossless. Loading a missing file
//! yields `Config::default()`; only a present-but-malformed file is an error.
//! The module is glib-free so it stays CLI-testable (spec §2.2).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::{Error, Result};
use crate::mover::MoveMode;
use crate::path_template::{DEFAULT_AUDIOBOOK_TEMPLATE, DEFAULT_MUSIC_TEMPLATE};

/// The whole `config.toml`. Sections default independently.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub library: LibraryConfig,
    pub genre: GenreConfig,
    pub podcasts: PodcastsConfig,
    pub audiobooks: AudiobooksConfig,
    pub browse: BrowseConfig,
    pub sections: SectionsConfig,
    pub scrobble: ScrobbleConfig,
}

/// `[sections]`: which media tabs are enabled (Phase 16e). Disabling a section
/// hides its tab and, at the next launch, skips building it entirely: no page is
/// added and its subsystem is never started (the lazy `::map` init never runs), so
/// a disabled section costs nothing at runtime. This is a runtime toggle over what
/// is *compiled in*, distinct from the compile-time plugin features (§2.2): those
/// decide what is in the binary, this decides what a given launch shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SectionsConfig {
    pub music: bool,
    pub podcasts: bool,
    pub audiobooks: bool,
}

impl Default for SectionsConfig {
    fn default() -> Self {
        Self {
            music: true,
            podcasts: true,
            audiobooks: true,
        }
    }
}

/// `[library]`: the managed root and import mode, plus preserved older keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    /// The managed library root. Defaults to `~/Conservatory` (§16.14, settled
    /// 2026-08-05: the Calibre idiom of an owned directory at the home root,
    /// chosen over `~/Music/Conservatory` and its `Music/Conservatory/Music`
    /// stutter). `None` only when `$HOME` is unset (the GTK binary then has no
    /// library to browse, exactly as before a default existed).
    pub root: Option<PathBuf>,
    /// Preserved music template key (spec §10).
    pub path_template: String,
    /// Copy (leave originals) or move (consume them) on import.
    pub import_mode: ImportMode,
    /// Preserved tag write-back key (spec §10).
    pub embed_tags_on_edit: bool,
}

/// `[genre]`: preserved shelf-genre fallback key (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenreConfig {
    pub default_unknown: String,
}

/// `[podcasts]`: preserved download defaults (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PodcastsConfig {
    pub library_subdir: String,
    pub max_concurrent_downloads: u32,
}

/// `[audiobooks]`: preserved import and playback defaults (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudiobooksConfig {
    pub library_subdir: String,
    pub path_template: String,
    pub default_speed: f64,
    pub smart_speed: bool,
    pub voice_boost: bool,
}

/// `[browse]`: the facet-pane layout (spec §3.2). The pane field expressions in
/// left-to-right order; 1 to 5 panes. The configurable builder is Phase 10c;
/// 10a just persists and round-trips the list, seeded with the current default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowseConfig {
    pub panes: Vec<String>,
    /// The leaf columns, left-to-right, by catalog id (Phase 18b). Default is
    /// the true deadbeef look (no per-row cover column; the covers live in the
    /// inspector panel and the Now-bar), flipped from the pre-18b fixed set by
    /// the 0.5.0 polish pass. Unknown / duplicate ids are skipped when the leaf
    /// is built (the forgiving idiom).
    pub columns: Vec<String>,
    /// Scannability aid for the leaf (the post-`0.3.0` follow-on): a faint row
    /// line or subtle zebra shading between track rows. The browse ships fully
    /// clean, so the default is [`RowStyle::None`]; leaf only (the facet panes
    /// are short navigation lists).
    pub row_style: RowStyle,
}

/// The leaf's scannability posture, the serde-facing `"none"` / `"line"` /
/// `"zebra"`. They are alternative answers to the same preference, so one enum,
/// never both at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowStyle {
    #[default]
    None,
    Line,
    Zebra,
}

impl RowStyle {
    /// The CSS class stamped on the leaf when this style is active (`None`
    /// carries no class, so the default browse renders exactly as before).
    pub fn css_class(self) -> Option<&'static str> {
        match self {
            RowStyle::None => None,
            RowStyle::Line => Some("row-lines"),
            RowStyle::Zebra => Some("zebra-rows"),
        }
    }
}

/// The default leaf column order (the [`BrowseConfig::columns`] default and the
/// catalog's canonical baseline). Shared so the config default and the GUI editor
/// agree on the baseline.
pub fn default_columns() -> Vec<String> {
    [
        "glyph", "artist", "album", "genre", "title", "duration", "rating",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// `[scrobble]`: optional, off-by-default listening-history sync (spec §14
/// carve-out, Phase 9). The user token is **not** stored here; it lives in
/// libsecret, keyed per service (`ScrobbleService::token_ref`). With `enabled =
/// false` (the default) the whole subsystem is inert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrobbleConfig {
    pub enabled: bool,
    /// `"listenbrainz"` (default) | `"lastfm"`. Parsed forgivingly by
    /// `ScrobbleService::parse`; an unknown value degrades to ListenBrainz.
    pub service: String,
    /// Phase 9c: the Last.fm application key + shared secret. Deliberately
    /// config-backed (not baked into the binary), so each user registers their
    /// own API account. Absent (the default) means Last.fm cannot be used until
    /// the user fills these in; the per-user session key still lives in
    /// libsecret, never here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lastfm_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lastfm_api_secret: Option<String>,
}

impl Default for ScrobbleConfig {
    fn default() -> Self {
        // Spec §10 [scrobble] defaults: off, ListenBrainz.
        Self {
            enabled: false,
            service: "listenbrainz".to_string(),
            lastfm_api_key: None,
            lastfm_api_secret: None,
        }
    }
}

/// Import disposition, the serde-facing `"copy"` / `"move"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Copy,
    Move,
}

impl ImportMode {
    /// Map to the mover's disposition (the engine-side type).
    pub fn to_move_mode(self) -> MoveMode {
        match self {
            ImportMode::Copy => MoveMode::Copy,
            ImportMode::Move => MoveMode::Move,
        }
    }
}

impl Default for LibraryConfig {
    fn default() -> Self {
        // Spec §10 [library] defaults.
        Self {
            root: default_library_root(),
            path_template: DEFAULT_MUSIC_TEMPLATE.to_string(),
            import_mode: ImportMode::Copy,
            embed_tags_on_edit: true,
        }
    }
}

/// The default managed root, `~/Conservatory` (§16.14). Resolved through
/// `$HOME` directly, the same way [`config_path`] finds `~/.config`, so the
/// loader stays glib-free and CLI-testable.
fn default_library_root() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Conservatory"))
}

impl Default for GenreConfig {
    fn default() -> Self {
        Self {
            default_unknown: "Unknown".to_string(),
        }
    }
}

impl Default for PodcastsConfig {
    fn default() -> Self {
        Self {
            library_subdir: "Podcasts".to_string(),
            max_concurrent_downloads: 3,
        }
    }
}

impl Default for AudiobooksConfig {
    fn default() -> Self {
        Self {
            library_subdir: "Audiobooks".to_string(),
            path_template: DEFAULT_AUDIOBOOK_TEMPLATE.to_string(),
            default_speed: 1.0,
            smart_speed: true,
            voice_boost: false,
        }
    }
}

impl Default for BrowseConfig {
    fn default() -> Self {
        // The current hard-coded browse hierarchy (Phase 3b), the 10c seed.
        Self {
            panes: vec![
                "genre".to_string(),
                "albumartist".to_string(),
                "album".to_string(),
            ],
            columns: default_columns(),
            row_style: RowStyle::None,
        }
    }
}

/// The default config-file location: `$XDG_CONFIG_HOME/conservatory/config.toml`,
/// or `~/.config/conservatory/config.toml` when `XDG_CONFIG_HOME` is unset.
/// Hand-rolled (no glib) so core stays CLI-testable; the GTK binary's
/// `default_db_path` resolves the data dir the same way via `glib::user_data_dir`.
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("conservatory").join("config.toml")
}

/// Load the config at `path`. A missing file is not an error: it yields the
/// documented defaults (the app is usable on first run). A present-but-malformed
/// file is a real error so a typo is surfaced, not silently reset.
pub fn load(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e.into()),
    };
    toml::from_str(&text).map_err(|e| Error::Config(format!("{}: {e}", path.display())))
}

/// Render `config` as pretty TOML (the on-disk form), for `save` and for the
/// CLI `config show` verb so the toml dependency stays in core.
pub fn to_toml_string(config: &Config) -> Result<String> {
    toml::to_string_pretty(config).map_err(|e| Error::Config(format!("serialize: {e}")))
}

/// Serialize `config` to `path` (creating the parent dir), overwriting it.
///
/// Atomic: temp file in the same directory, fsync, rename (the same discipline
/// as `mover::fsops::copy_across`). A malformed config is a hard startup error
/// (`load` refuses to guess), so a crash mid-write must never be able to leave
/// a truncated `config.toml` behind.
pub fn save(path: &Path, config: &Config) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".part");
    let temp = path.with_file_name(temp_name);

    let result = (|| -> Result<()> {
        std::fs::write(&temp, to_toml_string(config)?)?;
        let f = std::fs::File::open(&temp)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Load from the default [`config_path`].
pub fn load_default() -> Result<Config> {
    load(&config_path())
}

/// Save to the default [`config_path`].
pub fn save_default(config: &Config) -> Result<()> {
    save(&config_path(), config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_round_trips_through_toml() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(config, back);
    }

    #[test]
    fn partial_file_fills_the_rest_from_defaults() {
        let text = r#"
            [library]
            root = "/music"
        "#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.library.root, Some(PathBuf::from("/music")));
        // Untouched fields are the documented defaults.
        assert_eq!(config.library.path_template, DEFAULT_MUSIC_TEMPLATE);
        assert_eq!(config.library.import_mode, ImportMode::Copy);
        assert!(config.library.embed_tags_on_edit);
        assert_eq!(config.genre.default_unknown, "Unknown");
        assert_eq!(config.podcasts.max_concurrent_downloads, 3);
        assert_eq!(config.browse.panes, Config::default().browse.panes);
        // The scrobble section defaults to off / ListenBrainz.
        assert!(!config.scrobble.enabled);
        assert_eq!(config.scrobble.service, "listenbrainz");
    }

    #[test]
    fn scrobble_section_round_trips() {
        let text = r#"
            [scrobble]
            enabled = true
            service = "lastfm"
            lastfm_api_key = "deadbeef"
            lastfm_api_secret = "cafef00d"
        "#;
        let config: Config = toml::from_str(text).unwrap();
        assert!(config.scrobble.enabled);
        assert_eq!(config.scrobble.service, "lastfm");
        assert_eq!(config.scrobble.lastfm_api_key.as_deref(), Some("deadbeef"));
        assert_eq!(
            config.scrobble.lastfm_api_secret.as_deref(),
            Some("cafef00d")
        );
        // And a full round-trip is lossless.
        let back: Config = toml::from_str(&to_toml_string(&config).unwrap()).unwrap();
        assert_eq!(config, back);
        // Absent Last.fm creds (the default) stay absent, not serialized as empty.
        assert!(Config::default().scrobble.lastfm_api_key.is_none());
    }

    #[test]
    fn explicit_fields_parse() {
        let text = r#"
            [library]
            root = "/srv/audio"
            path_template = "{albumartist}/{album}/{title}"
            import_mode = "move"
            embed_tags_on_edit = false
        "#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.library.root, Some(PathBuf::from("/srv/audio")));
        assert_eq!(
            config.library.path_template,
            "{albumartist}/{album}/{title}"
        );
        assert_eq!(config.library.import_mode, ImportMode::Move);
        assert_eq!(config.library.import_mode.to_move_mode(), MoveMode::Move);
        assert!(!config.library.embed_tags_on_edit);
    }

    #[test]
    fn previous_preferences_survive_an_unrelated_change() {
        let original: Config = toml::from_str(
            r#"
            [library]
            path_template = "{title}"
            embed_tags_on_edit = false
            [genre]
            default_unknown = "Unfiled"
            [podcasts]
            library_subdir = "Feeds"
            max_concurrent_downloads = 9
            [audiobooks]
            library_subdir = "Books"
            path_template = "{author}/{title}"
            default_speed = 1.45
            smart_speed = false
            voice_boost = true
        "#,
        )
        .unwrap();

        let mut edited = original.clone();
        edited.library.import_mode = ImportMode::Move;
        let saved = to_toml_string(&edited).unwrap();
        let mut restored: Config = toml::from_str(&saved).unwrap();
        assert_eq!(restored.library.import_mode, ImportMode::Move);
        restored.library.import_mode = original.library.import_mode;
        assert_eq!(restored, original);
        assert_eq!(restored.library.path_template, "{title}");
        assert!(!restored.library.embed_tags_on_edit);
        assert_eq!(restored.genre.default_unknown, "Unfiled");
        assert_eq!(restored.podcasts.library_subdir, "Feeds");
        assert_eq!(restored.podcasts.max_concurrent_downloads, 9);
        assert_eq!(restored.audiobooks.library_subdir, "Books");
        assert_eq!(restored.audiobooks.path_template, "{author}/{title}");
        assert_eq!(restored.audiobooks.default_speed, 1.45);
        assert!(!restored.audiobooks.smart_speed);
        assert!(restored.audiobooks.voice_boost);
    }

    #[test]
    fn missing_file_loads_defaults() {
        let path = Path::new("/nonexistent/conservatory/config.toml");
        assert_eq!(load(path).unwrap(), Config::default());
    }

    #[test]
    fn default_columns_omit_the_per_row_cover() {
        // The 0.5.0 default flip (roadmap post-0.3.0 follow-on): the true
        // deadbeef look is one cover panel, no per-row art. An explicit
        // `columns = ["cover", ...]` in a config file is untouched; this pins
        // only the unconfigured default.
        assert!(!default_columns().contains(&"cover".to_string()));
        // A config without [browse] deserializes to the new default.
        let config: Config = toml::from_str("[library]\nroot = \"/m\"\n").unwrap();
        assert_eq!(config.browse.columns, default_columns());
        // An explicit cover entry round-trips unchanged.
        let explicit: Config =
            toml::from_str("[browse]\ncolumns = [\"cover\", \"glyph\", \"title\"]\n").unwrap();
        assert_eq!(explicit.browse.columns, vec!["cover", "glyph", "title"]);
    }

    #[test]
    fn row_style_defaults_off_and_round_trips() {
        // Absent key: the clean default, no CSS class (the default browse
        // must render exactly as before).
        let config: Config = toml::from_str("[browse]\ncolumns = []\n").unwrap();
        assert_eq!(config.browse.row_style, RowStyle::None);
        assert_eq!(config.browse.row_style.css_class(), None);
        // Both non-default styles parse and map to their leaf classes.
        let zebra: Config = toml::from_str("[browse]\nrow_style = \"zebra\"\n").unwrap();
        assert_eq!(zebra.browse.row_style, RowStyle::Zebra);
        assert_eq!(zebra.browse.row_style.css_class(), Some("zebra-rows"));
        let line: Config = toml::from_str("[browse]\nrow_style = \"line\"\n").unwrap();
        assert_eq!(line.browse.row_style.css_class(), Some("row-lines"));
        // Round-trip through the serializer.
        let toml_text = toml::to_string(&zebra).unwrap();
        let back: Config = toml::from_str(&toml_text).unwrap();
        assert_eq!(back, zebra);
    }

    #[test]
    fn malformed_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "this is = not valid = toml ===").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn save_then_load_round_trips_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let mut config = Config::default();
        config.library.root = Some(PathBuf::from("/music"));
        config.library.import_mode = ImportMode::Move;
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap(), config);
    }

    #[test]
    fn config_path_honours_xdg_config_home() {
        // SAFETY: single-threaded test; we set then restore the var.
        let prev = std::env::var_os("XDG_CONFIG_HOME");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "/tmp/xdg-test") };
        assert_eq!(
            config_path(),
            PathBuf::from("/tmp/xdg-test/conservatory/config.toml")
        );
        match prev {
            Some(v) => unsafe { std::env::set_var("XDG_CONFIG_HOME", v) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
    }
}
