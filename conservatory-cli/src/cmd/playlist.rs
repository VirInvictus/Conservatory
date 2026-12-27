//! The `playlist` verbs and `.m3u` files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{
    Connection, PlaylistKind, PlaylistOrder, ReadPool, SqlParam, get_playlist, list_playlists,
    ordered_track_ids, playlist_rows, search_rows, spawn_worker, static_playlist_track_ids,
    track_id_by_path, track_metadata,
};
use conservatory_core::search::{
    Field as SearchField, SortKey, State as SearchState, try_translate,
};
use conservatory_core::{M3uTrack, build_m3u, parse_m3u};
use vir_search::parse::parse_with_resolver;

use crate::args::PlaylistAction;
use crate::block_on;
use crate::select::{
    DbPerspectiveResolver, matched_tracks_and_albums, resolve_selector, to_item, to_param,
};

pub(crate) fn playlist(action: PlaylistAction) -> Result<()> {
    match action {
        PlaylistAction::Export {
            db,
            query,
            out,
            root,
            absolute,
        } => run_playlist_export(db, query, out, root, absolute),
        PlaylistAction::Import {
            db,
            input,
            root,
            replace,
        } => block_on(run_playlist_import(db, input, root, replace)),
        PlaylistAction::CreateStatic { db, name } => block_on(run_playlist_create(db, name, None)),
        PlaylistAction::CreateSmart {
            db,
            name,
            query,
            limit,
            order,
        } => block_on(run_playlist_create(db, name, Some((query, limit, order)))),
        PlaylistAction::Add {
            db,
            playlist,
            query,
        } => block_on(run_playlist_add(db, playlist, query)),
        PlaylistAction::List { db } => run_playlist_list(db),
        PlaylistAction::Show { db, playlist } => run_playlist_show(db, playlist),
        PlaylistAction::Delete { db, playlist } => block_on(run_playlist_delete(db, playlist)),
    }
}

/// Resolve a `playlist` argument (an id, or a name) to a stored playlist.
fn find_playlist(conn: &Connection, sel: &str) -> Result<conservatory_core::db::Playlist> {
    if let Ok(id) = sel.parse::<i64>()
        && let Some(pl) = get_playlist(conn, id).context("reading playlist")?
    {
        return Ok(pl);
    }
    list_playlists(conn)
        .context("listing playlists")?
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(sel))
        .ok_or_else(|| anyhow::anyhow!("no playlist matching {sel:?}"))
}

/// Materialise a playlist to its ordered track ids: a static list in position
/// order, or a smart query resolved with its limit and order. Smart evaluation
/// uses the search grammar (core stays free of it), reusing the selector path.
fn materialize_playlist(pool: &ReadPool, pl: &conservatory_core::db::Playlist) -> Result<Vec<i64>> {
    match pl.kind {
        PlaylistKind::Static => {
            let conn = pool.open().context("opening pool connection")?;
            static_playlist_track_ids(&conn, pl.id).context("reading static playlist")
        }
        PlaylistKind::Smart => {
            let query = pl.query.as_deref().unwrap_or("");
            let order = pl.order_by.unwrap_or(PlaylistOrder::Added);
            materialize_smart(pool, query, order, pl.limit_n)
        }
    }
}

/// The smart-playlist query path: translate to SQL and let core order + limit;
/// else (regex / fuzzy) match in memory and order best-effort.
fn materialize_smart(
    pool: &ReadPool,
    query: &str,
    order: PlaylistOrder,
    limit: Option<i64>,
) -> Result<Vec<i64>> {
    let conn = pool.open().context("opening pool connection")?;
    let today = Utc::now().date_naive();
    let resolver = DbPerspectiveResolver::load(&conn)?;
    let parsed = parse_with_resolver::<SearchField, SearchState, SortKey, _>(query, &resolver);
    for w in &parsed.warnings {
        eprintln!("warning: {w}");
    }
    match try_translate(&parsed.expr, today) {
        Some(clause) => {
            let params: Vec<SqlParam> = clause.params.iter().map(to_param).collect();
            ordered_track_ids(&conn, &clause.sql, &params, order, limit)
                .context("running smart-playlist SQL")
        }
        None => {
            let mut rows: Vec<_> = search_rows(&conn)
                .context("loading rows")?
                .into_iter()
                .filter(|r| {
                    conservatory_core::search::eval::evaluate(&parsed.expr, &to_item(r), today)
                })
                .collect();
            sort_search_rows(&mut rows, order);
            let mut ids: Vec<i64> = rows.into_iter().map(|r| r.track_id).collect();
            if let Some(n) = limit
                && n >= 0
            {
                ids.truncate(n as usize);
            }
            Ok(ids)
        }
    }
}

