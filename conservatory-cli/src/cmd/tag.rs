//! `tag set`, `tag replace`, and `embed-tags`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, spawn_worker, track_render_rows, writeback_rows};
use conservatory_core::mover::{MoveKind, MoveMode, organize_ops};
use conservatory_core::{
    AlbumEdit, Assignment, Field, TagWrite, TrackDraft, TrackEdit, any_path_affecting,
    build_album_edit, build_track_edit, genres_assignment, mover, parse_assignment, read_track,
    replace_in, resync_album_covers, write_track_tags,
};

use crate::args::TagAction;
use crate::cmd::{after_own_write, is_recorded};
use crate::select::{matched_tracks_and_albums, resolve_selector};
use crate::{block_on, now_secs};

pub(crate) fn tag(action: TagAction) -> Result<()> {
    match action {
        TagAction::Set {
            db,
            query,
            assignments,
            root,
            apply,
        } => block_on(run_tag_set(db, query, assignments, root, apply)),
        TagAction::Replace {
            db,
            query,
            field,
            find,
            replace,
            root,
            apply,
        } => block_on(run_tag_replace(
            db, query, field, find, replace, root, apply,
        )),
    }
}

async fn run_tag_set(
    db: PathBuf,
    query: String,
    assignment_strs: Vec<String>,
    root: Option<PathBuf>,
    apply: bool,
) -> Result<()> {
    let assignments: Vec<Assignment> = assignment_strs
        .iter()
        .map(|s| parse_assignment(s).map_err(|e| anyhow::anyhow!(e.to_string())))
        .collect::<Result<_>>()?;

    // Validate up front: a path-affecting edit needs the root to move files. Fail
    // before any DB write so the DB and the tree never diverge (spec §3.5).
    if any_path_affecting(&assignments) && root.is_none() {
        anyhow::bail!("a path-affecting field changed; pass --root <root> to move the files");
    }

    let (worker, pool) = open_tag_edit(db, apply).await?;

    let ids = resolve_selector(&pool, &query)?;
    if ids.is_empty() {
        println!("no tracks match {query:?}");
        if let Some(worker) = worker {
            worker.shutdown_ack().await.context("shutdown ack")?;
        }
        return Ok(());
    }
    let (track_ids, albums) = matched_tracks_and_albums(&pool, &ids)?;

    let track_edit = build_track_edit(&assignments);
    let album_edit = build_album_edit(&assignments);
    let genres = genres_assignment(&assignments);

    let Some(worker) = worker else {
        println!(
            "would edit {} track(s) across {} album(s)",
            track_ids.len(),
            albums.len()
        );
        if any_path_affecting(&assignments)
            && let Some(root) = root.as_deref()
        {
            preview_tag_moves(
                &pool,
                root,
                &track_ids
                    .iter()
                    .map(|&id| (id, track_edit.clone()))
                    .collect(),
                &albums.iter().map(|&id| (id, album_edit.clone())).collect(),
            )?;
        }
        return Ok(());
    };

    if !track_edit.is_empty() {
        for &tid in &track_ids {
            worker
                .update_track(tid, track_edit.clone())
                .await
                .context("updating track")?;
        }
    }
    if let Some(g) = &genres {
        for &tid in &track_ids {
            worker
                .set_track_genres(tid, g.clone())
                .await
                .context("setting genres")?;
        }
    }
    if !album_edit.is_empty() {
        for &aid in &albums {
            worker
                .update_album(aid, album_edit.clone())
                .await
                .context("updating album")?;
        }
    }
    println!(
        "edited {} track(s) across {} album(s)",
        track_ids.len(),
        albums.len()
    );

    if any_path_affecting(&assignments) {
        let root = root.ok_or_else(|| {
            anyhow::anyhow!("a path-affecting field changed; pass --root <root> to move files")
        })?;
        scoped_organize(&worker, &pool, &root, &albums).await?;
    }

    worker.shutdown_ack().await.context("shutdown ack")?;
    Ok(())
}

