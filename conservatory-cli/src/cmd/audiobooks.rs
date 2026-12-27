//! The `audiobook` verbs.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use conservatory_core::db::{ReadPool, spawn_worker};
use conservatory_core::mover;
use conservatory_core::mover::MoveMode;
use conservatory_core::search::{Field as SearchField, SearchItem, SortKey, State as SearchState};
use vir_search::parse::parse;

use crate::args::Format;
use crate::cmd::play::{parse_sleep_spec, watch_interrupt};
use crate::format::{json_str, opt};

/// Read a folder or single file into a [`conservatory_audiobooks::BookDraft`] and
/// print it (Phase 7a-ii). The headless artifact for the audiobook reader: no
/// database, no move, no covers/accent (all 7a-iii).
pub(crate) fn audiobook_debug_read(path: PathBuf) -> Result<()> {
    use conservatory_audiobooks::{PersonDraft, read_book};

    let draft = read_book(&path).with_context(|| format!("reading book from {path:?}"))?;

    let names = |ps: &[PersonDraft]| -> String {
        if ps.is_empty() {
            "(none)".to_string()
        } else {
            ps.iter()
                .map(|p| format!("{} [{}]", p.name, p.sort_name))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };

    println!("source dir:   {}", draft.source_dir.display());
    println!("title:        {}", opt(&draft.title));
    println!("subtitle:     {}", opt(&draft.subtitle));
    println!("authors:      {}", names(&draft.authors));
    println!("narrators:    {}", names(&draft.narrators));
    let series = match (&draft.series, draft.series_sequence) {
        (Some(s), Some(n)) => format!("{s} #{n}"),
        (Some(s), None) => s.clone(),
        _ => "(none)".to_string(),
    };
    println!("series:       {series}");
    println!("year:         {}", opt(&draft.year));
    println!("publisher:    {}", opt(&draft.publisher));
    println!("isbn:         {}", opt(&draft.isbn));
    println!("asin:         {}", opt(&draft.asin));
    println!("language:     {}", opt(&draft.language));
    match &draft.cover {
        Some(cover) => println!("cover:        {} bytes", cover.bytes().len()),
        None => println!("cover:        (none)"),
    }
    if let Some(desc) = &draft.description {
        let head: String = desc.chars().take(160).collect();
        let tail = if desc.chars().count() > 160 {
            "..."
        } else {
            ""
        };
        println!("description:  {head}{tail}");
    }

    println!("chapters:     {}", draft.chapters.len());
    for ch in &draft.chapters {
        let title = ch.title.as_deref().unwrap_or("(untitled)");
        let dur = ch
            .duration
            .map(|d| format!("{d:.0}s"))
            .unwrap_or_else(|| "?".to_string());
        let file = ch
            .file_path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("?");
        println!(
            "  {:>3}. @{:>8.1}s  {:>6}  {}  [{}]",
            ch.idx, ch.file_offset, dur, title, file
        );
    }
    Ok(())
}

/// Import book(s) into the managed tree (Phase 7a-iii; tree discovery from the
/// 2026-08-23 sweep). Mirrors `run_import`: spawn the worker + read pool, run
/// the journaled mover, print a report per book; a conflict refuses that book
/// (nonzero exit, that book unwritten) while the other books of a tree import.
pub(crate) async fn run_audiobook_import(
    db: PathBuf,
    source: PathBuf,
    root: PathBuf,
    r#move: bool,
    format: Format,
) -> Result<()> {
    use conservatory_audiobooks::{BookImportOptions, import_book_tree};

    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    // Heal any job interrupted by a previous crash before starting a new one.
    mover::recover(&worker, &pool).await.context("recovery (a stuck job? `organize --jobs` lists it, `organize --cancel-job <ID>` clears it)")?;

    let opts = BookImportOptions {
        library_root: root,
        mode: if r#move {
            MoveMode::Move
        } else {
            MoveMode::Copy
        },
    };
    let reports = import_book_tree(&worker, &pool, &source, &opts)
        .await
        .context("import")?;
    worker.shutdown_ack().await.context("shutdown ack")?;

    for report in &reports {
        print_book_import_report(report, format);
    }
    let conflicts: usize = reports.iter().map(|r| r.conflicts.len()).sum();
    if conflicts > 0 {
        let skipped = reports.iter().filter(|r| !r.conflicts.is_empty()).count();
        anyhow::bail!(
            "import refused for {skipped} book(s): {conflicts} conflict(s); the other books imported"
        );
    }
    Ok(())
}

