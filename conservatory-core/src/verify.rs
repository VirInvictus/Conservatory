//! Audio-file integrity verification (Phase 8a, roadmap "Phase 8 / 8a").
//!
//! Decode-verify a file and classify it into Lattice's four tiers. FLAC goes
//! through `flac -t` (authoritative: it MD5-verifies the decoded stream, so it
//! catches bit-rot and truncation a plain decode misses); everything else goes
//! through a strict `ffmpeg` decode to a null sink. Both are external tools
//! (ATTRIBUTIONS.md, spec §11), shelled out the same way as `rsgain`
//! (`replaygain.rs`) and `ffprobe` (`conservatory-audiobooks`); a player decoder
//! was rejected because it is lenient by design and would weaken the verdicts.
//!
//! Only a decoder that ran and rejected the audio makes a file CORRUPT. A missing
//! file, a missing or crashed decoder, a timeout, and an unreadable disk are
//! their own [`Outcome`]s (issue #65). `verify_run` turns single checks into a
//! run with cached results, receipts, and a manifest.
//!
//! The shell-out wrappers are thin; the *classification* (which tier a tool's
//! exit + stderr maps to) is factored into pure functions so it is unit-tested
//! without the binaries present.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::mover::identity::sha256_file;

/// The integrity verdict for one file (Lattice's four tiers), ordered by
/// severity. Stored in the DB as the lowercase string from [`Self::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyVerdict {
    /// Decoded clean.
    Ok,
    /// Audio intact; only a container / tag warning.
    Metadata,
    /// Decoded to the end but the tool complained (or there was trailing data).
    Suspect,
    /// The decoder errored, or a FLAC decoded fewer samples than declared.
    Corrupt,
}

impl VerifyVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            VerifyVerdict::Ok => "ok",
            VerifyVerdict::Metadata => "metadata",
            VerifyVerdict::Suspect => "suspect",
            VerifyVerdict::Corrupt => "corrupt",
        }
    }

    /// The Lattice scriptable contract keys its non-zero exit on this.
    pub fn is_corrupt(self) -> bool {
        matches!(self, VerifyVerdict::Corrupt)
    }
}

impl std::str::FromStr for VerifyVerdict {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, ()> {
        match s {
            "ok" => Ok(VerifyVerdict::Ok),
            "metadata" => Ok(VerifyVerdict::Metadata),
            "suspect" => Ok(VerifyVerdict::Suspect),
            "corrupt" => Ok(VerifyVerdict::Corrupt),
            _ => Err(()),
        }
    }
}

/// What a check of one file established. Everything but `Checked` means the
/// audio's condition is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Checked(VerifyVerdict),
    /// No file at the path.
    Missing,
    /// The file is there but could not be read (permissions, an I/O error).
    Unreadable,
    /// The decoder is not installed, or lacks the codec.
    DecoderUnavailable,
    /// The decoder could not be run or died before giving an answer.
    DecoderError,
    TimedOut,
    /// The file changed during the check, so the result fits neither version.
    Changed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checked(v) => v.as_str(),
            Self::Missing => "missing",
            Self::Unreadable => "unreadable",
            Self::DecoderUnavailable => "decoder_unavailable",
            Self::DecoderError => "decoder_error",
            Self::TimedOut => "timeout",
            Self::Changed => "changed",
        }
    }

    /// The outcome of failing to read the file itself.
    pub(crate) fn from_io(e: &io::Error) -> (Self, Option<String>) {
        match e.kind() {
            io::ErrorKind::NotFound => (Self::Missing, None),
            _ => (Self::Unreadable, Some(e.to_string())),
        }
    }
}

/// The external tool that checks a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoder {
    Flac,
    Ffmpeg,
}

impl Decoder {
    /// `flac` for FLAC (`format` is the DB's `tracks.format`; the extension is
    /// the fallback), `ffmpeg` for the rest.
    pub fn for_file(path: &Path, format: Option<&str>) -> Self {
        let flac = |s: &str| s.eq_ignore_ascii_case("flac");
        let by_extension = || path.extension().and_then(|e| e.to_str()).is_some_and(flac);
        if format.is_some_and(flac) || by_extension() {
            Self::Flac
        } else {
            Self::Ffmpeg
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Ffmpeg => "ffmpeg",
        }
    }