async fn run_tag_replace(
    db: PathBuf,
    query: String,
    field_str: String,
    find: String,
    replace: String,
    root: Option<PathBuf>,
    apply: bool,
) -> Result<()> {
    let field =
        Field::parse(&field_str).ok_or_else(|| anyhow::anyhow!("unknown field {field_str:?}"))?;

    // Validate up front (as `tag set` does): a path-affecting field needs --root.
    if field.is_path_affecting() && root.is_none() {
        anyhow::bail!("a path-affecting field changed; pass --root <root> to move the files");
    }

    let (worker, pool) = open_tag_edit(db, apply).await?;
    let ids = resolve_selector(&pool, &query)?;
    if ids.is_empty() {
        println!("no tracks match {query:?}");
        if let Some(worker) = worker {
            worker.shutdown_ack().await.context("shutdown ack")?;
        }
        return Ok(());
    }
    let rows = {
        let conn = pool.open().context("opening pool connection")?;
        track_render_rows(&conn).context("reading render rows")?
    };

    let mut track_edits = std::collections::BTreeMap::new();
    let mut album_edits = std::collections::BTreeMap::new();
    let replacement = |old: &str| {
        let new = replace_in(old, &find, &replace);
        (new != old).then_some(new)
    };
    for row in rows.iter().filter(|row| ids.contains(&row.track_id)) {
        match field {
            Field::Title => {
                if let Some(title) = replacement(&row.title) {
                    track_edits.insert(
                        row.track_id,
                        TrackEdit {
                            title: Some(title),
                            ..Default::default()
                        },
                    );
                }
            }
            Field::Artist => {
                if let Some(artist) = row.track_artist.as_deref().and_then(replacement) {
                    track_edits.insert(
                        row.track_id,
                        TrackEdit {
                            artist: Some(artist),
                            ..Default::default()
                        },
                    );
                }
            }
            Field::Album => {
                if let (Some(id), Some(title)) =
                    (row.album_id, row.album.as_deref().and_then(replacement))
                {
                    album_edits.insert(
                        id,
                        AlbumEdit {
                            title: Some(title),
                            ..Default::default()
                        },
                    );
                }
            }
            Field::ShelfGenre => {
                if let (Some(id), Some(genre)) = (
                    row.album_id,
                    row.shelf_genre.as_deref().and_then(replacement),
                ) {
                    album_edits.insert(
                        id,
                        AlbumEdit {
                            shelf_genre: Some(Some(genre)),
                            ..Default::default()
                        },
                    );
                }
            }
            _ => anyhow::bail!("search-and-replace supports title | artist | album | shelfgenre"),
        }
    }
    let edited = track_edits.len() + album_edits.len();
    let Some(worker) = worker else {
        println!("would replace in {edited} item(s)");
        if !album_edits.is_empty()
            && let Some(root) = root.as_deref()
        {
            preview_tag_moves(&pool, root, &track_edits, &album_edits)?;
        }
        return Ok(());
    };

    for (id, edit) in track_edits {
        worker
            .update_track(id, edit)
            .await
            .context("updating track")?;
    }
    let albums: Vec<_> = album_edits.keys().copied().collect();
    for (id, edit) in album_edits {
        worker
            .update_album(id, edit)
            .await
            .context("updating album")?;
    }
    println!("replaced in {edited} item(s)");
    if !albums.is_empty()
        && let Some(root) = root.as_deref()
    {
        scoped_organize(&worker, &pool, root, &albums).await?;
    }

    worker.shutdown_ack().await.context("shutdown ack")?;
    Ok(())
}

