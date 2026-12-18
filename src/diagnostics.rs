//! Per-page diagnostic capture for pages that render blank or fail to load.
//!
//! A page can come back empty or broken for reasons the on-screen output
//! alone does not explain: a server that answered with a stub, a redirect to
//! a bot check, a body too small to hold a document. This module captures
//! what was actually fetched — URL, status, body size, headers, the HTML
//! itself — plus what the parser made of it (element and style counts) and
//! the tail of the log, and saves it to a fixed folder the moment the user
//! asks.
//!
//! Nothing here is site-specific: every page's capture is assembled the same
//! way from the same generic sources, and saving it touches nothing but the
//! page's own fetched content.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How many log lines the ring buffer keeps for a report.
const LOG_TAIL_LINES: usize = 2000;

/// What the diagnostics folder is called under the system temp dir.
pub const DIAGNOSTICS_DIR_NAME: &str = "aruto-diagnostics";

/// Everything captured about one page's last navigation.
///
/// The report is assembled in pieces as the navigation proceeds (the fetch
/// answer first, the parse result once the page exists) and saved whole when
/// the user asks for it.
#[derive(Debug, Clone)]
pub struct DiagnosticReport {
    /// The URL the navigation started from, before any redirect.
    pub requested_url: String,
    /// Where the fetch ended up after redirects.
    pub final_url: String,
    /// HTTP status, or 0 when the answer never arrived (a network error).
    pub status: u16,
    /// Size of the response body in bytes.
    pub body_size: usize,
    /// Response headers as received; cookie values are masked when the
    /// report is rendered (see [`redact_headers`]), never stored masked.
    pub headers: Vec<(String, String)>,
    /// The fetched HTML, exactly as decoded.
    pub html: String,
    /// Element count after parsing, or `None` when parsing failed.
    pub element_count: Option<usize>,
    /// Style count after parsing, or `None` when parsing failed.
    pub style_count: Option<usize>,
    /// The tail of the log at capture time, one entry per line.
    pub log_tail: Vec<String>,
    /// The navigation error, when it failed, as `CODE: reason`.
    pub error: Option<String>,
    /// When the report was saved, for the file name.
    pub saved_at: String,
}

/// Headers whose values must never leave the machine.
const SECRET_HEADERS: [&str; 2] = ["cookie", "set-cookie"];

/// Copy `headers` with cookie values masked.
///
/// Cookie headers carry session tokens; a diagnostics file is meant to be
/// shared for debugging, so their values are replaced with `<redacted>`.
/// Everything else — including the bot-check headers that explain a blank
/// page — passes through unchanged.
pub fn redact_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            if SECRET_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                (name.clone(), "<redacted>".to_string())
            } else {
                (name.clone(), value.clone())
            }
        })
        .collect()
}

