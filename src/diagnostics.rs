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
use url::Url;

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
    /// Response headers as received; secret values are masked when the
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

/// Headers whose values must never leave the machine. `authorization` and
/// the proxy variants carry credentials on every request, not only at
/// login; `cookie2`/`set-cookie2` are the same cookies under legacy names.
const SECRET_HEADERS: [&str; 6] = [
    "cookie",
    "set-cookie",
    "cookie2",
    "set-cookie2",
    "authorization",
    "proxy-authorization",
];

/// Copy `headers` with secret values masked.
///
/// Cookie and credential headers carry session tokens; a diagnostics file
/// is meant to be shared for debugging, so their values are replaced with
/// `<redacted>`. Everything else — including the bot-check headers that
/// explain a blank page — passes through unchanged.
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
/// Secret header values are masked here, at render time, so the file can
/// never carry a session token no matter what the caller stored. The same
/// goes for URL userinfo and query values via [`mask_url`]: a session token
/// in a query string would otherwise be written to disk in plain text.
pub fn render_report(report: &DiagnosticReport) -> String {
    let headers = redact_headers(&report.headers);
    let mut out = String::new();
    let _ = writeln!(out, "aruto diagnostics report");
    let _ = writeln!(out, "saved_at: {}", report.saved_at);
    let _ = writeln!(out, "requested_url: {}", mask_url(&report.requested_url));
    let _ = writeln!(
        out,
        "final_url: {}",
        if report.final_url.is_empty() {
            "(unknown)".to_string()
        } else {
            mask_url(&report.final_url)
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
    let _ = writeln!(
        out,
        "(note: the log covers every tab of this process, not just this \
         page — log lines carry no tab attribution, so per-tab splitting \
         would mean tagging every log call site)"
    );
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
/// each other. Two saves in the same second would still collide on that
/// name, so the file is created with `create_new` and a `-2`, `-3`, …
/// suffix on collision: a save never replaces an earlier one.
pub fn save_report(report: &DiagnosticReport) -> std::io::Result<PathBuf> {
    let dir = diagnostics_dir()?;
    let base = report_file_name(&report.saved_at, &report.requested_url);
    for attempt in 0.. {
        let name = if attempt == 0 {
            format!("{base}.txt")
        } else {
            format!("{base}-{}.txt", attempt + 1)
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                file.write_all(render_report(report).as_bytes())?;
                return Ok(path);
            }
            // Somebody already saved under this exact name this second:
            // take the next suffix instead of overwriting.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!("create_new only fails with AlreadyExists or a real error")
}

/// The base file name for a saved report: a sanitised stamp, then a URL slug.
///
/// The stamp comes from `saved_at`, which a caller builds; keep only
/// alphanumerics so nothing but digits can ever reach the path, no matter
/// what the caller put in it. A stamp with nothing alphanumeric left in it
/// (an empty string, or only punctuation) falls back to `unknown`: an empty
/// stamp would leave the name starting with the hyphen that joins it to the
/// slug. [`save_report`] appends `.txt`, plus a `-2`, `-3`, … suffix on
/// collision.
fn report_file_name(saved_at: &str, url: &str) -> String {
    let stamp: String = saved_at
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if stamp.is_empty() {
        format!("unknown-{}", url_slug(url))
    } else {
        format!("{stamp}-{}", url_slug(url))
    }
}

/// A file-name-safe slug of a URL, short enough to keep names readable.
///
/// The query string and the authority's userinfo never reach the file name:
/// query values can carry session tokens and userinfo carries credentials,
/// and a file name is as shareable as the report itself. Scheme, host and
/// path stay, so the name still says which page it is.
fn url_slug(url: &str) -> String {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let without_userinfo = match without_query.find("://") {
        Some(scheme_end) => {
            let (scheme, rest) = without_query.split_at(scheme_end + 3);
            let path_start = rest.find(['/', '\\']).unwrap_or(rest.len());
            let (authority, path) = rest.split_at(path_start);
            match authority.rsplit_once('@') {
                Some((_, host)) => format!("{scheme}{host}{path}"),
                None => without_query.to_string(),
            }
        }
        None => {
            // No scheme, but userinfo can still sit in front of the host
            // (`user:pass@example.com/path`): same rule as the scheme arm —
            // everything before the first path separator is the authority,
            // and the host is what follows the last `@`.
            let path_start = without_query
                .find(['/', '\\'])
                .unwrap_or(without_query.len());
            let (authority, path) = without_query.split_at(path_start);
            match authority.rsplit_once('@') {
                Some((_, host)) => format!("{host}{path}"),
                None => without_query.to_string(),
            }
        }
    };
    let cleaned: String = without_userinfo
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

/// A copy of `url` with its secret-bearing parts masked: the userinfo
/// (`user:password@`) becomes `***@`, and every query *value* becomes `***`
/// while the keys stay visible. Used for everything that reaches the log or
/// the saved report — a session token in a query string or a credential in
/// the authority would otherwise be written to disk in plain text. The
/// in-memory report keeps the raw URL; masking happens at render time.
pub fn mask_url(url: &str) -> String {
    let Ok(mut parsed) = url.parse::<Url>() else {
        // Not a parseable URL: mask anything that looks like userinfo or a
        // query rather than writing the input through untouched.
        return unparseable_url_masked(url);
    };
    let had_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
    if had_userinfo {
        parsed.set_password(None).ok();
        parsed.set_username("***").ok();
    }
    if parsed.query().is_some() {
        // Keep the keys, replace every value. The keys are re-encoded on
        // the way out, not pasted back verbatim: `query_pairs` hands back
        // the *decoded* key (`a%26b` comes back as `a&b`), and a decoded
        // key containing `&` or `=` would split the rejoined query into
        // extra pairs. `form_urlencoded` encodes each key properly;
        // `set_query` stores the string it is given as-is (it does not
        // re-encode), so this is the encoding that lands in the URL.
        let mut masked_query = String::new();
        {
            let mut serializer = url::form_urlencoded::Serializer::new(&mut masked_query);
            for (key, _) in parsed.query_pairs() {
                serializer.append_pair(key.as_ref(), "***");
            }
        }
        parsed.set_query(Some(&masked_query));
    }
    // The fragment never reaches the server; dropping it keeps the masked
    // URL the same shape as what was actually fetched (and matches what
    // [`unparseable_url_masked`] does).
    parsed.set_fragment(None);
    parsed.into()
}

/// Mask a URL the `url` crate could not parse, best-effort: everything
/// after a `@` up to the first `/`, `?` or `#` is userinfo, and the whole
/// query string is replaced rather than half-masked.
fn unparseable_url_masked(url: &str) -> String {
    let no_fragment = url.split('#').next().unwrap_or(url);
    let (before_query, had_query) = match no_fragment.split_once('?') {
        Some((b, _)) => (b, true),
        None => (no_fragment, false),
    };
    let scheme_sep = before_query.find("://");
    let (prefix, rest) = match scheme_sep {
        Some(i) => (&before_query[..i + 3], &before_query[i + 3..]),
        None => ("", before_query),
    };
    let path_start = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(path_start);
    let masked_authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("***@{host}"),
        None => authority.to_string(),
    };
    let mut out = format!("{prefix}{masked_authority}{path}");
    if had_query {
        out.push_str("?***");
    }
    out
}

/// Mask every URL-shaped token inside a formatted error message.
///
/// `reqwest::Error`'s `Debug` and `Display` embed the full request URL —
/// `url: "https://…"` and `… for url (https://…)` — and a source chain can
/// carry it too, so an error string written to the log or the report would
/// leak whatever the URL carries. This walks the text, finds tokens that
/// contain `://` and runs each through [`mask_url`]; everything else passes
/// through untouched, so the formatting and the classification keywords the
/// error handling matches on (`TimedOut`, `Connect`, `dns`, …) survive.
///
/// Token boundaries are whitespace, quotes, brackets and angle brackets —
/// the wrappers `Debug`/`Display` use around a URL. Punctuation that can
/// legitimately appear inside a URL (`.`, `,`, `;`, `=`) is not a boundary,
/// so a token is never split mid-URL. A URL that itself contains brackets
/// (rare, e.g. a Wikipedia path) is masked up to the bracket; the fragment
/// outside it stays as-is.
pub fn mask_error_text(text: &str) -> String {
    let is_boundary = |ch: char| {
        matches!(
            ch,
            ' ' | '\t' | '\n' | '\r' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
        )
    };
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    for ch in text.chars() {
        if is_boundary(ch) {
            mask_token_into(&mut token, &mut out);
            out.push(ch);
        } else {
            token.push(ch);
        }
    }
    mask_token_into(&mut token, &mut out);
    out
}

/// Append `token` to `out`, masked when it looks like a URL.
fn mask_token_into(token: &mut String, out: &mut String) {
    if token.is_empty() {
        return;
    }
    if token.contains("://") {
        out.push_str(&mask_url(token));
    } else {
        out.push_str(token);
    }
    token.clear();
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
        let level = record.level();
        let mut line = String::new();
        let _ = writeln!(line, "{:<5} {}: {}", level.as_str(), record.target(), record.args());
        let mut guard = LOG_RING.lock().unwrap_or_else(|e| e.into_inner());
        let ring = guard.get_or_insert_with(VecDeque::new);
        push_log_line(ring, line);
        drop(guard);
        self.inner.log(record);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Append one formatted line to a log ring, dropping the oldest lines once
/// it grows past [`LOG_TAIL_LINES`].
///
/// Split out from [`TeeLogger::log`] so a test can push into a ring of its
/// own instead of the process-wide [`LOG_RING`].
fn push_log_line(ring: &mut VecDeque<String>, line: String) {
    ring.push_back(line);
    while ring.len() > LOG_TAIL_LINES {
        ring.pop_front();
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
///
/// The ring is process-wide, not per tab: log lines carry no tab
/// attribution, and tagging every call site would touch the whole codebase
/// for little gain. `render_report` says this in the saved file.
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
        // Query keys stay, query values are masked (see [`mask_url`]).
        assert!(text.contains("requested_url: https://example.com/page?a=***"));
        assert!(text.contains("final_url: https://example.com/page?a=***"));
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
        // Nor the raw query value.
        assert!(!text.contains("a=1"));
        // The log-tail section says the ring covers every tab.
        assert!(text.contains("(note: the log covers every tab"));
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
        // The log-tail header is followed by the every-tab note (finding
        // 7b), then the empty marker.
        assert!(text.contains("--- log tail (most recent last) ---\n(note:"));
        assert!(text.contains("call site)\n(empty)\n"));
    }

    #[test]
    fn url_slug_is_filesystem_safe() {
        // `:` `/` and friends are illegal in Windows file names, so they
        // become underscores; the rest of the URL stays readable. `://` is
        // three characters, hence three underscores. The query never reaches
        // the name at all (finding 2), so `?b=c` is gone, not just escaped.
        assert_eq!(url_slug("https://example.com/a?b=c"), "https___example.com_a");
        assert_eq!(url_slug(""), "page");
        // Characters a filesystem refuses go to underscores, and the slug is
        // capped so names stay readable.
        let slug = url_slug("https://example.com/<bad>:name|with*stuff");
        assert!(!slug.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']));
        assert!(url_slug(&"x".repeat(200)).chars().count() <= 60);
    }

    #[test]
    fn url_slug_drops_userinfo_query_and_fragment() {
        // A file name is as shareable as the report itself, so credentials
        // and query values must not survive into it (finding 2).
        let slug = url_slug("https://user:pass@example.com/a?secret=1#frag");
        assert!(!slug.contains("user"));
        assert!(!slug.contains("pass"));
        assert!(!slug.contains("secret"));
        assert!(!slug.contains("frag"));
        assert!(!slug.contains('@'));
        assert_eq!(slug, "https___example.com_a");
    }

    #[test]
    fn url_slug_drops_userinfo_without_a_scheme() {
        // No `://` to split on, but userinfo can still sit in front of the
        // host: the slug must not carry it (finding 1b).
        assert_eq!(url_slug("user:pass@example.com/a"), "example.com_a");
        assert_eq!(url_slug("user@example.com"), "example.com");
        // A string with no authority separator at all is left alone; spaces
        // are legal in file names, so they are not part of the sanitising.
        assert_eq!(url_slug("not a url"), "not a url");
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
    fn mask_url_masks_userinfo_and_query_values() {
        // Finding 2: credentials and query values must not reach the report
        // or the log; the shape (host, path, query keys) stays visible.
        let masked = mask_url("https://user:pass@example.com/p?q=secret&page=2");
        assert_eq!(masked, "https://***@example.com/p?q=***&page=***");
        assert!(!masked.contains("user"));
        assert!(!masked.contains("pass"));
        assert!(!masked.contains("secret"));
        // A URL with only a username, and one with no query at all.
        assert_eq!(
            mask_url("https://token@example.com/x"),
            "https://***@example.com/x"
        );
        assert_eq!(
            mask_url("https://example.com/x"),
            "https://example.com/x"
        );
        // The fragment never reaches the server; it is dropped, not masked.
        assert!(!mask_url("https://example.com/p#frag").contains("frag"));
    }

    #[test]
    fn mask_url_reencodes_query_keys_that_carry_separators() {
        // Finding 2: `query_pairs` hands back the *decoded* key, so a key
        // that was percent-encoded (`a%26b`) comes back as `a&b`. Pasting
        // it back verbatim would split the rejoined query into extra
        // pairs and leak the rest of the value. The keys must be
        // re-encoded on the way out.
        let masked = mask_url("https://example.com/p?a%26b=secret");
        assert_eq!(masked, "https://example.com/p?a%26b=***");
        assert!(!masked.contains("secret"));
        // Same for a key carrying an encoded `=`.
        let masked = mask_url("https://example.com/p?a%3Db=secret");
        assert_eq!(masked, "https://example.com/p?a%3Db=***");
        assert!(!masked.contains("secret"));
    }

    #[test]
    fn mask_url_keeps_unparseable_urls_safe() {
        // A URL the parser refuses still must not leak its secrets: the
        // fallback masks userinfo and replaces the whole query.
        let masked = mask_url("https://user:pass@bad host/x?token=secret");
        assert!(!masked.contains("user"));
        assert!(!masked.contains("pass"));
        assert!(!masked.contains("secret"));
        assert!(masked.contains("***"));
        // Odd inputs do not panic.
        let _ = mask_url("");
        let _ = mask_url("???");
    }

    #[test]
    fn mask_error_text_masks_urls_without_touching_the_rest() {
        // Finding 1: reqwest::Error's Debug/Display embed the full request
        // URL. The URL inside the error string must be masked, while the
        // surrounding formatting and the classification keywords survive.
        // Debug shape: `kind: Request, url: "https://...", source: ...`.
        let debug_shaped = "Error { kind: Request, url: \"https://user:pass@example.com/p?token=secret\", source: TimedOut }";
        let masked = mask_error_text(debug_shaped);
        assert!(!masked.contains("user"));
        assert!(!masked.contains("pass"));
        assert!(!masked.contains("secret"));
        assert!(masked.contains("https://***@example.com/p?token=***"));
        // Classification keywords pass through untouched.
        assert!(masked.contains("TimedOut"));
        assert!(masked.contains("Request"));
        assert!(masked.contains("Error { kind:"));
        // Display shape: `... for url (https://...)`. The query *key*
        // survives masking by design (only values are masked), so the value
        // here is what must not leak.
        let display_shaped = "operation timed out for url (https://example.com/a?token=abc123)";
        let masked = mask_error_text(display_shaped);
        assert!(!masked.contains("abc123"));
        assert!(masked.contains("https://example.com/a?token=***"));
        assert!(masked.contains("operation timed out"));
        // Text without any URL passes through byte for byte.
        let plain = "connection refused (os error 10061)";
        assert_eq!(mask_error_text(plain), plain);
        // Empty input is fine.
        assert_eq!(mask_error_text(""), "");
    }

    #[test]
    fn render_report_redacts_every_secret_header() {
        // Finding 7a: the legacy cookie names and the authorization headers
        // carry secrets too, and must be masked like `cookie`/`set-cookie`.
        let report = DiagnosticReport {
            headers: vec![
                ("Cookie".to_string(), "SECRET".to_string()),
                ("Set-Cookie".to_string(), "SECRET".to_string()),
                ("Cookie2".to_string(), "SECRET2".to_string()),
                ("Set-Cookie2".to_string(), "SECRET3".to_string()),
                ("Authorization".to_string(), "SECRET4".to_string()),
                ("Proxy-Authorization".to_string(), "SECRET5".to_string()),
                ("Content-Type".to_string(), "text/html".to_string()),
            ],
            ..sample_report()
        };
        let text = render_report(&report);
        for secret in ["SECRET", "SECRET2", "SECRET3", "SECRET4", "SECRET5"] {
            assert!(!text.contains(secret), "{secret} leaked into the report");
        }
        assert_eq!(text.matches("<redacted>").count(), 6);
        // Non-secret headers still pass through.
        assert!(text.contains("Content-Type: text/html"));
    }

    #[test]
    fn log_ring_trims_to_the_tail_limit() {
        // Finding 7b: the ring keeps at most LOG_TAIL_LINES lines, oldest
        // dropped first, so a long session cannot grow the report forever.
        // The trim logic is exercised on a dedicated ring (finding 4b),
        // not the process-wide LOG_RING, so the test never writes into
        // shared state or has to clean up after itself.
        let mut ring = VecDeque::new();
        for i in 0..(LOG_TAIL_LINES + 50) {
            push_log_line(&mut ring, format!("trim-test line {i}"));
        }
        assert_eq!(ring.len(), LOG_TAIL_LINES);
        // The oldest 50 lines were dropped; the newest line is last.
        assert_eq!(ring.front().unwrap(), "trim-test line 50");
        assert_eq!(
            ring.back().unwrap(),
            &format!("trim-test line {}", LOG_TAIL_LINES + 49)
        );
    }

    #[test]
    fn save_report_writes_a_readable_file() {
        let report = sample_report();
        let path = save_report(&report).expect("save into the diagnostics folder");
        assert!(path.starts_with(std::env::temp_dir()));
        // The name is the sanitised stamp plus the URL slug: query values
        // are excluded from the slug (finding 2), so no `=` or `?` can
        // appear. A leftover file from an earlier run may have pushed this
        // save to a `-2` suffix, so match the stem, not the exact name.
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("20261219120000-https___example.com_page"));
        assert!(name.ends_with(".txt"));
        assert!(!name.contains('=') && !name.contains('?'));
        let text = std::fs::read_to_string(&path).expect("read the saved report");
        assert!(text.contains("requested_url: https://example.com/page?a=***"));
        assert!(text.contains("Cookie: <redacted>"));
        assert!(!text.contains("SECRET"));
        assert!(!text.contains("a=1"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_report_never_overwrites_two_saves_in_one_second() {
        // Finding 1: two saves that land in the same second must not replace
        // each other. A stamp unique to this test keeps it independent of
        // the other save tests running in parallel.
        let mut report = sample_report();
        report.saved_at = "20250101-000000".to_string();
        let first = save_report(&report).expect("first save");
        let second = save_report(&report).expect("second save, same second");
        assert_ne!(first, second);
        assert!(first.exists(), "the first save must survive");
        assert!(second.exists());
        let stem = first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .trim_end_matches(".txt")
            .to_string();
        assert_eq!(
            second.file_name().unwrap().to_string_lossy(),
            format!("{stem}-2.txt")
        );
        // A third save takes `-3`; the first two files are untouched.
        let third = save_report(&report).expect("third save, same second");
        assert_eq!(
            third.file_name().unwrap().to_string_lossy(),
            format!("{stem}-3.txt")
        );
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::remove_file(&second);
        let _ = std::fs::remove_file(&third);
    }

    #[test]
    fn save_report_sanitizes_a_hostile_timestamp() {
        // Finding 3: `saved_at` is built by the caller, so it could carry
        // path separators. Only alphanumerics may reach the file name.
        let mut report = sample_report();
        report.saved_at = "2026-12-19T12:00:00/../../evil:name".to_string();
        let path = save_report(&report).expect("save with a hostile stamp");
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')),
            "unsafe characters in {name}"
        );
        assert!(!name.contains(".."));
        assert!(path.starts_with(std::env::temp_dir()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn report_file_name_falls_back_when_the_stamp_is_empty() {
        // Finding 3: a `saved_at` with nothing alphanumeric in it (an empty
        // string, or only punctuation) must not leave the name starting
        // with the hyphen that joins the stamp to the slug — the name would
        // begin with `-` and read like a stray flag.
        let base = report_file_name("---", "https://example.com/page");
        assert!(base.starts_with("unknown-"), "got {base}");
        assert!(base.ends_with("https___example.com_page"));
        let base = report_file_name("", "https://example.com/page");
        assert!(base.starts_with("unknown-"), "got {base}");
        // A stamp with alphanumerics keeps the old shape.
        let base = report_file_name("20261219120000", "https://example.com/page");
        assert_eq!(base, "20261219120000-https___example.com_page");
    }

    #[test]
    fn log_tail_starts_empty_without_a_logger() {
        // No logger is installed in the test process, so the ring buffer has
        // nothing in it; reading it must not fail or block.
        let _ = log_tail();
    }
}