async fn open_tag_edit(
    db: PathBuf,
    apply: bool,
) -> Result<(Option<conservatory_core::db::WorkerHandle>, ReadPool)> {
    let worker = apply
        .then(|| spawn_worker(db.clone()))
        .transpose()
        .context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    if let Some(worker) = &worker {
        mover::recover(worker, &pool).await.context("recovery (a stuck job? `organize --jobs` lists it, `organize --cancel-job <ID>` clears it)")?;
    }
    Ok((worker, pool))
}

/// Render the paths from proposed edits using the same builder as apply.
fn preview_tag_moves(
    pool: &ReadPool,
    root: &Path,
    track_edits: &std::collections::BTreeMap<i64, TrackEdit>,
    album_edits: &std::collections::BTreeMap<i64, AlbumEdit>,
) -> Result<()> {
    let conn = pool.open().context("opening pool connection")?;
    let mut rows = track_render_rows(&conn).context("reading render rows")?;
    for row in &mut rows {
        let Some(edit) = row.album_id.and_then(|id| album_edits.get(&id)) else {
            continue;
        };
        if let Some(title) = &edit.title {
            row.album = Some(title.clone());
        }
        if let Some(artist) = &edit.album_artist {
            row.album_artist_sort = Some(conservatory_core::names::derive_sort_name(artist));
        }
        if let Some(year) = edit.year {
            row.year = year;
        }
        if let Some(genre) = &edit.shelf_genre {
            row.shelf_genre.clone_from(genre);
        }
        if let Some(title) = track_edits
            .get(&row.track_id)
            .and_then(|edit| edit.title.as_ref())
        {
            row.title.clone_from(title);
        }
    }
    let albums: Vec<_> = album_edits.keys().copied().collect();
    let preview = mover::plan(organize_ops(&rows, root, Some(&albums)));
    println!(
        "{} to move, {} already in place, {} conflict(s) (dry-run; pass --apply to move)",
        preview.ops.len(),
        preview.skipped,
        preview.conflicts.len()
    );
    for op in &preview.ops {
        println!("  {}  ->  {}", op.src.display(), op.dst.display());
    }
    for conflict in &preview.conflicts {
        println!("  conflict: {conflict:?}");
    }
    Ok(())
}

/// Re-render the given albums' tracks and move files to match (the `organize`
/// flow scoped to the albums a tag edit touched).
async fn scoped_organize(
    worker: &conservatory_core::db::WorkerHandle,
    pool: &ReadPool,
    root: &Path,
    albums: &[i64],
) -> Result<()> {
    let ops = {
        let conn = pool.open().context("opening pool connection")?;
        organize_ops(
            &track_render_rows(&conn).context("reading render rows")?,
            root,
            Some(albums),
        )
    };

    let count = ops.len();
    let job_id = mover::apply(
        worker,
        pool,
        MoveKind::Organize,
        MoveMode::Move,
        root,
        now_secs(),
        ops,
    )
    .await
    .context("applying move job")?;
    // Covers follow their albums after the move (Phase 5d, idempotent).
    let covers = resync_album_covers(worker, pool, root)
        .await
        .context("resyncing covers")?;
    println!(
        "applied move job {job_id}: {count} file(s) re-shelved{}",
        if covers > 0 {
            format!(" ({covers} cover(s) moved)")
        } else {
            String::new()
        }
    );
    Ok(())
}