fn print_book_import_report(r: &conservatory_audiobooks::BookImportReport, format: Format) {
    let title = r.title.as_deref().unwrap_or("(untitled)");
    let job = r.job_id.map(|j| j.to_string());
    match format {
        Format::Json => println!(
            // json_str, not `{:?}`: Debug escapes control chars as `\u{7}`
            // (braced, not valid JSON).
            "{{\"title\":{},\"authors\":{},\"narrators\":{},\"chapters\":{},\"files\":{},\"book_id\":{},\"job_id\":{},\"conflicts\":{}}}",
            json_str(title),
            r.authors,
            r.narrators,
            r.chapters,
            r.files,
            r.book_id
                .map(|b| b.to_string())
                .as_deref()
                .unwrap_or("null"),
            job.as_deref().unwrap_or("null"),
            r.conflicts.len(),
        ),
        Format::Tsv => {
            println!("title\tauthors\tnarrators\tchapters\tfiles\tbook_id\tjob_id\tconflicts");
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                title,
                r.authors,
                r.narrators,
                r.chapters,
                r.files,
                r.book_id.map(|b| b.to_string()).unwrap_or_default(),
                job.as_deref().unwrap_or(""),
                r.conflicts.len(),
            );
        }
        Format::Human => match r.book_id {
            Some(id) => println!(
                "imported \"{title}\" (book {id}): {} chapter(s) across {} file(s), {} author(s) / {} narrator(s) (job {})",
                r.chapters,
                r.files,
                r.authors,
                r.narrators,
                job.as_deref().unwrap_or("?"),
            ),
            None if !r.conflicts.is_empty() => {
                println!(
                    "refused: {} conflict(s); nothing imported",
                    r.conflicts.len()
                );
                for c in &r.conflicts {
                    println!("  {c:?}");
                }
            }
            None => println!("nothing to import"),
        },
    }
}

/// The parsed `audiobook set` flags (grouped to keep the handler signature sane).
pub(crate) struct AudiobookSetArgs {
    pub(crate) db: PathBuf,
    pub(crate) book_id: i64,
    pub(crate) title: Option<String>,
    pub(crate) year: Option<i32>,
    pub(crate) author: Vec<String>,
    pub(crate) narrator: Vec<String>,
    pub(crate) series: Option<String>,
    pub(crate) series_index: Option<f64>,
    pub(crate) rating: Option<u8>,
    pub(crate) starred: Option<bool>,
    pub(crate) shelf_genre: Option<String>,
    pub(crate) root: Option<PathBuf>,
    pub(crate) apply: bool,
}