    /// Names the arguments and classification rules behind a verdict. Change it
    /// with either, so stored results from the old rules are checked again.
    pub fn profile(self) -> &'static str {
        match self {
            Self::Flac => "flac-test/1",
            Self::Ffmpeg => "ffmpeg-null/1",
        }
    }

    /// What a clean result means, for the manifest.
    pub fn proves(self) -> &'static str {
        match self {
            Self::Flac => {
                "full decode, checked against the MD5 stored in the stream when it has one"
            }
            Self::Ffmpeg => {
                "full decode without decoder errors; the format carries no checksum of the audio"
            }
        }
    }

    /// The first line of the tool's version output, or `None` if it cannot run.
    pub fn version(self) -> Option<String> {
        let flag = match self {
            Self::Flac => "--version",
            Self::Ffmpeg => "-version",
        };
        let out = Command::new(self.name()).arg(flag).output().ok()?;
        let line = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()?
            .trim()
            .to_string();
        (out.status.success() && !line.is_empty()).then_some(line)
    }

    fn command(self, path: &Path) -> Command {
        let mut cmd = Command::new(self.name());
        match self {
            Self::Flac => cmd.args(["-t", "-s", "--"]).arg(path),
            Self::Ffmpeg => cmd
                .args(["-v", "warning", "-nostdin", "-i"])
                .arg(path)
                .args(["-f", "null", "-"]),
        };
        cmd
    }
}

/// A limit no healthy file reaches: two minutes, plus a second per 512 KiB.
pub fn default_timeout(size: u64) -> Duration {
    Duration::from_secs(120 + size / (512 * 1024))
}

/// Decode-verify one file, returning what was established and a short detail
/// (`None` when there is nothing to add).
pub fn check_file(path: &Path, decoder: Decoder, timeout: Duration) -> (Outcome, Option<String>) {
    // Opened here first: the decoders report an absent or forbidden file with
    // the same exit status as a damaged one.
    if let Err(e) = std::fs::File::open(path) {
        return Outcome::from_io(&e);
    }
    let name = decoder.name();
    let (status, stderr) = match run_limited(decoder.command(path), timeout) {
        Ok(Some(done)) => done,
        Ok(None) => {
            let why = format!("{name} gave no answer in {}s", timeout.as_secs());
            return (Outcome::TimedOut, Some(why));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let why = format!("{name} not found on PATH");
            return (Outcome::DecoderUnavailable, Some(why));
        }
        Err(e) => return (Outcome::DecoderError, Some(format!("running {name}: {e}"))),
    };
    if status.code().is_none() {
        return (Outcome::DecoderError, Some(format!("{name}: {status}")));
    }
    if !status.success()
        && let Some(outcome) = tool_failure(&stderr)
    {
        return (outcome, first_meaningful_line(&stderr));
    }
    let (verdict, detail) = match decoder {
        Decoder::Flac => classify_flac(status.success(), &stderr),
        Decoder::Ffmpeg => classify_ffmpeg(status.success(), &stderr),
    };
    // A failing disk also makes a decoder complain. Bad audio is a claim about
    // bytes that can be read.
    if verdict.is_corrupt()
        && let Err(e) = sha256_file(path)
    {
        return Outcome::from_io(&e);
    }
    (Outcome::Checked(verdict), detail)
}

/// A failed run whose message blames the tool, not the audio.
fn tool_failure(stderr: &str) -> Option<Outcome> {
    let low = stderr.to_ascii_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|m| low.contains(m));
    if has(&[
        "decoder not found",
        "no decoder found",
        "unknown decoder",
        "error while loading shared libraries",
    ]) {
        Some(Outcome::DecoderUnavailable)
    } else if has(&["cannot allocate memory", "memory allocation"]) {
        Some(Outcome::DecoderError)
    } else {
        None
    }
}

/// Run `cmd` to completion and return its status and stderr, or `None` if it
/// had to be killed at `timeout`.
fn run_limited(mut cmd: Command, timeout: Duration) -> io::Result<Option<(ExitStatus, String)>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drained on its own thread so a chatty decoder cannot fill the pipe and
    // stall. Left behind on a timeout: anything the child spawned may still
    // hold the pipe open.
    let mut pipe = child.stderr.take().expect("stderr is piped");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    Ok(Some((status, reader.join().unwrap_or_default())))
}

