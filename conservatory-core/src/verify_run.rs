//! A verification run over a selection: which files were checked, what each
//! answer rests on, and what stayed unknown (issue #65).
//!
//! A cached verdict is a **hint**. It saves a decode when size, mtime, ctime,
//! and decoder all match, but it proves nothing about the bytes. A **receipt**
//! is proof: the SHA-256 of the bytes the decoder read, and it only counts while
//! the file still hashes to it. Neither ever stands in for a file that could not
//! be checked; those are reported as such and never stored.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::DateTime;
use serde_json::{Value, json};

use crate::db::VerifyResultRow;
use crate::mover::identity::sha256_file;
use crate::verify::{Decoder, Outcome, VerifyVerdict, check_file};

/// What the answer for one file rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// Decoded in this run.
    Decoded,
    /// The bytes hash to a stored receipt from the same decoder and profile.
    Receipt,
    /// A cached verdict whose file metadata and decoder still match.
    Cache,
    /// Nothing: the file was not verified.
    None,
}

impl Evidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decoded => "decoded",
            Self::Receipt => "receipt",
            Self::Cache => "cache",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VerifyOptions {
    /// Decode every file again, whatever is stored.
    pub force: bool,
    /// Bind each result to the SHA-256 of the checked bytes, and accept a stored
    /// result only when the file still has them.
    pub receipts: bool,
    /// Per-file decoder limit; `None` scales with the file size.
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileReport {
    /// Relative to the library root.
    pub path: String,
    pub outcome: Outcome,
    pub detail: Option<String>,
    pub evidence: Evidence,
    pub size: Option<i64>,
    pub sha256: Option<String>,
    pub decoder: Decoder,
    pub tool_version: Option<String>,
    /// When the decoder ran (unix seconds), which for stored evidence is earlier
    /// than this run.
    pub checked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerifyReport {
    /// In selection order.
    pub files: Vec<FileReport>,
    /// Stored verdicts that no longer applied, so the file was checked again.
    pub stale: usize,
    /// Fresh rows for `verify_results`. Holds only completed checks.
    pub rows: Vec<VerifyResultRow>,
}

/// The file metadata a stored verdict is keyed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: i64,
    mtime: i64,
    mtime_ns: i64,
    ctime_ns: i64,
    ino: u64,
}

impl Stamp {
    fn of(path: &Path) -> io::Result<Self> {
        let m = fs::metadata(path)?;
        if !m.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let ns = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
        Ok(Self {
            size: m.len() as i64,
            mtime: m.mtime(),
            mtime_ns: ns(m.mtime(), m.mtime_nsec()),
            ctime_ns: ns(m.ctime(), m.ctime_nsec()),
            ino: m.ino(),
        })
    }

    fn matches(&self, row: &VerifyResultRow) -> bool {
        row.file_size == self.size
            && row.file_mtime_ns == Some(self.mtime_ns)
            && row.file_ctime_ns == Some(self.ctime_ns)
    }
}

/// Verify `items` (library-relative path and DB format) under `root`. `stored`
/// is the matching slice of `verify_results`. Reads files and runs decoders;
/// writes nothing.
pub fn verify_selection(
    root: &Path,
    items: &[(String, Option<String>)],
    stored: &HashMap<String, VerifyResultRow>,
    opts: VerifyOptions,
    now: i64,
) -> VerifyReport {
    // Asked once per run: the version is part of what a verdict means.
    let versions = [Decoder::Flac, Decoder::Ffmpeg].map(|d| {
        let used = items
            .iter()
            .any(|(p, f)| Decoder::for_file(Path::new(p), f.as_deref()) == d);
        (d, used.then(|| d.version()).flatten())
    });
    let version = |d: Decoder| {
        versions
            .iter()
            .find(|(k, _)| *k == d)
            .and_then(|(_, v)| v.clone())
    };

    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len());
    let cursor = AtomicUsize::new(0);
    type Slot = (FileReport, Option<VerifyResultRow>, bool);
    let out: Mutex<Vec<(usize, Slot)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some((rel, format)) = items.get(i) else {
                        break;
                    };
                    let decoder = Decoder::for_file(Path::new(rel), format.as_deref());
                    let done = verify_one(
                        root,
                        rel,
                        decoder,
                        version(decoder),
                        stored.get(rel),
                        opts,
                        now,
                    );
                    out.lock().unwrap().push((i, done));
                }
            });
        }
    });

    let mut done = out.into_inner().unwrap();
    done.sort_by_key(|(i, _)| *i);
    let mut report = VerifyReport {
        files: Vec::with_capacity(done.len()),
        stale: 0,
        rows: Vec::new(),
    };
    for (_, (file, row, stale)) in done {
        report.files.push(file);
        report.rows.extend(row);
        report.stale += usize::from(stale);
    }
    report
}

