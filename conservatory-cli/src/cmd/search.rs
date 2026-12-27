//! `search` and `credits`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{
    ReadPool, SearchRow, SqlParam, fts_rank, get_track, search_rows, search_track_ids,
    track_credits,
};
use conservatory_core::search::{
    Field as SearchField, SortKey, State as SearchState, try_translate,
};
use serde_json::json;
use vir_search::parse::parse_with_resolver;
use vir_search::rank::{blend_relevance, collect_text_terms};

use crate::args::Format;
use crate::format::{print_json, tsv};
use crate::select::{DbPerspectiveResolver, resolve_selector, to_item, to_param};

/// The `credits` verb (19b-iii): people credits per selected track, one line
/// per credit under `id<TAB>title`. Tracks without credits are silent.
pub(crate) fn credits(db: PathBuf, query: Option<&str>) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let ids: Vec<i64> = match query.map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) => {
            let mut ids: Vec<i64> = resolve_selector(&pool, q)?.into_iter().collect();
            ids.sort_unstable();
            ids
        }
        None => search_track_ids(&conn, "1=1", &[]).context("listing tracks")?,
    };
    for id in ids {
        let Some(track) = get_track(&conn, id).context("reading track")? else {
            continue;
        };
        let found = track_credits(&conn, id).context("reading credits")?;
        if found.is_empty() {
            continue;
        }
        println!("{}\t{}", id, track.title);
        for c in &found {
            println!("  {}\t{}", c.role, c.name);
        }
    }
    Ok(())
}

pub(crate) fn search(db: PathBuf, query: String, format: Format) -> Result<()> {
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let today = Utc::now().date_naive();

    let resolver = DbPerspectiveResolver::load(&conn)?;
    let parsed = parse_with_resolver::<SearchField, SearchState, SortKey, _>(&query, &resolver);
    for warning in &parsed.warnings {
        eprintln!("warning: {warning}");
    }

    // SQL fast path when the whole expression translates; else in-memory eval.
    let rows = search_rows(&conn).context("loading search rows")?;
    let mut matched: Vec<SearchRow> = match try_translate(&parsed.expr, today) {
        Some(clause) => {
            let params: Vec<SqlParam> = clause.params.iter().map(to_param).collect();
            let ids: std::collections::HashSet<i64> = search_track_ids(&conn, &clause.sql, &params)
                .context("running search SQL")?
                .into_iter()
                .collect();
            rows.into_iter()
                .filter(|r| ids.contains(&r.track_id))
                .collect()
        }
        None => rows
            .into_iter()
            .filter(|r| conservatory_core::search::eval::evaluate(&parsed.expr, &to_item(r), today))
            .collect(),
    };

    // Precompute FTS bm25 for bare-text terms (ranking input).
    let terms = collect_text_terms(&parsed.expr);
    let bm = if terms.is_empty() {
        Default::default()
    } else {
        let match_query = terms
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" ");
        fts_rank(&conn, &match_query).unwrap_or_default()
    };
    order_results(&mut matched, &parsed, &bm);

    match format {
        Format::Json => print_json(&json!({ "matches": matched.len() })),
        Format::Tsv => {
            println!("id\ttitle\tartist\talbum");
            for r in &matched {
                println!(
                    "{}\t{}\t{}\t{}",
                    r.track_id,
                    tsv(&r.title),
                    tsv(r.artist.as_deref().unwrap_or("")),
                    tsv(r.album.as_deref().unwrap_or(""))
                );
            }
        }
        Format::Human => {
            for r in &matched {
                println!(
                    "{}  —  {} · {}",
                    r.title,
                    r.artist.as_deref().unwrap_or("?"),
                    r.album.as_deref().unwrap_or("?")
                );
            }
            println!("\n{} match(es)", matched.len());
        }
    }
    Ok(())
}

/// Order results: explicit `sort:` specs win; else bare-text hits rank by FTS
/// bm25 (in `bm`) blended with recency; else by title.
fn order_results(
    rows: &mut [SearchRow],
    parsed: &vir_search::parse::ParseResult<SearchField, SearchState, SortKey>,
    bm: &std::collections::HashMap<i64, f64>,
) {
    use conservatory_core::search::SortKey;
    if let Some(spec) = parsed.sorts.first() {
        rows.sort_by(|a, b| {
            let ord = match spec.key {
                SortKey::Title => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                SortKey::Artist => artist_key(a).cmp(&artist_key(b)),
                SortKey::Album => album_key(a).cmp(&album_key(b)),
                SortKey::Year => a.year.cmp(&b.year),
                SortKey::Added => a.added.cmp(&b.added),
                SortKey::Rating => a.rating.cmp(&b.rating),
                SortKey::Duration => a
                    .duration
                    .partial_cmp(&b.duration)
                    .unwrap_or(std::cmp::Ordering::Equal),
            };
            if spec.descending { ord.reverse() } else { ord }
        });
        return;
    }

    if !bm.is_empty() {
        let now = Utc::now().timestamp();
        let score = |r: &SearchRow| {
            let bm25 = bm.get(&r.track_id).copied().unwrap_or(0.0);
            let days = r.added.map(|a| (now - a).max(0) / 86_400).unwrap_or(3650);
            blend_relevance(bm25, days, 30.0)
        };
        rows.sort_by(|a, b| {
            score(b)
                .partial_cmp(&score(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        return;
    }

    rows.sort_by_key(|r| r.title.to_lowercase());
}

fn artist_key(r: &SearchRow) -> String {
    r.artist.clone().unwrap_or_default().to_lowercase()
}

fn album_key(r: &SearchRow) -> String {
    r.album.clone().unwrap_or_default().to_lowercase()
}