/// Best-effort order for the eval fallback (regex / fuzzy). `SearchRow` carries no
/// `last_played`, so `lastplayed` degrades to `added` here; the SQL path is exact.
fn sort_search_rows(rows: &mut [conservatory_core::db::SearchRow], order: PlaylistOrder) {
    match order {
        PlaylistOrder::Added | PlaylistOrder::LastPlayed => {
            rows.sort_by(|a, b| b.added.cmp(&a.added).then(a.track_id.cmp(&b.track_id)))
        }
        PlaylistOrder::Rating => {
            rows.sort_by(|a, b| b.rating.cmp(&a.rating).then(b.added.cmp(&a.added)))
        }
        PlaylistOrder::Title => rows.sort_by_key(|r| r.title.to_lowercase()),
        PlaylistOrder::Artist => {
            rows.sort_by_key(|r| r.artist.as_deref().unwrap_or("").to_lowercase())
        }
    }
}

/// Create a static playlist, or a smart one when `smart` is `Some((query, limit,
/// order))`. Prints the new id.
async fn run_playlist_create(
    db: PathBuf,
    name: String,
    smart: Option<(String, Option<i64>, Option<String>)>,
) -> Result<()> {
    let worker = spawn_worker(db).context("opening database")?;
    let (kind, query, limit, order) = match smart {
        Some((q, limit, order_s)) => {
            let order = match order_s {
                Some(s) => Some(PlaylistOrder::parse(&s).ok_or_else(|| {
                    anyhow::anyhow!("unknown order {s:?} (added|rating|lastplayed|title|artist)")
                })?),
                None => None,
            };
            (PlaylistKind::Smart, Some(q), limit, order)
        }
        None => (PlaylistKind::Static, None, None, None),
    };
    let created_at = Utc::now().timestamp();
    let id = worker
        .create_playlist(name, kind, query, limit, order, created_at)
        .await
        .context("creating playlist")?;
    println!("{id}");
    worker.shutdown_ack().await.ok();
    Ok(())
}

/// Append the tracks matching `query` to a static playlist.
async fn run_playlist_add(db: PathBuf, playlist: String, query: String) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("opening database")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let pl = {
        let conn = pool.open().context("opening pool connection")?;
        find_playlist(&conn, &playlist)?
    };
    if pl.kind != PlaylistKind::Static {
        anyhow::bail!(
            "{:?} is a smart playlist; add tracks by editing its query",
            pl.name
        );
    }
    let (ids, _albums) = matched_tracks_and_albums(&pool, &resolve_selector(&pool, &query)?)?;
    let n = ids.len();
    worker
        .append_playlist_tracks(pl.id, ids)
        .await
        .context("appending to playlist")?;
    println!("added {n} track(s) to {:?}", pl.name);
    worker.shutdown_ack().await.ok();
    Ok(())
}

fn run_playlist_list(db: PathBuf) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    for p in list_playlists(&conn).context("listing playlists")? {
        match p.kind {
            PlaylistKind::Static => println!("{}\tstatic\t{}", p.id, p.name),
            PlaylistKind::Smart => println!(
                "{}\tsmart\t{}\t[{}]{}{}",
                p.id,
                p.name,
                p.query.as_deref().unwrap_or(""),
                p.limit_n.map(|n| format!(" limit {n}")).unwrap_or_default(),
                p.order_by
                    .map(|o| format!(" order {}", o.as_str()))
                    .unwrap_or_default(),
            ),
        }
    }
    Ok(())
}

