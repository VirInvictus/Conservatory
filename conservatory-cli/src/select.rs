//! Selector expressions: the search grammar plus saved Perspectives, resolved to track ids.

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{
    Connection, ReadPool, SearchRow, SqlParam, list_perspectives, search_rows, search_track_ids,
    track_render_rows,
};
use conservatory_core::search::{
    Field as SearchField, SearchItem, SortKey, SqlValue, State as SearchState, try_translate,
};
use vir_search::parse::{PerspectiveResolver, parse_with_resolver};

/// Resolve a search expression to the set of matching track ids (the dual SQL /
/// eval path the `search` verb uses, membership only).
/// A `vl:NAME` resolver backed by the stored Perspectives (Phase 8d): names are
/// matched case-insensitively against the saved-search expressions. Preloaded
/// into a map so the resolver does not re-borrow the pool connection mid-parse.
pub(crate) struct DbPerspectiveResolver {
    by_name: std::collections::HashMap<String, String>,
}

impl DbPerspectiveResolver {
    pub(crate) fn load(conn: &Connection) -> Result<Self> {
        let by_name = list_perspectives(conn)
            .context("loading perspectives")?
            .into_iter()
            .map(|p| (p.name.to_ascii_lowercase(), p.expression))
            .collect();
        Ok(Self { by_name })
    }
}

impl PerspectiveResolver<SearchField, SearchState> for DbPerspectiveResolver {
    fn expression(&self, name: &str) -> Option<String> {
        self.by_name.get(&name.to_ascii_lowercase()).cloned()
    }
}

pub(crate) fn resolve_selector(
    pool: &ReadPool,
    query: &str,
) -> Result<std::collections::HashSet<i64>> {
    let conn = pool.open().context("opening pool connection")?;
    let today = Utc::now().date_naive();
    let resolver = DbPerspectiveResolver::load(&conn)?;
    let parsed = parse_with_resolver::<SearchField, SearchState, SortKey, _>(query, &resolver);
    for w in &parsed.warnings {
        eprintln!("warning: {w}");
    }
    let ids = match try_translate(&parsed.expr, today) {
        Some(clause) => {
            let params: Vec<SqlParam> = clause.params.iter().map(to_param).collect();
            search_track_ids(&conn, &clause.sql, &params)
                .context("running selector SQL")?
                .into_iter()
                .collect()
        }
        None => search_rows(&conn)
            .context("loading rows")?
            .into_iter()
            .filter(|r| conservatory_core::search::eval::evaluate(&parsed.expr, &to_item(r), today))
            .map(|r| r.track_id)
            .collect(),
    };
    Ok(ids)
}

/// The matched track ids and their distinct album ids, in a stable order.
pub(crate) fn matched_tracks_and_albums(
    pool: &ReadPool,
    ids: &std::collections::HashSet<i64>,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let conn = pool.open().context("opening pool connection")?;
    let rows = track_render_rows(&conn).context("reading render rows")?;
    let mut tracks = Vec::new();
    let mut albums = Vec::new();
    for r in &rows {
        if ids.contains(&r.track_id) {
            tracks.push(r.track_id);
            if let Some(a) = r.album_id
                && !albums.contains(&a)
            {
                albums.push(a);
            }
        }
    }
    Ok((tracks, albums))
}

pub(crate) fn to_param(value: &SqlValue) -> SqlParam {
    match value {
        SqlValue::Text(s) => SqlParam::Text(s.clone()),
        SqlValue::Int(n) => SqlParam::Int(*n),
        SqlValue::Real(x) => SqlParam::Real(*x),
    }
}

pub(crate) fn to_item(r: &SearchRow) -> SearchItem {
    SearchItem {
        title: r.title.clone(),
        artist: r.artist.clone(),
        album_artist: r.album_artist.clone(),
        album: r.album.clone(),
        shelf_genre: r.shelf_genre.clone(),
        genres: r.genres.clone(),
        composers: r.composers.clone(),
        year: r.year,
        added: r.added,
        rating: r.rating,
        bitrate: r.bitrate,
        duration: r.duration,
        format: r.format.clone(),
        played: r.played,
        starred: r.starred,
        queued: r.queued,
        // Music rows carry no audiobook projection (the shelf is matched in memory).
        ..SearchItem::default()
    }
}