/// Human-readable "field: old -> new" lines for the fields a write-back would
/// change (the dry-run preview), comparing the file's current tags to the DB.
fn diff_fields(cur: &TrackDraft, target: &TagWrite) -> Vec<String> {
    let mut diffs = Vec::new();
    let opt = |o: &Option<String>| o.clone().unwrap_or_default();
    if cur.title.as_deref() != Some(target.title.as_str()) {
        diffs.push(format!(
            "title: {:?} -> {:?}",
            opt(&cur.title),
            target.title
        ));
    }
    if cur.artist != target.track_artist {
        diffs.push(format!(
            "artist: {:?} -> {:?}",
            opt(&cur.artist),
            opt(&target.track_artist)
        ));
    }
    if cur.album_artist != target.album_artist {
        diffs.push(format!(
            "albumartist: {:?} -> {:?}",
            opt(&cur.album_artist),
            opt(&target.album_artist)
        ));
    }
    if cur.album != target.album {
        diffs.push(format!(
            "album: {:?} -> {:?}",
            opt(&cur.album),
            opt(&target.album)
        ));
    }
    if cur.year != target.year {
        diffs.push(format!("year: {:?} -> {:?}", cur.year, target.year));
    }
    if cur.track_no != target.track_no {
        diffs.push(format!(
            "track: {:?} -> {:?}",
            cur.track_no, target.track_no
        ));
    }
    if cur.disc_no != target.disc_no {
        diffs.push(format!("disc: {:?} -> {:?}", cur.disc_no, target.disc_no));
    }
    // Genres are a set: compare order-insensitively so a mere reorder is not a
    // change (the embedded write is deterministically ordered anyway).
    let (mut cur_g, mut tgt_g) = (cur.genres.clone(), target.genres.clone());
    cur_g.sort();
    tgt_g.sort();
    if cur_g != tgt_g {
        diffs.push(format!("genres: {:?} -> {:?}", cur.genres, target.genres));
    }
    diffs
}

pub(crate) fn embed_tags(db: PathBuf, query: String, root: PathBuf, apply: bool) -> Result<()> {
    block_on(run_embed_tags(db, query, root, apply))
}

async fn run_embed_tags(db: PathBuf, query: String, root: PathBuf, apply: bool) -> Result<()> {
    let pool = ReadPool::new(db.clone(), 3).context("opening read pool")?;
    let ids = resolve_selector(&pool, &query)?;
    if ids.is_empty() {
        println!("no tracks match {query:?}");
        return Ok(());
    }
    let ids: Vec<i64> = ids.into_iter().collect();
    let rows = {
        let conn = pool.open().context("opening pool connection")?;
        writeback_rows(&conn, &ids).context("reading write-back rows")?
    };

    // The files are the target here; the worker only keeps the move journal
    // aware of the rewrite, so a dry run opens nothing for writing.
    let worker = if apply {
        Some(spawn_worker(db).context("spawning worker")?)
    } else {
        None
    };
    let (mut changed, mut written, mut errors) = (0usize, 0usize, 0usize);
    for r in &rows {
        let path = root.join(&r.file_path);
        let target = TagWrite::from(r);
        // Read the current tags and diff: a file already in sync is skipped, so
        // re-running embed-tags is idempotent and never churns unchanged files.
        let cur = match read_track(&path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("  ! {}: {e}", path.display());
                errors += 1;
                continue;
            }
        };
        let diffs = diff_fields(&cur, &target);
        if diffs.is_empty() {
            continue;
        }
        if let Some(worker) = &worker {
            let recorded = is_recorded(&pool, &root, &r.file_path);
            match write_track_tags(&path, &target) {
                Ok(()) => {
                    after_own_write(worker, &pool, &root, &r.file_path, recorded).await;
                    written += 1;
                }
                Err(e) => {
                    eprintln!("  ! {}: {e}", path.display());
                    errors += 1;
                }
            }
        } else {
            changed += 1;
            println!("{}", path.display());
            for d in &diffs {
                println!("    {d}");
            }
        }
    }
    if let Some(worker) = worker {
        worker.shutdown_ack().await.context("shutdown ack")?;
    }
    let err_note = if errors > 0 {
        format!(", {errors} error(s)")
    } else {
        String::new()
    };
    if apply {
        println!(
            "wrote tags to {written} file(s) ({} already in sync){err_note}",
            rows.len() - written - errors
        );
        anyhow::ensure!(errors == 0, "{errors} file(s) were not written");
    } else {
        println!(
            "{changed} of {} file(s) would change (dry-run; pass --apply to write){err_note}",
            rows.len()
        );
    }
    Ok(())
}