fn run_playlist_show(db: PathBuf, playlist: String) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let pl = {
        let conn = pool.open().context("opening pool connection")?;
        find_playlist(&conn, &playlist)?
    };
    let ids = materialize_playlist(&pool, &pl)?;
    let conn = pool.open().context("opening pool connection")?;
    for id in &ids {
        match track_metadata(&conn, *id).context("reading track")? {
            Some(t) => println!("{id}\t{}\t{}", t.artist.unwrap_or_default(), t.title),
            None => println!("{id}\t(missing)"),
        }
    }
    eprintln!("{} track(s)", ids.len());
    Ok(())
}

async fn run_playlist_delete(db: PathBuf, playlist: String) -> Result<()> {
    let worker = spawn_worker(db.clone()).context("opening database")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let pl = {
        let conn = pool.open().context("opening pool connection")?;
        find_playlist(&conn, &playlist)?
    };
    worker
        .delete_playlist(pl.id)
        .await
        .context("deleting playlist")?;
    println!("deleted {:?}", pl.name);
    worker.shutdown_ack().await.ok();
    Ok(())
}

/// Export a selector to a `.m3u`: resolve the matched ids, then walk
/// `playlist_rows` (already in album order) keeping the matched tracks. Paths
/// are root-relative as stored, or root-joined absolute with `--absolute`.
fn run_playlist_export(
    db: PathBuf,
    query: String,
    out: PathBuf,
    root: Option<PathBuf>,
    absolute: bool,
) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let ids = resolve_selector(&pool, &query)?;
    let rows = {
        let conn = pool.open().context("opening pool connection")?;
        playlist_rows(&conn).context("reading playlist rows")?
    };
    let tracks: Vec<M3uTrack> = rows
        .into_iter()
        .filter(|r| ids.contains(&r.track_id))
        .map(|r| {
            let path = match (absolute, &root) {
                (true, Some(root)) => root.join(&r.file_path).display().to_string(),
                _ => r.file_path,
            };
            M3uTrack {
                duration_secs: r.duration,
                artist: r.artist,
                title: r.title,
                path,
            }
        })
        .collect();
    let n = tracks.len();
    std::fs::write(&out, build_m3u(&tracks))
        .with_context(|| format!("writing {}", out.display()))?;
    tracing::debug!(target: "conservatory::io", path = %out.display(), tracks = n, "playlist: export m3u");
    println!("wrote {n} track(s) to {}", out.display());
    Ok(())
}

/// Import a `.m3u` into the queue: resolve each path line to a managed track,
/// then enqueue (or replace). Unresolved paths are reported, never fatal.
async fn run_playlist_import(
    db: PathBuf,
    input: PathBuf,
    root: Option<PathBuf>,
    replace: bool,
) -> Result<()> {
    let text =
        std::fs::read_to_string(&input).with_context(|| format!("reading {}", input.display()))?;
    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;

    let mut resolved: Vec<i64> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();
    for path in parse_m3u(&text) {
        let rel = to_root_relative(&path, root.as_deref());
        match track_id_by_path(&conn, &rel).context("looking up track by path")? {
            Some(id) => resolved.push(id),
            None => unresolved.push(path),
        }
    }
    drop(conn);

    let worker = spawn_worker(db).context("spawning worker")?;
    let n = resolved.len();
    if replace {
        worker
            .replace_queue_with_tracks(resolved)
            .await
            .context("replacing queue")?;
    } else {
        worker
            .enqueue_tracks(resolved)
            .await
            .context("enqueuing tracks")?;
    }
    worker.shutdown_ack().await.context("shutdown ack")?;

    let verb = if replace {
        "replaced queue with"
    } else {
        "enqueued"
    };
    println!("{verb} {n} track(s)");
    if !unresolved.is_empty() {
        eprintln!("{} path(s) matched no managed track:", unresolved.len());
        for p in &unresolved {
            eprintln!("  {p}");
        }
    }
    Ok(())
}

/// Normalize an `.m3u` path to the root-relative form the DB stores: an
/// absolute path under `root` is made relative to it; anything else is used
/// as-is (already root-relative, or a foreign path that simply will not match).
fn to_root_relative(path: &str, root: Option<&Path>) -> String {
    if let Some(root) = root
        && let Ok(rel) = Path::new(path).strip_prefix(root)
    {
        return rel.display().to_string();
    }
    path.to_string()
}