/// Classify a `flac -t` run. `flac -t` is effectively binary: it verifies the
/// audio stream and its MD5, so a non-zero exit means a bad stream (corruption
/// or truncation, "decoded fewer samples than declared"). A clean exit is OK
/// regardless of any benign tag note `-s` did not suppress. Pure.
pub fn classify_flac(exit_ok: bool, stderr: &str) -> (VerifyVerdict, Option<String>) {
    if exit_ok {
        (VerifyVerdict::Ok, None)
    } else {
        (VerifyVerdict::Corrupt, first_meaningful_line(stderr))
    }
}

/// Hard-error substrings: their presence (or a non-zero exit) means the decoder
/// could not read the audio, so the file is CORRUPT.
const FFMPEG_ERROR_MARKERS: &[&str] = &[
    "invalid data",
    "error while decoding",
    "error reading",
    "could not",
    "failed to read",
    "no such file",
    "header missing",
    "moov atom not found",
    "partial file",
    "end of file",
];

/// Softer markers: the decode reached the end but the tool flagged something, so
/// the file is SUSPECT (worth a human look, not a hard failure).
const FFMPEG_SUSPECT_MARKERS: &[&str] = &[
    "trailing",
    "non-monotonous",
    "non monotonically",
    "discontinuity",
    "overread",
    "concealing",
];

/// Benign `ffmpeg` notes that say nothing about integrity: a clean file routinely
/// emits these, so they must not flag it. Filtered out before classification (an
/// mp3's "Estimating duration from bitrate" was mislabelling every clean mp3).
const FFMPEG_BENIGN_MARKERS: &[&str] = &[
    "estimating duration",
    "using bitrate to estimate",
    "could not find codec parameters", // ffmpeg often recovers; not an audio error
];

/// Classify an `ffmpeg -f null` decode from its exit status and (`-v warning`)
/// stderr. Benign notes are filtered first; then a non-zero exit or any
/// hard-error marker is CORRUPT, a softer marker is SUSPECT, any other surviving
/// note (a real container/tag warning) is METADATA, and nothing left on a clean
/// exit is OK. Pure (the fuzzy logic, tested without ffmpeg). Case-insensitive.
pub fn classify_ffmpeg(exit_ok: bool, stderr: &str) -> (VerifyVerdict, Option<String>) {
    // The meaningful lines: non-blank and not pure benign noise.
    let meaningful: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| {
            let low = l.to_ascii_lowercase();
            !FFMPEG_BENIGN_MARKERS.iter().any(|m| low.contains(m))
        })
        .collect();
    let detail = meaningful.first().map(|l| l.to_string());
    let joined = meaningful.join("\n").to_ascii_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|m| joined.contains(m));

    if !exit_ok || has(FFMPEG_ERROR_MARKERS) {
        (
            VerifyVerdict::Corrupt,
            detail.or_else(|| first_meaningful_line(stderr)),
        )
    } else if has(FFMPEG_SUSPECT_MARKERS) {
        (VerifyVerdict::Suspect, detail)
    } else if meaningful.is_empty() {
        (VerifyVerdict::Ok, None)
    } else {
        (VerifyVerdict::Metadata, detail)
    }
}

