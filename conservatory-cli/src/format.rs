//! Small output helpers shared by the report-producing verbs.

use std::borrow::Cow;
use std::path::Path;

use serde_json::Value;

/// "on" / "off" for a module-enabled flag (the `debug dsp` / `dsp show` surface).
pub(crate) fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

/// Format a duration in seconds as `H:MM:SS` (or `M:SS` under an hour), for the
/// stats readout.
#[cfg(feature = "podcasts")]
pub(crate) fn fmt_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Print one JSON document. Every `--format json` / `--json` output goes through
/// here, so strings are escaped by a real serializer.
pub(crate) fn print_json(value: &Value) {
    println!("{value}");
}

/// A TSV field: a tab or line break in the data must not become a column or a
/// row. `\t`, `\n`, `\r`, and `\\` are written as those two characters.
pub(crate) fn tsv(field: &str) -> Cow<'_, str> {
    if !field.contains(['\t', '\n', '\r', '\\']) {
        return Cow::Borrowed(field);
    }
    let escaped = field
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    Cow::Owned(escaped)
}

/// A path as a TSV field.
pub(crate) fn tsv_path(path: &Path) -> String {
    tsv(&path.to_string_lossy()).into_owned()
}

pub(crate) fn opt<T: std::fmt::Display>(value: &Option<T>) -> String {
    value.as_ref().map_or_else(|| "-".to_string(), T::to_string)
}

pub(crate) fn join(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_string()
    } else {
        values.join(", ")
    }
}

pub(crate) fn num_of(n: Option<u32>, total: Option<u32>) -> String {
    match (n, total) {
        (Some(n), Some(t)) => format!("{n}/{t}"),
        (Some(n), None) => n.to_string(),
        _ => "-".to_string(),
    }
}

pub(crate) fn num_of_f(track: Option<f64>, album: Option<f64>) -> String {
    match (track, album) {
        (None, None) => "-".to_string(),
        _ => format!("track {} / album {}", opt(&track), opt(&album)),
    }
}

#[cfg(test)]
mod tests {
    use super::tsv;

    #[test]
    fn tsv_fields_stay_on_one_line_and_in_one_column() {
        assert_eq!(tsv("It's \"fine\" — Björk"), "It's \"fine\" — Björk");
        assert_eq!(tsv("a\tb\r\nc\\d"), "a\\tb\\r\\nc\\\\d");
    }
}