/// One file: its report, the row to store, and whether a stored verdict was
/// passed over as stale.
fn verify_one(
    root: &Path,
    rel: &str,
    decoder: Decoder,
    version: Option<String>,
    stored: Option<&VerifyResultRow>,
    opts: VerifyOptions,
    now: i64,
) -> (FileReport, Option<VerifyResultRow>, bool) {
    let path = root.join(rel);
    let mut file = FileReport {
        path: rel.to_string(),
        outcome: Outcome::Missing,
        detail: None,
        evidence: Evidence::None,
        size: None,
        sha256: None,
        decoder,
        tool_version: version.clone(),
        checked_at: None,
    };
    let unknown = |mut file: FileReport, outcome, detail: Option<String>, stale| {
        file.outcome = outcome;
        file.detail = detail;
        file.sha256 = None;
        (file, None, stale)
    };

    let stamp = match Stamp::of(&path) {
        Ok(s) => s,
        Err(e) => {
            let (outcome, detail) = Outcome::from_io(&e);
            return unknown(file, outcome, detail, false);
        }
    };
    file.size = Some(stamp.size);

    // A verdict from another decoder, version, or profile answers a different
    // question.
    let same_check = |r: &&VerifyResultRow| {
        version.is_some()
            && r.tool.as_deref() == Some(decoder.name())
            && r.tool_version == version
            && r.profile.as_deref() == Some(decoder.profile())
    };
    let usable = stored.filter(same_check);

    if opts.receipts {
        match sha256_file(&path) {
            Ok(d) => file.sha256 = Some(d),
            Err(e) => {
                let (outcome, detail) = Outcome::from_io(&e);
                return unknown(file, outcome, detail, false);
            }
        }
    }
    let reusable = usable.filter(|r| {
        if opts.receipts {
            r.sha256.is_some() && r.sha256 == file.sha256
        } else {
            stamp.matches(r)
        }
    });
    if !opts.force
        && let Some(row) = reusable
    {
        file.outcome = Outcome::Checked(row.verdict);
        file.detail = row.detail.clone();
        file.sha256 = row.sha256.clone();
        file.evidence = if opts.receipts {
            Evidence::Receipt
        } else {
            Evidence::Cache
        };
        file.checked_at = Some(row.checked_at);
        return (file, None, false);
    }
    let stale = !opts.force && stored.is_some();

    if version.is_none() {
        let why = format!("{} not found on PATH", decoder.name());
        return unknown(file, Outcome::DecoderUnavailable, Some(why), stale);
    }
    let timeout = opts
        .timeout
        .unwrap_or_else(|| crate::verify::default_timeout(stamp.size as u64));
    let (outcome, detail) = check_file(&path, decoder, timeout);

    // The verdict and digest describe one unchanging file or they describe
    // nothing. ctime moves on every write, even one that restores the mtime.
    match Stamp::of(&path) {
        Ok(after) if after == stamp => {}
        Ok(_) => {
            let why = "changed while it was being checked".to_string();
            return unknown(file, Outcome::Changed, Some(why), stale);
        }
        Err(e) => {
            let (outcome, detail) = Outcome::from_io(&e);
            return unknown(file, outcome, detail, stale);
        }
    }
    let Outcome::Checked(verdict) = outcome else {
        return unknown(file, outcome, detail, stale);
    };

    file.outcome = outcome;
    file.detail = detail.clone();
    file.evidence = Evidence::Decoded;
    file.checked_at = Some(now);
    let row = VerifyResultRow {
        file_path: rel.to_string(),
        file_size: stamp.size,
        file_mtime: stamp.mtime,
        file_mtime_ns: Some(stamp.mtime_ns),
        file_ctime_ns: Some(stamp.ctime_ns),
        verdict,
        detail,
        checked_at: now,
        tool: Some(decoder.name().to_string()),
        tool_version: version,
        profile: Some(decoder.profile().to_string()),
        sha256: file.sha256.clone(),
    };
    (file, Some(row), stale)
}

/// The version of the exported manifest's shape. Additive changes keep it.
pub const MANIFEST_SCHEMA: &str = "conservatory.verification/1";

impl VerifyReport {
    /// Files per outcome, keyed by [`Outcome::as_str`].
    pub fn counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for f in &self.files {
            *counts.entry(f.outcome.as_str()).or_default() += 1;
        }
        counts
    }

    pub fn count(&self, outcome: Outcome) -> usize {
        self.files.iter().filter(|f| f.outcome == outcome).count()
    }

    /// Files a decoder has judged, now or in the stored evidence.
    pub fn verified(&self) -> usize {
        self.files
            .iter()
            .filter(|f| matches!(f.outcome, Outcome::Checked(_)))
            .count()
    }

    pub fn corrupt(&self) -> usize {
        self.count(Outcome::Checked(VerifyVerdict::Corrupt))
    }

    /// Whether every selected file has a verdict.
    pub fn complete(&self) -> bool {
        self.verified() == self.files.len()
    }

    /// The portable manifest: what was selected, what each result rests on, and
    /// what the checks cannot show. Paths are library-relative, so it reads the
    /// same wherever the library is mounted.
    pub fn manifest(&self, query: &str, now: i64) -> Value {
        let time = |t: i64| DateTime::from_timestamp(t, 0).map(|t| t.to_rfc3339());
        let mut tools: BTreeMap<&str, Value> = BTreeMap::new();
        for f in &self.files {
            tools.entry(f.decoder.name()).or_insert_with(|| {
                json!({
                    "tool": f.decoder.name(),
                    "version": f.tool_version,
                    "profile": f.decoder.profile(),
                    "checks": f.decoder.proves(),
                })
            });
        }
        json!({
            "schema": MANIFEST_SCHEMA,
            "created_at": time(now),
            "scope": {
                "query": query,
                "selected": self.files.len(),
                "verified": self.verified(),
                "complete": self.complete(),
            },
            "counts": self.counts(),
            "checks": tools.into_values().collect::<Vec<_>>(),
            "limits": [
                "Covers only the selected files.",
                "Evidence \"cache\" is a hint: file metadata matched an earlier check, the bytes were not read.",
                "A sha256 on cached evidence is the digest at checked_at, not a new reading.",
                "A clean decode shows the stream is intact, not that it matches the original release.",
            ],
            "files": self.files.iter().map(|f| json!({
                "path": f.path,
                "outcome": f.outcome.as_str(),
                "detail": f.detail,
                "evidence": f.evidence.as_str(),
                "size": f.size,
                "sha256": f.sha256,
                "tool": f.decoder.name(),
                "checked_at": f.checked_at.and_then(time),
            })).collect::<Vec<_>>(),
        })
    }
}