/// The first non-blank stderr line, trimmed, as the stored detail.
fn first_meaningful_line(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

/// Whether `flac` is on `PATH` (so the CLI can warn helpfully up front).
pub fn flac_available() -> bool {
    Decoder::Flac.version().is_some()
}

/// Whether `ffmpeg` is on `PATH`.
pub fn ffmpeg_available() -> bool {
    Decoder::Ffmpeg.version().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flac_clean_exit_is_ok() {
        assert_eq!(classify_flac(true, ""), (VerifyVerdict::Ok, None));
        // A benign tag note on a clean exit does not downgrade.
        assert_eq!(
            classify_flac(true, "flac: WARNING: skipping unknown ID3v2 tag"),
            (VerifyVerdict::Ok, None)
        );
    }

    #[test]
    fn flac_nonzero_exit_is_corrupt_with_detail() {
        let (v, d) = classify_flac(
            false,
            "\nfile.flac: ERROR while decoding data\nstate = FLAC__STREAM_DECODER_ERROR",
        );
        assert_eq!(v, VerifyVerdict::Corrupt);
        assert_eq!(d.as_deref(), Some("file.flac: ERROR while decoding data"));
    }

    #[test]
    fn ffmpeg_clean_is_ok() {
        assert_eq!(classify_ffmpeg(true, ""), (VerifyVerdict::Ok, None));
        assert_eq!(
            classify_ffmpeg(true, "   \n  \n"),
            (VerifyVerdict::Ok, None)
        );
    }

    #[test]
    fn ffmpeg_hard_error_is_corrupt() {
        let (v, _) = classify_ffmpeg(true, "[mp3 @ 0x..] Error while decoding stream");
        assert_eq!(v, VerifyVerdict::Corrupt);
        // A non-zero exit alone (e.g. could not open) is corrupt.
        let (v2, _) = classify_ffmpeg(false, "");
        assert_eq!(v2, VerifyVerdict::Corrupt);
        // "Invalid data found when processing input" is the classic header break.
        let (v3, d3) = classify_ffmpeg(
            true,
            "[matroska @ 0x..] Invalid data found when processing input",
        );
        assert_eq!(v3, VerifyVerdict::Corrupt);
        assert!(d3.unwrap().contains("Invalid data"));
    }

    #[test]
    fn ffmpeg_trailing_is_suspect() {
        let (v, d) = classify_ffmpeg(true, "[mp3 @ 0x..] Trailing data found in the stream");
        assert_eq!(v, VerifyVerdict::Suspect);
        assert!(d.unwrap().contains("Trailing"));
    }

    #[test]
    fn ffmpeg_benign_note_is_metadata() {
        // Non-empty stderr that is neither a hard error nor a suspect marker:
        // audio decoded, only a container/tag note survived.
        let (v, _) = classify_ffmpeg(true, "[mp4 @ 0x..] multiple edit list entries, a/v desync");
        assert_eq!(v, VerifyVerdict::Metadata);
    }

    #[test]
    fn ffmpeg_bitrate_note_is_ok_not_metadata() {
        // The benign "estimating duration" note every clean mp3 emits must not
        // flag the file (the e2e regression that motivated the allowlist).
        let (v, d) = classify_ffmpeg(
            true,
            "[mp3 @ 0x..] Estimating duration from bitrate, this may be inaccurate",
        );
        assert_eq!(v, VerifyVerdict::Ok);
        assert_eq!(d, None);
        // Benign note alongside a real error: the error still wins.
        let (v2, _) = classify_ffmpeg(
            true,
            "[mp3 @ 0x..] Estimating duration from bitrate\n[mp3 @ 0x..] Error while decoding stream",
        );
        assert_eq!(v2, VerifyVerdict::Corrupt);
    }

    #[test]
    fn verdict_string_round_trips() {
        for v in [
            VerifyVerdict::Ok,
            VerifyVerdict::Metadata,
            VerifyVerdict::Suspect,
            VerifyVerdict::Corrupt,
        ] {
            assert_eq!(v.as_str().parse(), Ok(v));
        }
        assert!("bogus".parse::<VerifyVerdict>().is_err());
    }

    #[test]
    fn flac_detection() {
        let pick = |p: &str, f| Decoder::for_file(Path::new(p), f);
        assert_eq!(pick("/x/y.flac", None), Decoder::Flac);
        assert_eq!(pick("/x/y.FLAC", None), Decoder::Flac);
        assert_eq!(pick("/x/y.mp3", Some("flac")), Decoder::Flac); // format wins
        assert_eq!(pick("/x/y.mp3", Some("mp3")), Decoder::Ffmpeg);
        assert_eq!(pick("/x/y.opus", None), Decoder::Ffmpeg);
    }

    #[test]
    fn a_missing_codec_is_the_tools_problem() {
        for msg in [
            "Decoding requested, but no decoder found for: ape",
            "Error opening input files: Decoder not found",
            "flac: error while loading shared libraries: libFLAC.so.14",
        ] {
            assert_eq!(
                tool_failure(msg),
                Some(Outcome::DecoderUnavailable),
                "{msg}"
            );
        }
        assert_eq!(tool_failure("Error while decoding stream #0:0"), None);
    }

    #[test]
    fn a_stuck_or_killed_decoder_is_not_a_verdict() {
        let sh = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let start = Instant::now();
        // The sleep outlives the shell and keeps stderr open.
        let r = run_limited(sh("sleep 20 & wait"), Duration::from_millis(100)).unwrap();
        assert!(r.is_none());
        assert!(start.elapsed() < Duration::from_secs(10));

        let (status, _) = run_limited(sh("kill -9 $$"), Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), None);

        // More stderr than a pipe holds.
        let (status, err) = run_limited(
            sh("head -c 300000 /dev/zero | tr '\\0' x >&2; exit 3"),
            Duration::from_secs(10),
        )
        .unwrap()
        .unwrap();
        assert_eq!((status.code(), err.len()), (Some(3), 300_000));
    }
}