/// Edit a book's metadata, re-shelving its files when a path-affecting field
/// changes (Phase 7b-iii). Non-path edits apply immediately; a path-affecting
/// edit needs `--root` and, without `--apply`, only previews the move.
pub(crate) async fn run_audiobook_set(args: AudiobookSetArgs) -> Result<()> {
    use conservatory_audiobooks::edit::{BookEdit, SeriesEdit, split_people};
    use conservatory_audiobooks::{apply_book_edit, apply_book_reorg};
    use conservatory_core::db::{book_authors, get_book, series_for_book};
    use conservatory_core::mover::MoveMode;

    anyhow::ensure!(
        args.series_index.is_none_or(f64::is_finite),
        "series index must be a finite number"
    );
    if let Some(r) = args.rating
        && r > 5
    {
        anyhow::bail!("rating must be 0–5");
    }

    // `--author X --author Y` and `--author "X; Y"` both work (the dialog's `;`
    // convention). An empty flag list leaves the credited set unchanged.
    let people = |flags: &[String]| -> Option<Vec<String>> {
        if flags.is_empty() {
            None
        } else {
            Some(split_people(&flags.join("; ")))
        }
    };
    // `--series ""` clears to standalone; omitted leaves it unchanged.
    let series = match &args.series {
        None => None,
        Some(s) if s.trim().is_empty() => Some(SeriesEdit::Clear),
        Some(s) => Some(SeriesEdit::Set(s.clone())),
    };

    let edit = BookEdit {
        title: args.title.clone(),
        year: args.year,
        series,
        series_index: args.series_index,
        authors: people(&args.author),
        narrators: people(&args.narrator),
        shelf_genre: args.shelf_genre.clone(),
        rating: args.rating,
        starred: args.starred,
    };
    if edit.is_empty() {
        anyhow::bail!("nothing to set: pass at least one field flag");
    }

    let path_affecting = edit.is_path_affecting();
    if path_affecting && args.root.is_none() {
        anyhow::bail!(
            "a path-affecting edit (title / year / author / series / series index) needs --root"
        );
    }

    let pool = ReadPool::new(args.db.clone(), 3).context("opening read pool")?;

    // Dry-run: show the intended changes and the folder the book would move to,
    // writing nothing (the trust model — the move is the risk).
    if path_affecting && !args.apply {
        let conn = pool.open().context("opening pool connection")?;
        let book = get_book(&conn, args.book_id)
            .context("reading book")?
            .ok_or_else(|| anyhow::anyhow!("no book with id {}", args.book_id))?;
        let cur_series = series_for_book(&conn, args.book_id).context("reading series")?;
        let cur_authors = book_authors(&conn, args.book_id).context("reading authors")?;
        let new_folder = conservatory_audiobooks::edit::rendered_folder(
            &book,
            cur_series.as_ref().map(|s| s.name.as_str()),
            cur_authors.first().map(|p| p.sort_name.as_str()),
            &edit,
        );
        println!("dry run (pass --apply to write and re-shelve):");
        println!("  current folder: {}", book.folder_path);
        println!("  new folder:     {}", new_folder.display());
        return Ok(());
    }

    let worker = spawn_worker(args.db).context("spawning worker")?;
    apply_book_edit(&worker, args.book_id, &edit)
        .await
        .context("applying edit")?;

    if path_affecting {
        let root = args.root.expect("checked above");
        match apply_book_reorg(&worker, &pool, args.book_id, &root, MoveMode::Move)
            .await
            .context("re-shelving book")?
        {
            Some(job) => println!("updated book {} and re-shelved (job {job})", args.book_id),
            None => println!("updated book {} (already in place)", args.book_id),
        }
    } else {
        println!("updated book {}", args.book_id);
    }
    worker.shutdown_ack().await.context("shutdown ack")?;
    Ok(())
}

/// Print the audiobook shelf (Phase 7b-i): the denormalized rows in shelf order
/// (in-progress first), the headless view of the GUI shelf. Read-only.
pub(crate) fn run_audiobook_list(db: PathBuf, expr: Option<String>, format: Format) -> Result<()> {
    use conservatory_core::db::{list_book_rows, sort_shelf};

    let pool = ReadPool::new(db, 3).context("opening read pool")?;
    let conn = pool.open().context("opening pool connection")?;
    let mut rows = list_book_rows(&conn).context("reading shelf")?;
    sort_shelf(&mut rows);

    // Optional grammar filter, evaluated in memory (the audiobook fields have no
    // music `tracks` column, so there is no SQL fast path; the shelf is small).
    // `vl:` degrades to text, the same as the `search` verb (no resolver here).
    if let Some(query) = expr.as_deref().filter(|q| !q.trim().is_empty()) {
        let today = Utc::now().date_naive();
        let parsed = parse::<SearchField, SearchState, SortKey>(query);
        for w in &parsed.warnings {
            eprintln!("warning: {w}");
        }
        rows.retain(|r| {
            conservatory_core::search::eval::evaluate(&parsed.expr, &book_search_item(r), today)
        });
    }

    print_book_rows(&rows, format);
    Ok(())
}