/// Render a report as the text file saved to disk.
///
/// Cookie header values are masked here, at render time, so the file can
/// never carry a session token no matter what the caller stored.
pub fn render_report(report: &DiagnosticReport) -> String {
    let headers = redact_headers(&report.headers);
    let mut out = String::new();
    let _ = writeln!(out, "aruto diagnostics report");
    let _ = writeln!(out, "saved_at: {}", report.saved_at);
    let _ = writeln!(out, "requested_url: {}", report.requested_url);
    let _ = writeln!(
        out,
        "final_url: {}",
        if report.final_url.is_empty() {
            "(unknown)"
        } else {
            &report.final_url
        }
    );
    let _ = writeln!(
        out,
        "status: {}",
        if report.status == 0 {
            "unknown (no response)".to_string()
        } else {
            report.status.to_string()
        }
    );
    let _ = writeln!(out, "body_size: {} bytes", report.body_size);
    let _ = writeln!(out);
    let _ = writeln!(out, "--- response headers ---");
    if headers.is_empty() {
        let _ = writeln!(out, "(none)");
    } else {
        for (name, value) in &headers {
            let _ = writeln!(out, "{name}: {value}");
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "--- parse result ---");
    let _ = writeln!(
        out,
        "elements: {}",
        match report.element_count {
            Some(n) => n.to_string(),
            None => "parse failed".to_string(),
        }
    );
    let _ = writeln!(
        out,
        "styles: {}",
        match report.style_count {
            Some(n) => n.to_string(),
            None => "parse failed".to_string(),
        }
    );
    if let Some(err) = &report.error {
        let _ = writeln!(out, "error: {err}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "--- log tail (most recent last) ---");
    if report.log_tail.is_empty() {
        let _ = writeln!(out, "(empty)");
    } else {
        for line in &report.log_tail {
            let _ = writeln!(out, "{line}");
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "--- fetched HTML ({} bytes) ---", report.html.len());
    let _ = out.push_str(&report.html);
    out
}

/// The fixed diagnostics folder, created if it does not exist yet.
///
/// A fixed location under the system temp dir means the save never pops a
/// dialog and always lands somewhere findable; the toast on screen names
/// the file.
pub fn diagnostics_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(DIAGNOSTICS_DIR_NAME);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Save `report` into the diagnostics folder; returns the file's path.
///
/// The file name carries a UTC timestamp and a sanitised slug of the URL so
/// repeated captures of different pages (or the same page) do not overwrite
/// each other.
pub fn save_report(report: &DiagnosticReport) -> std::io::Result<PathBuf> {
    let dir = diagnostics_dir()?;
    let name = format!(
        "{}-{}.txt",
        report.saved_at.replace([':', '-'], ""),
        url_slug(&report.requested_url)
    );
    let path = dir.join(name);
    std::fs::write(&path, render_report(report))?;
    Ok(path)
}

/// A file-name-safe slug of a URL, short enough to keep names readable.
fn url_slug(url: &str) -> String {
    let cleaned: String = url
        .chars()
        .map(|ch| {
            if ch.is_control() || "\\/:*?\"<>|".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "page".to_string()
    } else {
        cleaned.chars().take(60).collect()
    }
}

/// A UTC timestamp like `20261219-120000`, safe in a file name.
///
/// Computed from the Unix epoch rather than pulled in a date crate: the only
/// job is a sortable, filesystem-safe stamp.
pub fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let time_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

/// Days since the Unix epoch to a civil (year, month, day) date.
///
/// Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(z: i64) -> (i64, u64, u64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------
// Log capture
// ---------------------------------------------------------------------------

static LOG_RING: Mutex<Option<VecDeque<String>>> = Mutex::new(None);

/// A `log::Log` that forwards every record to a wrapped logger and keeps the
/// last [`LOG_TAIL_LINES`] lines in the shared ring buffer for diagnostics
/// reports.
struct TeeLogger {
    inner: Box<dyn log::Log>,
}

impl log::Log for TeeLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        // Only records the wrapped logger accepts reach here (the `log`
        // macros check `enabled` first), so the ring holds exactly what
        // was printed, in order.
        let mut guard = LOG_RING.lock().unwrap_or_else(|e| e.into_inner());
        let ring = guard.get_or_insert_with(VecDeque::new);
        let level = record.level();
        let mut line = String::new();
        let _ = writeln!(line, "{:<5} {}: {}", level.as_str(), record.target(), record.args());
        ring.push_back(line);
        while ring.len() > LOG_TAIL_LINES {
            ring.pop_front();
        }
        drop(guard);
        self.inner.log(record);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Install the tee logger: everything env_logger would print, plus the ring
/// buffer [`log_tail`] reads from.
///
/// Replaces the bare env_logger init in `main` so the diagnostics report can
/// include the log tail without a second sink. The filter and default come
/// from the same place the old init did: `RUST_LOG`, defaulting to `info`.
pub fn init_logger() {
    let mut builder = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    );
    let logger = builder.build();
    let max_level = logger.filter();
    let tee = TeeLogger {
        inner: Box::new(logger),
    };
    if log::set_boxed_logger(Box::new(tee)).is_ok() {
        log::set_max_level(max_level);
    }
    // A logger is already installed (tests, or a double init): keep the
    // existing one and leave the ring buffer empty.
}

/// The most recent log lines, oldest first.
pub fn log_tail() -> Vec<String> {
    let mut guard = LOG_RING.lock().unwrap_or_else(|e| e.into_inner());
    let ring = guard.get_or_insert_with(VecDeque::new);
    ring.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> DiagnosticReport {
        DiagnosticReport {
            requested_url: "https://example.com/page?a=1".to_string(),
            final_url: "https://example.com/page?a=1".to_string(),
            status: 403,
            body_size: 1234,
            headers: vec![
                ("Content-Type".to_string(), "text/html".to_string()),
                ("Cookie".to_string(), "session=SECRET".to_string()),
                ("Set-Cookie".to_string(), "id=SECRET; Path=/".to_string()),
                ("x-amzn-waf-action".to_string(), "challenge".to_string()),
            ],
            html: "<html><body>stub</body></html>".to_string(),
            element_count: Some(12),
            style_count: Some(1),
            log_tail: vec![
                "INFO  aruto: Redirected example.com".to_string(),
                "WARN  aruto: body is tiny".to_string(),
            ],
            error: None,
            saved_at: "20261219-120000".to_string(),
        }
    }

    #[test]
    fn redact_masks_cookie_values_only() {
        let redacted = redact_headers(&sample_report().headers);
        let get = |name: &str| {
            redacted
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("cookie"), Some("<redacted>"));
        assert_eq!(get("set-cookie"), Some("<redacted>"));
        // Everything else — including the headers that explain a blank page —
        // passes through untouched.
        assert_eq!(get("content-type"), Some("text/html"));
        assert_eq!(get("x-amzn-waf-action"), Some("challenge"));
        assert!(!redacted
            .iter()
            .any(|(_, v)| v.contains("SECRET")));
    }

    #[test]
    fn render_report_contains_every_section() {
        let report = sample_report();
        let text = render_report(&report);
        assert!(text.contains("requested_url: https://example.com/page?a=1"));
        assert!(text.contains("final_url: https://example.com/page?a=1"));
        assert!(text.contains("status: 403"));
        assert!(text.contains("body_size: 1234 bytes"));
        assert!(text.contains("Content-Type: text/html"));
        assert!(text.contains("Cookie: <redacted>"));
        assert!(text.contains("elements: 12"));
        assert!(text.contains("styles: 1"));
        assert!(text.contains("Redirected example.com"));
        assert!(text.contains("<html><body>stub</body></html>"));
        // The raw cookie values must not appear anywhere in the file.
        assert!(!text.contains("SECRET"));
    }

    #[test]
    fn render_report_marks_missing_pieces() {
        let mut report = sample_report();
        report.status = 0;
        report.final_url = String::new();
        report.element_count = None;
        report.style_count = None;
        report.headers.clear();
        report.log_tail.clear();
        report.error = Some("ERR_CONNECTION_RESET: connection reset".to_string());
        let text = render_report(&report);
        assert!(text.contains("status: unknown (no response)"));
        assert!(text.contains("final_url: (unknown)"));
        assert!(text.contains("elements: parse failed"));
        assert!(text.contains("styles: parse failed"));
        assert!(text.contains("error: ERR_CONNECTION_RESET: connection reset"));
        assert!(text.contains("--- response headers ---\n(none)"));
        assert!(text.contains("--- log tail (most recent last) ---\n(empty)"));
    }

    #[test]
    fn url_slug_is_filesystem_safe() {
        // `:` `/` `?` and friends are illegal in Windows file names, so they
        // become underscores; the rest of the URL stays readable. `://` is
        // three characters, hence three underscores.
        assert_eq!(
            url_slug("https://example.com/a?b=c"),
            "https___example.com_a_b=c"
        );
        assert_eq!(url_slug(""), "page");
        // Characters a filesystem refuses go to underscores, and the slug is
        // capped so names stay readable.
        let slug = url_slug("https://example.com/<bad>:name|with*stuff");
        assert!(!slug.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']));
        assert!(url_slug(&"x".repeat(200)).chars().count() <= 60);
    }

    #[test]
    fn timestamp_is_utc_and_sortable() {
        let ts = utc_timestamp();
        assert_eq!(ts.len(), 15, "expected YYYYMMDD-HHMMSS, got {ts}");
        let (date, time) = ts.split_once('-').unwrap();
        assert_eq!(date.len(), 8);
        assert_eq!(time.len(), 6);
        assert!(date.parse::<u32>().unwrap() >= 20260101);
        // Two calls in sequence never sort earlier than the first.
        let ts2 = utc_timestamp();
        assert!(ts2 >= ts);
    }

    #[test]
    fn civil_from_days_matches_known_dates() {
        // Values cross-checked against Python's datetime (2026-12-19).
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(364), (1970, 12, 31));
        // 2026-12-19 is the day this feature was written.
        assert_eq!(civil_from_days(20_806), (2026, 12, 19));
        assert_eq!(civil_from_days(20_825), (2027, 1, 7));
        // A leap year: 2000-02-29 is 11_016 days after the epoch.
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn save_report_writes_a_readable_file() {
        let report = sample_report();
        let path = save_report(&report).expect("save into the diagnostics folder");
        assert!(path.starts_with(std::env::temp_dir()));
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "20261219120000-https___example.com_page_a=1.txt"
        );
        let text = std::fs::read_to_string(&path).expect("read the saved report");
        assert!(text.contains("requested_url: https://example.com/page?a=1"));
        assert!(text.contains("Cookie: <redacted>"));
        assert!(!text.contains("SECRET"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn log_tail_starts_empty_without_a_logger() {
        // No logger is installed in the test process, so the ring buffer has
        // nothing in it; reading it must not fail or block.
        let _ = log_tail();
    }
}