/// Play one book through the libmpv engine as a single queue item (Phase 7c-i):
/// the engine advances file to file across the book's chapters internally and
/// completes it at the last file's EOF. A headless exercise of the segment
/// engine; resume + per-book profile are 7c-ii. Teardown order: player -> worker
/// -> runtime (the engine thread `block_on`s the worker).
pub(crate) fn run_audiobook_play(
    db: PathBuf,
    book_id: i64,
    root: PathBuf,
    sleep: Option<String>,
    resume: bool,
) -> Result<()> {
    use conservatory_core::db::{book_chapters, get_book, get_book_playback};
    use conservatory_core::player::build_book_item;
    use conservatory_core::resolve_book_profile;

    let sleep_mode = sleep.as_deref().map(parse_sleep_spec).transpose()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .context("building runtime")?;
    let worker = {
        let _guard = runtime.enter();
        spawn_worker(db.clone()).context("spawning worker")?
    };
    let pool = ReadPool::new(db, 3).context("opening read pool")?;

    let (book, chapters, playback) = {
        let conn = pool.open().context("opening pool connection")?;
        let book = get_book(&conn, book_id)
            .context("reading the book")?
            .with_context(|| format!("no book with id {book_id}"))?;
        let chapters = book_chapters(&conn, book_id).context("reading chapters")?;
        let playback = get_book_playback(&conn, book_id).context("reading playback")?;
        (book, chapters, playback)
    };
    if chapters.is_empty() {
        anyhow::bail!("book {book_id} ({}) has no chapters to play", book.title);
    }

    // The spoken-word profile resolved with the book's per-book overrides
    // (speed / Smart Speed / Voice Boost), spec §6.3.
    let profile = resolve_book_profile(playback.as_ref());
    let item = build_book_item(book_id, &chapters, &root, profile)
        .context("the book resolved to no playable file")?;
    let segments = item.segments.len();

    // Resume to the absolute book position (spec §6.4) when asked, unless the
    // book already finished.
    let resume_pos = resume
        .then_some(playback.as_ref())
        .flatten()
        .filter(|p| !p.finished && p.position > 0.0)
        .map(|p| p.position);

    let player = conservatory_core::player::spawn(worker.clone(), runtime.handle().clone())
        .context("starting the player engine")?;
    if let Ok(conn) = pool.open() {
        if let Ok(eq) = conservatory_core::db::get_eq_state(&conn) {
            player.set_eq(eq);
        }
        if let Ok(peq) = conservatory_core::db::list_peq_bands(&conn) {
            player.set_peq_bands(peq);
        }
        if let Ok(audio) = conservatory_core::db::get_audio_state(&conn) {
            player.set_dsp(audio.dsp);
        }
    }
    println!(
        "Playing \"{}\" ({segments} file(s), {} chapter(s)).",
        book.title,
        item.chapters.len()
    );
    player.play_queue(vec![item], 0);
    if let Some(pos) = resume_pos {
        player.seek(pos);
        println!("Resuming at {pos:.1}s.");
    }
    if let Some(mode) = sleep_mode {
        player.set_sleep_timer(Some(mode));
        println!("Sleep timer armed ({mode:?}).");
    }

    let interrupted = watch_interrupt(&runtime);

    // Poll the snapshot until the book finishes (or a duration sleep timer fires),
    // printing the current chapter as it advances.
    let mut last_chapter: Option<usize> = None;
    loop {
        if interrupted.load(std::sync::atomic::Ordering::SeqCst) {
            println!("\nInterrupted; stopping.");
            break;
        }
        let snap = player.snapshot();
        if snap.current_chapter != last_chapter {
            if let Some(ch) = snap.current_chapter {
                println!(
                    "  > chapter {}/{}  ({:.0}s of {:.0}s)",
                    ch + 1,
                    snap.chapter_count,
                    snap.position,
                    snap.duration.unwrap_or(0.0),
                );
            }
            last_chapter = snap.current_chapter;
        }
        if snap.ended {
            break;
        }
        if snap.sleep.is_some_and(|s| s.fired) {
            println!("Sleep timer elapsed; playback paused.");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }

    player.shutdown();
    let _ = runtime.block_on(worker.shutdown_ack());
    println!("Done.");
    // See `play`: exit now rather than hang in libmpv / libpipewire atexit cleanup.
    std::io::Write::flush(&mut std::io::stdout()).ok();
    std::process::exit(0);
}

/// Set a book's per-book playback overrides (Phase 7c-ii). Reads the current
/// book, updates the supplied settings without touching its cursor, then
/// prints the resolved profile.
pub(crate) async fn run_audiobook_settings(
    db: PathBuf,
    book_id: i64,
    speed: Option<f64>,
    smart_speed: Option<bool>,
    voice_boost: Option<bool>,
) -> Result<()> {
    use conservatory_core::db::{get_book, get_book_playback};
    use conservatory_core::resolve_book_profile;

    let worker = spawn_worker(db.clone()).context("spawning worker")?;
    let pool = ReadPool::new(db, 3).context("opening read pool")?;

    {
        let conn = pool.open().context("opening read pool")?;
        get_book(&conn, book_id)
            .context("reading the book")?
            .with_context(|| format!("no book with id {book_id}"))?;
    }
    worker
        .set_book_playback_overrides(book_id, speed, smart_speed, voice_boost)
        .await
        .context("saving playback overrides")?;

    let conn = pool.open().context("opening read pool")?;
    let playback = get_book_playback(&conn, book_id).context("reading playback")?;
    let profile = resolve_book_profile(playback.as_ref());
    println!(
        "book {book_id}: speed {:.2}x, smart_speed {}, voice_boost {}",
        profile.speed, profile.smart_speed, profile.voice_boost
    );
    worker.shutdown_ack().await.context("shutdown ack")?;
    Ok(())
}

/// Project a shelf row into the search grammar's [`SearchItem`] (the CLI twin of
/// the GUI `book_query::book_item`): split the comma-joined people back into the
/// multi-valued candidates, expose runtime as `duration:`.
fn book_search_item(r: &conservatory_core::db::BookListRow) -> SearchItem {
    let split = |d: &Option<String>| -> Vec<String> {
        d.as_deref()
            .map(|s| {
                s.split(", ")
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    SearchItem {
        title: r.title.clone(),
        authors: split(&r.author_display),
        narrators: split(&r.narrator_display),
        series: r.series_name.clone(),
        year: r.year,
        rating: r.rating,
        starred: r.starred,
        finished: r.finished,
        duration: (r.total_duration > 0.0).then_some(r.total_duration),
        ..SearchItem::default()
    }
}

fn print_book_rows(rows: &[conservatory_core::db::BookListRow], format: Format) {
    // h:mm of a duration in seconds, "-" when unknown (0).
    let dur = |secs: f64| -> String {
        if secs <= 0.0 {
            return "-".to_string();
        }
        let total = secs as u64;
        format!("{}:{:02}", total / 3600, (total % 3600) / 60)
    };
    let series = |r: &conservatory_core::db::BookListRow| match (&r.series_name, r.series_sequence)
    {
        (Some(s), Some(n)) => format!("{s} #{n}"),
        (Some(s), None) => s.clone(),
        _ => String::new(),
    };

    match format {
        Format::Tsv => {
            println!("id\ttitle\tauthor\tnarrator\tseries\tstate\tprogress\tduration\tstarred");
            for r in rows {
                let pct = progress_pct(r);
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{pct}%\t{}\t{}",
                    r.id,
                    r.title,
                    r.author_display.as_deref().unwrap_or(""),
                    r.narrator_display.as_deref().unwrap_or(""),
                    series(r),
                    r.state().as_str(),
                    dur(r.total_duration),
                    r.starred,
                );
            }
        }
        Format::Json => {
            print!("[");
            for (i, r) in rows.iter().enumerate() {
                if i > 0 {
                    print!(",");
                }
                print!(
                    "{{\"id\":{},\"title\":{:?},\"author\":{:?},\"narrator\":{:?},\"series\":{:?},\"state\":{:?},\"progress\":{},\"duration\":{:.1}}}",
                    r.id,
                    r.title,
                    r.author_display.as_deref().unwrap_or(""),
                    r.narrator_display.as_deref().unwrap_or(""),
                    series(r),
                    r.state().as_str(),
                    progress_pct(r),
                    r.total_duration,
                );
            }
            println!("]");
        }
        Format::Human => {
            if rows.is_empty() {
                println!("no audiobooks (import one with `audiobook import`)");
                return;
            }
            for r in rows {
                let mut line = format!("{:>4}  [{}]  {}", r.id, r.state().as_str(), r.title);
                if let Some(a) = &r.author_display {
                    line.push_str(&format!(" — {a}"));
                }
                let s = series(r);
                if !s.is_empty() {
                    line.push_str(&format!("  ({s})"));
                }
                if r.state() == conservatory_core::db::BookState::InProgress {
                    line.push_str(&format!("  {}%", progress_pct(r)));
                }
                println!("{line}");
            }
            println!("\n{} book(s)", rows.len());
        }
    }
}

/// Whole-percent progress through a book (0 when the total duration is unknown).
fn progress_pct(r: &conservatory_core::db::BookListRow) -> u32 {
    if r.finished {
        return 100;
    }
    if r.total_duration <= 0.0 {
        return 0;
    }
    ((r.position / r.total_duration) * 100.0).clamp(0.0, 100.0) as u32
}

#[cfg(test)]
mod audiobook_filter_tests {
    use super::book_search_item;
    use chrono::NaiveDate;
    use conservatory_core::db::BookListRow;
    use conservatory_core::search::{Field as SearchField, SortKey, State as SearchState};
    use vir_search::parse::parse;

    fn row() -> BookListRow {
        BookListRow {
            id: 1,
            title: "The Way of Kings".into(),
            subtitle: None,
            author_display: Some("Brandon Sanderson".into()),
            author_sort: Some("Sanderson, Brandon".into()),
            narrator_display: Some("Kate Reading, Michael Kramer".into()),
            series_name: Some("The Stormlight Archive".into()),
            series_sequence: Some(1.0),
            year: Some(2010),
            cover_path: None,
            accent_rgb: None,
            rating: 5,
            starred: true,
            position: 0.0,
            finished: true,
            last_played: None,
            total_duration: 3600.0,
        }
    }

    fn matches(expr: &str) -> bool {
        let today = NaiveDate::from_ymd_opt(2026, 6, 28).unwrap();
        conservatory_core::search::eval::evaluate(
            &parse::<SearchField, SearchState, SortKey>(expr).expr,
            &book_search_item(&row()),
            today,
        )
    }

    #[test]
    fn cli_mapping_filters_audiobook_fields() {
        assert!(matches("author:sanderson"));
        assert!(matches("narrator:kramer")); // second narrator, split from the join
        assert!(matches("series:stormlight"));
        assert!(matches("is:finished AND is:starred"));
        assert!(matches("rating:>=4 AND year:2010"));
        assert!(!matches("author:tolkien"));
        assert!(!matches("NOT is:finished"));
    }
}
