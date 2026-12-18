pub mod cache;
pub mod cookies;
pub mod security;
pub mod websocket;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum NetworkError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Timeout")]
    Timeout,
    /// The server answered, but not with success.
    ///
    /// Separate from [`NetworkError::Timeout`] because the two call for
    /// opposite responses and used to be reported as the same thing: a run of
    /// `429 Too Many Requests` from an image host was logged as a timeout,
    /// which reads as "the network is slow" rather than "we asked too fast".
    #[error("HTTP {0}")]
    Status(u16),
    #[error("Invalid URL: {0}")]
    InvalidUrl(String),
    /// The server's certificate could not be verified.
    ///
    /// Separate from [`NetworkError::Http`] because it is the one failure the
    /// user can knowingly override, and the one that must never be retried
    /// over plaintext.
    #[error("certificate error for {host}: {detail}")]
    Certificate { host: String, detail: String },
    /// A security policy refused the request before it was made.
    #[error("blocked: {0}")]
    Blocked(String),
    /// The server answered, but with nothing to render.
    ///
    /// Kept separate from [`NetworkError::Http`] because it is not a transport
    /// failure: without it an empty body silently becomes a blank page with no
    /// indication that anything went wrong.
    #[error("{0}")]
    EmptyResponse(String),
}

/// Max number of external stylesheets to fetch per page.
const MAX_EXTERNAL_SHEETS: usize = 50;

/// A body smaller than this (bytes) is too small to hold a real document,
/// so a fetch that small is warned about even when the status looks fine.
const TINY_BODY_WARN_BYTES: usize = 512;

/// Whether a body is small enough to warrant the tiny-body warning: present,
/// but under [`TINY_BODY_WARN_BYTES`]. An empty body is a different case —
/// it is rejected as [`NetworkError::EmptyResponse`] before this point — so
/// the predicate keeps the two apart for the tests that pin the boundary.
fn is_tiny_body(body_len: usize) -> bool {
    body_len > 0 && body_len < TINY_BODY_WARN_BYTES
}

/// Maximum nesting depth for @import resolution to prevent infinite recursion.
const MAX_IMPORT_DEPTH: usize = 10;

/// Maximum total number of @import requests across all levels.
const MAX_TOTAL_IMPORTS: usize = 50;

/// How much of the body the meta-charset prescan looks at, per the HTML spec.
const CHARSET_PRESCAN_BYTES: usize = 1024;

/// The scheme of pages the browser itself produces, as opposed to pages it
/// fetched. They are a separate origin from any site, and some of them can act
/// on the user's behalf, so a site must never be able to navigate to one.
pub const INTERNAL_SCHEME: &str = "aruto://";

/// Result of a network fetch, including the resolved (post-redirect) URL.
pub struct FetchResult {
    pub content: String,
    /// The final URL after following all redirects. If no redirect occurred,
    /// this equals the original request URL.
    pub final_url: String,
    /// The encoding the body was decoded with, for logging and diagnostics.
    pub encoding: &'static str,
    /// The `Content-Security-Policy` headers the document was served with.
    /// A document may send several, and all of them apply.
    pub csp: Vec<String>,
    /// The HTTP status the final response came with.
    pub status: u16,
    /// Every response header, name and value, in the order they arrived.
    ///
    /// Cookie-bearing headers (`Cookie`, `Set-Cookie`) are kept here in full;
    /// anything that writes them to a report must redact their values first
    /// (see [`crate::diagnostics::redact_headers`]), so raw session values
    /// never reach disk.
    pub headers: Vec<(String, String)>,
}

/// Decode a response body the way a browser does.
///
/// The order is the HTML spec's: a byte order mark wins outright, then the
/// `Content-Type` charset, then a `<meta>` declaration found by scanning the
/// first kilobyte of the body, and finally UTF-8.
///
/// The prescan is why this is not simply `Response::text()`: reqwest only
/// consults the `Content-Type` header, so a Shift_JIS page that declares its
/// encoding in `<meta>` alone — as most older Japanese sites do — decoded as
/// mojibake.
pub fn decode_body(bytes: &[u8], content_type: Option<&str>) -> (String, &'static str) {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _) = encoding.decode_without_bom_handling(&bytes[bom_len..]);
        return (text.into_owned(), encoding.name());
    }

    let encoding = content_type
        .and_then(charset_from_content_type)
        .or_else(|| prescan_meta_charset(bytes))
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);

    let (text, _, _) = encoding.decode(bytes);
    (text.into_owned(), encoding.name())
}

/// Pull the `charset` parameter out of a `Content-Type` header value.
fn charset_from_content_type(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let idx = lower.find("charset")?;
    let rest = value[idx + "charset".len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim();
    let end = rest
        .find(|c: char| c == ';' || c.is_whitespace())
        .unwrap_or(rest.len());
    let label = rest[..end].trim_matches(|c| c == '"' || c == '\'').trim();
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

/// Scan the start of a document for a `<meta>` charset declaration.
///
/// Deliberately a byte scan rather than a parse: the encoding has to be known
/// *before* the document can be decoded, so there is nothing to parse yet.
/// Both spellings are recognised — `<meta charset=…>` and the older
/// `<meta http-equiv="content-type" content="…; charset=…">`.
fn prescan_meta_charset(bytes: &[u8]) -> Option<String> {
    let window = &bytes[..bytes.len().min(CHARSET_PRESCAN_BYTES)];
    // The prescan runs over ASCII markup, so a lossy conversion is safe here:
    // any non-ASCII byte can only be inside content we are not looking at.
    let text = String::from_utf8_lossy(window).to_ascii_lowercase();

    let mut search_from = 0usize;
    while let Some(offset) = text[search_from..].find("<meta") {
        let tag_start = search_from + offset;
        let tag_end = text[tag_start..]
            .find('>')
            .map(|e| tag_start + e)
            .unwrap_or(text.len());
        let attrs = tag_attributes(&text[tag_start..tag_end]);
        search_from = tag_end.max(tag_start + 5);

        let lookup = |name: &str| {
            attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };

        // `<meta charset="shift_jis">`
        if let Some(label) = lookup("charset") {
            return Some(label.to_string());
        }
        // `<meta http-equiv="content-type" content="text/html; charset=euc-jp">`
        if let Some(label) = lookup("content").and_then(charset_from_content_type) {
            return Some(label);
        }
    }
    None
}

/// Split a raw tag into its attribute name/value pairs.
///
/// Attributes are parsed rather than searched for, because `charset` also
/// occurs *inside* the value of `content="text/html; charset=euc-jp"` — a
/// substring search would read the wrong one and stop at the wrong delimiter.
pub(crate) fn tag_attributes(tag: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes: Vec<char> = tag.chars().collect();
    let mut i = 0usize;

    // Skip `<` and the tag name.
    while i < bytes.len() && !bytes[i].is_whitespace() {
        i += 1;
    }

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_whitespace() || bytes[i] == '/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_whitespace() && bytes[i] != '=' && bytes[i] != '/' {
            i += 1;
        }
        if i == name_start {
            break;
        }
        let name: String = bytes[name_start..i].iter().collect();

        while i < bytes.len() && bytes[i].is_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == '=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == '"' || bytes[i] == '\'') {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    value.push(bytes[i]);
                    i += 1;
                }
                i += 1; // closing quote
            } else {
                while i < bytes.len() && !bytes[i].is_whitespace() && bytes[i] != '>' {
                    value.push(bytes[i]);
                    i += 1;
                }
            }
        }
        attrs.push((name, value.trim().to_string()));
    }

    attrs
}

/// Fetches the content of a URL with a proper User-Agent and timeout.
/// If an HTTPS request times out or fails to connect, automatically falls back to HTTP
/// to resolve domains that redirect via port 80 (e.g. apple.co.jp -> https://www.apple.com/jp/).
pub async fn fetch(url: &str) -> Result<FetchResult, NetworkError> {
    let client = client_for(url);
    let request = || client.get(url).timeout(std::time::Duration::from_secs(12));

    match request().send().await {
        Ok(response) => into_fetch_result(response).await,
        Err(e) => {
            // A certificate failure is reported, never worked around. Retrying
            // over HTTP would answer "this connection cannot be trusted" by
            // dropping the encryption altogether, and would do it silently.
            if security::is_certificate_error(&e) {
                let host = security::host_of(url).unwrap_or_else(|| url.to_string());
                // Mask at the source: `without_url()` drops the request URL
                // from the error text but keeps the source chain, so neither
                // the log nor the report's `detail` ever sees the full URL.
                let detail = e.without_url().to_string();
                log::warn!("certificate error for {host}: {detail}");
                return Err(NetworkError::Certificate { host, detail });
            }

            if url.starts_with("https://") {
                let http_url = format!("http://{}", &url[8..]);
                // `e` is moved into the error below, so it cannot be consumed
                // with `without_url()` here: mask the formatted text instead.
                log::info!(
                    "HTTPS fetch failed ({}), attempting HTTP fallback: {}",
                    crate::diagnostics::mask_error_text(&format!("{e:?}")),
                    crate::diagnostics::mask_url(&http_url)
                );
                if let Ok(response) = client
                    .get(&http_url)
                    .timeout(std::time::Duration::from_secs(12))
                    .send()
                    .await
                {
                    return into_fetch_result(response).await;
                }
            }
            Err(NetworkError::Http(e))
        }
    }
}

/// Submit a form's data with `POST`.
///
/// The counterpart to [`fetch`] for the other half of the web: a search box can
/// get by with a query string, but signing in, adding to a cart and paying all
/// send a body. `document_url` is the page the form was on, and is sent as the
/// `Referer` and `Origin` — servers routinely refuse a POST without them,
/// because that is how a cross-site forgery is told apart from a real
/// submission.
///
/// There is deliberately no HTTP fallback here. Retrying a failed HTTPS request
/// over plaintext would send whatever the user just typed — a password, an
/// address, a card number — in the clear.
pub async fn post_form(
    url: &str,
    body: &str,
    document_url: &str,
) -> Result<FetchResult, NetworkError> {
    let mut request = client_for(url)
        .post(url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .timeout(std::time::Duration::from_secs(20))
        .body(body.to_string());

    if !document_url.is_empty() {
        request = request.header(reqwest::header::REFERER, document_url);
        if let Some(origin) = security::Origin::parse(document_url) {
            request = request.header(reqwest::header::ORIGIN, origin.serialize());
        }
    }

    match request.send().await {
        Ok(response) => into_fetch_result(response).await,
        Err(e) => {
            if security::is_certificate_error(&e) {
                let host = security::host_of(url).unwrap_or_else(|| url.to_string());
                // Mask at the source: `without_url()` drops the request URL
                // from the error text but keeps the source chain, so neither
                // the log nor the report's `detail` ever sees the full URL.
                let detail = e.without_url().to_string();
                log::warn!("certificate error for {host}: {detail}");
                return Err(NetworkError::Certificate { host, detail });
            }
            Err(NetworkError::Http(e))
        }
    }
}

/// Describe an empty response, naming bot protection when the server admits to it.
fn empty_response_detail(final_url: &str, status: u16, waf_action: Option<&str>) -> String {
    match waf_action {
        Some(action) => format!(
            "{final_url} returned HTTP {status} with an empty body \
             (bot protection: x-amzn-waf-action: {action}). \
             Passing it needs JavaScript execution and cookie storage."
        ),
        None => format!("{final_url} returned HTTP {status} with an empty body"),
    }
}

/// Turn a response into a [`FetchResult`], rejecting ones with nothing to show.
///
/// A non-2xx status is *not* by itself an error: servers routinely send a
/// readable 404 or 500 page, and a browser is expected to render it. What
/// cannot be rendered is an empty body, which previously sailed through as a
/// successful load and painted a blank window with no explanation.
async fn into_fetch_result(response: reqwest::Response) -> Result<FetchResult, NetworkError> {
    let final_url = response.url().to_string();
    let status = response.status();

    // AWS WAF signals "solve a JS challenge and retry" with this header and an
    // empty body. Naming it is far more useful than a bare "empty response".
    let waf_challenge = response
        .headers()
        .get("x-amzn-waf-action")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase());

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());

    let csp: Vec<String> = response
        .headers()
        .get_all("content-security-policy")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.to_string())
        .collect();

    // Every response header, for diagnostics. Collected before the body is
    // consumed; values are redacted at render time, not here, so the
    // in-memory value stays intact for anything that needs it.
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();

    // Take the raw bytes rather than `Response::text()`: the encoding may only
    // be declared in a `<meta>` tag, which reqwest does not look at.
    let bytes = response.bytes().await?;
    let (content, encoding) = decode_body(&bytes, content_type.as_deref());

    // What came back, on the record: status and body size for every fetch,
    // so a blank page can be told apart from a stub by the log alone. The
    // logged URL is masked (finding 2): userinfo and query values can carry
    // session tokens, and the log ends up in the saved report.
    let log_url = crate::diagnostics::mask_url(&final_url);
    log::info!(
        "{log_url} answered HTTP {} with {} body bytes",
        status.as_u16(),
        bytes.len()
    );

    if content.trim().is_empty() {
        let detail = empty_response_detail(&log_url, status.as_u16(), waf_challenge.as_deref());
        log::warn!("{detail}");
        return Err(NetworkError::EmptyResponse(detail));
    }

    // A body this small cannot hold a real document: whatever the status
    // says, the server sent a stub, and the page will look blank.
    if is_tiny_body(bytes.len()) {
        log::warn!(
            "{log_url} answered HTTP {} with only {} body bytes \
             (under {TINY_BODY_WARN_BYTES}): too small for a real page",
            status.as_u16(),
            bytes.len()
        );
    }

    if !status.is_success() {
        log::warn!("{log_url} returned HTTP {status}; rendering the body anyway");
    }
    if encoding != "UTF-8" {
        log::info!("{log_url} decoded as {encoding}");
    }

    Ok(FetchResult {
        content,
        final_url,
        encoding,
        csp,
        status: status.as_u16(),
        headers,
    })
}

/// Resolve a potentially relative URL against a base URL.
/// - If the href is already absolute (starts with http:// or https://), return as-is.
/// - If it starts with "//", inherit the scheme from the base URL (protocol-relative).
/// - If it starts with "/", prepend the scheme + host from the base URL.
/// - Otherwise, append to the base URL's directory.
pub fn resolve_url(base_url: &str, href: &str) -> String {
    if href.starts_with("data:")
        || href.starts_with("http://")
        || href.starts_with("https://")
        // An internal page is an absolute reference too. Resolving it as a
        // relative path would hand the browser's own pages to whatever site
        // happened to be open.
        || href.starts_with(INTERNAL_SCHEME)
    {
        return href.to_string();
    }

    // Protocol-relative URL: inherit scheme from base
    if href.starts_with("//") {
        let scheme = if base_url.starts_with("https://") {
            "https:"
        } else if base_url.starts_with("http://") {
            "http:"
        } else {
            return href.to_string();
        };
        return format!("{}{}", scheme, href);
    }

    if let Some(slash_href) = href.strip_prefix('/') {
        // Absolute path: prepend scheme + host
        if let Some(rest) = base_url.strip_prefix("http://") {
            if let Some(host) = rest.split('/').next() {
                return format!("http://{}/{}", host, slash_href);
            }
        }
        if let Some(rest) = base_url.strip_prefix("https://") {
            if let Some(host) = rest.split('/').next() {
                return format!("https://{}/{}", host, slash_href);
            }
        }
    } else {
        // Relative path: append to base URL's directory
        let base_dir = if let Some(last_slash) = base_url.rfind('/') {
            base_url[..last_slash + 1].to_string()
        } else {
            base_url.to_string()
        };
        return format!("{}{}", base_dir, href);
    }

    // Fallback: return the href as-is
    href.to_string()
}

/// Extract external stylesheet URLs from HTML content.
/// One place a document brings CSS in from.
#[derive(Debug, Clone, PartialEq)]
pub enum CssSource {
    /// The text of a `<style>` block.
    Inline(String),
    /// A `<link rel="stylesheet">`, with its `media` attribute if it had one.
    Link { href: String, media: Option<String> },
}

/// Every stylesheet a document pulls in, in the order it writes them.
///
/// Order is the point: the cascade breaks a specificity tie by taking the
/// later rule, and MediaWiki's per-article `<style>` blocks sit in the body,
/// after the skin's `<link>`s in the head. Gathering all the inline CSS first
/// and all the linked CSS after it reversed that, and the article's own styles
/// lost to the skin's.
pub fn extract_css_sources(html_content: &str) -> Vec<CssSource> {
    let arena = crate::html::parser::parse_html(html_content);
    let mut sources = Vec::new();

    fn walk_node(
        arena: &crate::html::DomArena,
        node_id: crate::html::NodeId,
        sources: &mut Vec<CssSource>,
    ) {
        let node = match arena.get(crate::html::DomHandle(node_id)) {
            Some(n) => n,
            None => return,
        };

        if node.is_element() {
            match node.tag_name().as_deref().map(|t| t.as_ref()) {
                Some("link") => {
                    let is_stylesheet = node
                        .get_attr("rel")
                        .is_some_and(|rel| rel.eq_ignore_ascii_case("stylesheet"));
                    if is_stylesheet {
                        if let Some(href) = node.get_attr("href") {
                            sources.push(CssSource::Link {
                                href: href.to_string(),
                                media: node.get_attr("media").map(|m| m.to_string()),
                            });
                        }
                    }
                }
                Some("style") => {
                    for &child_id in node.children() {
                        if let Some(child) = arena.get(crate::html::DomHandle(child_id)) {
                            if let Some(text) = child.text_content() {
                                sources.push(CssSource::Inline(text.to_string()));
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        for &child_id in node.children() {
            walk_node(arena, child_id, sources);
        }
    }

    walk_node(&arena, crate::html::NodeId::DOCUMENT, &mut sources);
    sources
}

/// Finds all `<link rel="stylesheet" href="...">` elements and returns their href values.
pub fn extract_external_css_urls(html_content: &str) -> Vec<String> {
    extract_css_sources(html_content)
        .into_iter()
        .filter_map(|source| match source {
            CssSource::Link { href, .. } => Some(href),
            CssSource::Inline(_) => None,
        })
        .collect()
}

/// Extract CSS from HTML content — inline `<style>` blocks only.
/// Returns the merged CSS string from all inline style elements.
pub fn extract_css(html_content: &str) -> String {
    let arena = crate::html::parser::parse_html(html_content);
    let mut css_parts = Vec::new();

    // Walk the DOM tree looking for <style> elements — collect their text content
    fn walk_node(
        arena: &crate::html::DomArena,
        node_id: crate::html::NodeId,
        css_parts: &mut Vec<String>,
    ) {
        let node = match arena.get(crate::html::DomHandle(node_id)) {
            Some(n) => n,
            None => return,
        };

        if node.is_element() {
            let tag = node.tag_name();
            if tag.map(|t| t.as_ref() == "style").unwrap_or(false) {
                // Collect text content from child text nodes
                for &child_id in node.children() {
                    if let Some(child) = arena.get(crate::html::DomHandle(child_id)) {
                        if let Some(text) = child.text_content() {
                            css_parts.push(text.to_string());
                        }
                    }
                }
            }
        }

        // Recurse into children
        for &child_id in node.children() {
            walk_node(arena, child_id, css_parts);
        }
    }

    // Start walking from the document root (node 0)
    walk_node(&arena, crate::html::NodeId::DOCUMENT, &mut css_parts);

    css_parts.join("\n")
}

use std::sync::{Arc, LazyLock};

/// What we tell servers we are.
///
/// A browser UA rather than our own name: a great many sites serve a different
/// document, or refuse outright, to anything they do not recognise. We do not
/// hide that we are aruto, though — the `aruto/<version>` product token is
/// appended, the way Edge appends `Edg/…` — so a server that looks can always
/// tell who we are. [`crate::js`] reports this exact string as
/// `navigator.userAgent`, so the HTTP header and the JS property never
/// disagree.
///
/// The Chrome major version here is the one the `sec-ch-ua` client hints in
/// [`browser_default_headers`] claim; keep the two in step.
pub const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) ",
    "Chrome/143.0.0.0 Safari/537.36 aruto/",
    env!("CARGO_PKG_VERSION")
);

/// The request headers a current Chrome sends on a top-level navigation.
///
/// These are honest browser defaults, not fingerprint spoofing: they describe
/// what a real Chrome on Windows sends on a fresh address-bar navigation, and
/// nothing here touches the TLS handshake or tries to defeat a WAF's
/// JavaScript challenge. A site that challenges with a script we cannot run
/// will still challenge us; these headers only stop the most basic "this does
/// not look like a browser at all" refusals.
///
/// Applied as client-level defaults, so they go on every request aruto makes —
/// documents and subresources alike. A real browser varies `Sec-Fetch-dest`
/// per subresource (`image`, `style`, …); sending the navigation values
/// everywhere is a small unrealistic detail, but it is what the measured
/// browser-like probe sent, and the WAF that answers the document is what these
/// are meant to satisfy.
///
/// `Accept-Encoding` is deliberately *not* set: aruto has no automatic response
/// decompression, so advertising gzip would risk a body we cannot decode. The
/// measured probe also sent none.
///
/// The `sec-ch-ua` brand versions match the Chrome major version in
/// [`USER_AGENT`]; keep the two in step.
fn browser_default_headers() -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    let mut headers = HeaderMap::new();
    for (name, value) in [
        (
            "accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
        ),
        ("accept-language", "ja,en-US;q=0.9,en;q=0.8"),
        (
            "sec-ch-ua",
            "\"Chromium\";v=\"143\", \"Google Chrome\";v=\"143\", \"Not.A/Brand\";v=\"24\"",
        ),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Windows\""),
        ("sec-fetch-dest", "document"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-site", "none"),
        ("sec-fetch-user", "?1"),
        ("upgrade-insecure-requests", "1"),
    ] {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a valid header name"),
            HeaderValue::from_str(value).expect("a valid header value"),
        );
    }
    headers
}

/// How many redirects to follow before giving up.
pub const MAX_REDIRECTS: usize = 10;

/// A redirect policy that logs every hop, then behaves exactly like
/// [`reqwest::redirect::Policy::limited`].
///
/// reqwest only exposes the final URL of a redirect chain, so without this
/// the path a load took — which for a bot check is often the whole story —
/// would be invisible after the fact. Each hop is logged as it happens, and
/// the diagnostics report carries the tail of the log, so the full path ends
/// up in the saved report.
fn logging_redirect_policy() -> reqwest::redirect::Policy {
    let limited = reqwest::redirect::Policy::limited(MAX_REDIRECTS);
    reqwest::redirect::Policy::custom(move |attempt| {
        let from = attempt.previous().last().map_or("", |url| url.as_str());
        // Masked for the same reason as the fetch log (finding 2): the
        // redirect path lands in the saved report, and a hop URL can carry
        // credentials or session values in its userinfo or query.
        let log_from = crate::diagnostics::mask_url(from);
        let log_to = crate::diagnostics::mask_url(attempt.url().as_str());
        log::info!(
            "redirect hop: {log_from} -> {log_to} (HTTP {})",
            attempt.status().as_u16()
        );
        limited.redirect(attempt)
    })
}

/// The cookie jar shared by every request.
///
/// Cookies belong to an origin, not to a tab, so one jar for the process is
/// what a browser does. It is read from disk on first use and written back by
/// [`cookies::CookieJar::save_if_changed`], so a session outlives the window
/// it was started in.
static COOKIE_JAR: LazyLock<Arc<cookies::CookieJar>> =
    LazyLock::new(|| Arc::new(cookies::CookieJar::load()));

/// The jar backing [`http_client`], for inspection and for seeding cookies.
pub fn cookie_jar() -> &'static Arc<cookies::CookieJar> {
    &COOKIE_JAR
}

/// Write the jar out if a response has changed it.
///
/// Called where a page load ends, which is where a `Set-Cookie` can have
/// arrived. Cheap when nothing changed, which is most loads.
pub fn save_cookies() {
    COOKIE_JAR.save_if_changed();
}

/// The one HTTP client every request goes through.
///
/// Sharing it is what makes cookies work at all: a client built per request
/// starts with an empty jar, so a `Set-Cookie` was accepted and then
/// immediately thrown away. It also means connections, DNS results and the
/// redirect limit are shared rather than rebuilt for every image on a page.
///
/// No timeout is set here — each caller applies its own with
/// `RequestBuilder::timeout`, since a stylesheet and a page do not deserve the
/// same patience.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(browser_default_headers())
        .cookie_provider(COOKIE_JAR.clone())
        .redirect(logging_redirect_policy())
        .build()
        .expect("Failed to build global HTTP client")
});

/// The shared client. See [`HTTP_CLIENT`].
pub fn http_client() -> &'static reqwest::Client {
    &HTTP_CLIENT
}

/// The client used for hosts the user has granted a certificate exception to.
///
/// It shares the cookie jar with [`HTTP_CLIENT`] — it is the same browsing
/// session — and differs only in accepting a certificate that could not be
/// verified. It is reached solely through [`client_for`], which requires an
/// exception the user granted on the warning page for that exact host.
static INSECURE_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(browser_default_headers())
        .cookie_provider(COOKIE_JAR.clone())
        .redirect(logging_redirect_policy())
        .danger_accept_invalid_certs(true)
        .build()
        .expect("Failed to build the certificate-exception HTTP client")
});

/// The client to send this request with: the verifying one, unless the user has
/// explicitly accepted this host's certificate.
pub fn client_for(url: &str) -> &'static reqwest::Client {
    match security::host_of(url) {
        Some(host) if security::has_cert_exception(&host) => {
            log::warn!("{host}: proceeding with an unverified certificate at the user's request");
            &INSECURE_CLIENT
        }
        _ => &HTTP_CLIENT,
    }
}

/// The anonymous client [`fetch_cors`] uses: the same user agent and default
/// headers as [`HTTP_CLIENT`], but **no cookie jar**.
///
/// This is what makes the anonymous CORS gate sound. A browser's CORS-mode
/// subresource fetch (a web font, say) carries no credentials across the
/// origin line, so the server's `*` answer is enough — but only because no
/// cookie goes out either. Sending the shared jar's cookies on such a request
/// would turn the anonymous gate into a hole: a `*` share would licence
/// reading a response to a request the server never agreed to authenticate.
/// The jar's own `Set-Cookie` answers are not stored either, for the same
/// reason: an anonymous fetch is not part of the browsing session.
static ANON_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(browser_default_headers())
        .redirect(logging_redirect_policy())
        .build()
        .expect("Failed to build the anonymous HTTP client")
});

/// [`ANON_HTTP_CLIENT`], for hosts the user has granted a certificate
/// exception to — same certificate choice as [`client_for`], same jar-less
/// rule.
static ANON_INSECURE_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(browser_default_headers())
        .redirect(logging_redirect_policy())
        .danger_accept_invalid_certs(true)
        .build()
        .expect("Failed to build the certificate-exception anonymous HTTP client")
});

/// The anonymous client for this URL: the verifying-or-exception choice
/// [`client_for`] makes, without the cookie jar. See [`ANON_HTTP_CLIENT`].
///
/// The choice is made once, before the request is sent, and redirects do not
/// change it: reqwest follows them on the same jar-less client, so the
/// anonymous path never falls back to the credentialed [`client_for`] midway
/// through a fetch. See [`fetch_cors`].
pub fn anon_client_for(url: &str) -> &'static reqwest::Client {
    match security::host_of(url) {
        Some(host) if security::has_cert_exception(&host) => {
            log::warn!("{host}: proceeding with an unverified certificate at the user's request");
            &ANON_INSECURE_CLIENT
        }
        _ => &ANON_HTTP_CLIENT,
    }
}

/// The jar-less client [`crate::js::xhr`] and `fetch()` use for every hop:
/// same default headers and user agent as [`HTTP_CLIENT`], but **no cookie
/// jar**, and no redirects followed on its own.
///
/// Both engines have to apply their scope checks (CSP `connect-src`, mixed
/// content, CORS) to every redirect hop, including the 3xx's own
/// `Location`, which a client that follows redirects internally does not
/// allow. The 3xx comes back instead, and [`crate::js::xhr`] /
/// [`crate::js::fetch`] walk the hops themselves.
///
/// The jar-less client also keeps the jar's rules in the request's own
/// hands: a client that carries the jar stores every `Set-Cookie` during
/// the request, including from an answer a share check then refuses. The
/// engines take the hop's `Cookie` header from the jar by hand
/// ([`cookie_header`]) and store an answer's `Set-Cookie` themselves
/// ([`save_cookie_header`]), only once that hop's share check passed.
static JARLESS_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(browser_default_headers())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("Failed to build the jar-less HTTP client")
});

/// [`JARLESS_CLIENT`], for hosts the user has granted a certificate
/// exception to.
static JARLESS_INSECURE_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(browser_default_headers())
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(true)
        .build()
        .expect("Failed to build the certificate-exception jar-less client")
});

/// The jar-less client for this URL: the same choice [`client_for`] makes
/// between the verifying one and the certificate-exception one.
pub fn jarless_client_for(url: &str) -> &'static reqwest::Client {
    match security::host_of(url) {
        Some(host) if security::has_cert_exception(&host) => &JARLESS_INSECURE_CLIENT,
        _ => &JARLESS_CLIENT,
    }
}

/// The jar's `Cookie` header for a request to `url` (PR #12 item 4: the one
/// copy both engines' hop loops share — fetch.rs and xhr.rs used to carry
/// byte-identical request-side blocks). Every matching cookie goes, HttpOnly
/// included; `None` when nothing matches or the URL does not parse. The
/// caller decides whether the hop may carry the jar at all — this only
/// builds the header.
pub fn cookie_header(url: &str) -> Option<reqwest::header::HeaderValue> {
    let parsed = reqwest::Url::parse(url).ok()?;
    <cookies::CookieJar as reqwest::cookie::CookieStore>::cookies(&COOKIE_JAR, &parsed)
}

/// Collects the hop's `Set-Cookie` headers into the project-local jar
/// (PR #12 item 4: the one copy both engines' hop loops share) and flushes
/// them to the file store once. The caller decides whether the hop may save
/// at all (fetch.rs gates on credentials and hop anonymity; xhr.rs always
/// saves its hop's answers); this only moves what the response carried.
pub fn save_cookie_header(response: &reqwest::Response, url: &str) {
    let Ok(parsed_url) = reqwest::Url::parse(url) else {
        return;
    };
    let headers = response.headers().get_all(reqwest::header::SET_COOKIE);
    if headers.iter().next().is_none() {
        return;
    }
    <cookies::CookieJar as reqwest::cookie::CookieStore>::set_cookies(
        &COOKIE_JAR,
        &mut headers.iter(),
        &parsed_url,
    );
    crate::network::save_cookies();
}

/// Fetch a subresource that the CORS rules apply to, such as a web font.
///
/// Sends the document's `Origin` and refuses a cross-origin response the server
/// did not agree to share. A font is the case that matters here: browsers fetch
/// them in CORS mode precisely so a site cannot quietly read a font file it was
/// not given permission to. The gate is the anonymous one
/// ([`security::cors_allows_anonymous`]): a browser's CORS-mode font fetch
/// carries no credentials across the origin line, so a `*` answer is as good
/// as an exact one. To match, the request goes through the jar-less
/// [`anon_client_for`] — the gate is only sound while nothing is sent with it.
/// Redirects stay anonymous for the whole walk: reqwest follows them on the
/// same jar-less client, so no hop sends or stores a cookie, and the gate runs
/// against the final URL. The anonymous path never falls back to the
/// credentialed [`client_for`] midway — that would put session cookies on a
/// request the `*` gate already approved.
/// A credentialed request — an XHR, say — must be named exactly; see
/// [`security::cors_allows`].
pub async fn fetch_cors(
    url: &str,
    document_url: &str,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, NetworkError> {
    if url.starts_with("data:") {
        return fetch_image(url).await;
    }

    let mut request = anon_client_for(url).get(url).timeout(timeout);
    if let Some(origin) = security::Origin::parse(document_url) {
        request = request.header(reqwest::header::ORIGIN, origin.serialize());
    }

    let response = request.send().await?;
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    let final_url = response.url().to_string();

    if !security::cors_allows_anonymous(document_url, &final_url, allow_origin.as_deref()) {
        return Err(NetworkError::Blocked(format!(
            "{} was refused by CORS (Access-Control-Allow-Origin: {})",
            crate::diagnostics::mask_url(&final_url),
            allow_origin.as_deref().unwrap_or("absent")
        )));
    }

    Ok(response.bytes().await?.to_vec())
}

/// A body obtained either from the network or from the HTTP cache.
pub struct CachedFetch {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    /// The URL the body came from, after redirects.
    pub final_url: String,
    /// The response status, or `None` when nothing was requested because the
    /// cached copy was still fresh.
    pub status: Option<reqwest::StatusCode>,
}

/// GET a URL through the HTTP cache.
///
/// A fresh entry is returned without touching the network. A stale one that
/// carries a validator is revalidated, which normally costs a 304 and no body
/// at all — that is where the saving is on a revisit, since most static assets
/// ship an `ETag` but no lifetime.
pub async fn get_with_cache(
    url: &str,
    timeout: std::time::Duration,
) -> Result<CachedFetch, NetworkError> {
    let cached = cache::lookup(url);
    let mut validators = None;

    if let Some(entry) = &cached {
        match cache::decide(&entry.policy, entry.age()) {
            cache::CacheDecision::Fresh => {
                log::debug!("cache hit: {}", crate::diagnostics::mask_url(url));
                return Ok(CachedFetch {
                    bytes: entry.body.clone(),
                    content_type: entry.content_type.clone(),
                    final_url: entry.final_url.clone(),
                    status: None,
                });
            }
            cache::CacheDecision::Revalidate {
                if_none_match,
                if_modified_since,
            } => validators = Some((if_none_match, if_modified_since)),
            cache::CacheDecision::Miss => {}
        }
    }

    let mut request = http_client().get(url).timeout(timeout);
    if let Some((if_none_match, if_modified_since)) = &validators {
        if let Some(etag) = if_none_match {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(since) = if_modified_since {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, since);
        }
    }

    let response = request.send().await?;
    let status = response.status();

    if status == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(entry) = cached {
            log::debug!("cache revalidated: {}", crate::diagnostics::mask_url(url));
            cache::refresh(url);
            return Ok(CachedFetch {
                bytes: entry.body,
                content_type: entry.content_type,
                final_url: entry.final_url,
                status: Some(status),
            });
        }
    }

    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    let policy = cache::CachePolicy::from_headers(response.headers());
    let bytes = response.bytes().await?.to_vec();

    if status.is_success() {
        cache::store(
            url,
            cache::new_entry(
                bytes.clone(),
                content_type.clone(),
                final_url.clone(),
                policy,
            ),
        );
    }

    Ok(CachedFetch {
        bytes,
        content_type,
        final_url,
        status: Some(status),
    })
}

/// Simple base64 decoder for data: URIs without external dependency.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;

    for &b in input.as_bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// Fetch image bytes from a URL (or decode data: URI) with Keep-Alive connection pooling and retries.
pub async fn fetch_image(url: &str) -> Result<Vec<u8>, NetworkError> {
    if url.starts_with("data:") {
        if let Some(comma_pos) = url.find(',') {
            let meta = &url[..comma_pos];
            let data_str = &url[comma_pos + 1..];
            if meta.contains(";base64") {
                if let Some(decoded) = decode_base64(data_str.trim()) {
                    return Ok(decoded);
                }
            } else {
                // Raw / utf8 data: URI (e.g. data:image/svg+xml;utf8,<svg>...)
                let unescaped = data_str
                    .replace("%20", " ")
                    .replace("%3C", "<")
                    .replace("%3E", ">")
                    .replace("%23", "#")
                    .replace("%22", "\"");
                return Ok(unescaped.into_bytes());
            }
        }
    }

    // A rate limiter wants to be waited out, not hammered. 150ms and 300ms
    // were nowhere near enough for Wikimedia's, which turned a page's pictures
    // into a run of 429s that the caller then read as timeouts.
    const BACKOFF_MS: [u64; 4] = [400, 1200, 2500, 0];
    let mut last_status = None;
    for (attempt, wait) in BACKOFF_MS.iter().enumerate() {
        let resp = get_with_cache(url, std::time::Duration::from_secs(15)).await;
        match resp {
            // `None` means the cached copy was still fresh; a 304 means it was
            // revalidated. Either way the bytes are good.
            Ok(res) if res.status.is_none_or(|s| s.is_success() || s == 304) => {
                return Ok(res.bytes);
            }
            Ok(res) if res.status.is_some_and(|s| s.as_u16() == 429) => {
                last_status = res.status;
                if *wait == 0 {
                    break;
                }
                log::debug!(
                    "rate limited, waiting {wait}ms: {}",
                    crate::diagnostics::mask_url(url)
                );
                tokio::time::sleep(std::time::Duration::from_millis(*wait)).await;
            }
            // Any other answer is the server's final word.
            Ok(res) => {
                last_status = res.status;
                break;
            }
            Err(e) => {
                if attempt == BACKOFF_MS.len() - 1 {
                    return Err(e);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
    Err(match last_status {
        Some(status) => NetworkError::Status(status.as_u16()),
        None => NetworkError::Timeout,
    })
}

/// Fetch a single CSS file with a shorter timeout (10s) and the standard User-Agent.
async fn fetch_css_file(url: &str) -> Result<String, NetworkError> {
    let fetched = get_with_cache(url, std::time::Duration::from_secs(10)).await?;
    // Stylesheets are far more often UTF-8 than documents are, but a BOM or a
    // declared charset still has to be honoured.
    let (content, _) = decode_body(&fetched.bytes, fetched.content_type.as_deref());
    Ok(content)
}

/// Recursively resolve @import rules in CSS text.
///
/// Parses the CSS to find any `@import` directives, fetches each referenced URL,
/// and recursively resolves imports within those fetched files. Imported CSS is
/// merged BEFORE the original CSS text so the original has higher source-order priority
/// per the CSS specification.
///
/// - `css_text`: the CSS source to process
/// - `base_url`: the base URL for resolving relative import URLs
/// - `visited`: set of already-visited URLs (prevents circular imports)
/// - `depth`: current recursion depth (0 = top-level)
pub async fn resolve_imports(
    css_text: &str,
    base_url: &str,
    visited: &mut std::collections::HashSet<String>,
    depth: usize,
) -> String {
    // Check depth limit
    if depth > MAX_IMPORT_DEPTH {
        log::warn!(
            "Max @import depth ({}) reached — stopping recursion",
            MAX_IMPORT_DEPTH
        );
        return css_text.to_string();
    }

    // Check total import count limit
    if visited.len() > MAX_TOTAL_IMPORTS {
        log::warn!(
            "Max total @import count ({}) reached — stopping resolution",
            MAX_TOTAL_IMPORTS
        );
        return css_text.to_string();
    }

    // Parse the CSS to find @import rules
    let stylesheet = crate::css::parser::parse_stylesheet(css_text);

    if stylesheet.imports.is_empty() {
        // No imports — return original text unchanged
        return css_text.to_string();
    }

    log::info!(
        "Found {} @import rule(s) at depth {}, resolving...",
        stylesheet.imports.len(),
        depth
    );

    let mut imported_css_parts = Vec::new();

    for import_rule in &stylesheet.imports {
        let resolved_url = resolve_url(base_url, &import_rule.url);

        // Skip already-visited URLs (prevents circular imports)
        if visited.contains(&resolved_url) {
            log::info!(
                "Skipping already-visited @import URL: {}",
                crate::diagnostics::mask_url(&resolved_url)
            );
            continue;
        }

        visited.insert(resolved_url.clone());

        match fetch_css_file(&resolved_url).await {
            Ok(content) => {
                log::info!(
                    "Fetched @import stylesheet: {} ({} bytes)",
                    crate::diagnostics::mask_url(&resolved_url),
                    content.len()
                );
                // Recursively resolve imports in the fetched content via Box::pin
                // to avoid infinitely-sized future type from direct async recursion.
                let resolved =
                    Box::pin(resolve_imports(&content, &resolved_url, visited, depth + 1)).await;
                imported_css_parts.push(resolved);
            }
            Err(e) => {
                log::warn!(
                    "Failed to fetch @import stylesheet {}: {}",
                    crate::diagnostics::mask_url(&resolved_url),
                    crate::diagnostics::mask_error_text(&format!("{e:?}"))
                );
            }
        }
    }

    // Merge: imported CSS comes BEFORE original CSS (original has higher source-order priority)
    let merged_imports = imported_css_parts.join("\n");
    if merged_imports.is_empty() {
        return css_text.to_string();
    }
    format!("{}\n{}", merged_imports, css_text)
}

/// Fetch all external stylesheets concurrently and merge their content with inline CSS.
/// Resolves relative URLs against `base_url` before fetching.
/// Caps the number of fetched stylesheets at `MAX_EXTERNAL_SHEETS`.
/// Returns the combined CSS string (inline styles + fetched external stylesheets).
pub async fn fetch_external_css(
    base_url: &str,
    html_content: &str,
    csp: &security::Csp,
) -> Result<String, NetworkError> {
    Ok(merge_style_sources(
        &fetch_style_sources(base_url, html_content, csp).await?,
    ))
}

/// One stylesheet a document brought in, kept apart from the others.
///
/// The merged text is what the cascade reads, but a page can change its mind
/// about a sheet after it has loaded: Google fetches the account bar's styles
/// as `media="print"` so they do not hold up the first paint, then script sets
/// `media = 'all'` to switch them on. Answering that means being able to build
/// the merged text again with one sheet's condition changed — which means
/// keeping the sheets, not only their concatenation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleSheetSource {
    /// The resolved URL this sheet came from, or `None` for a `<style>` block.
    pub href: Option<String>,
    /// The `media` it applies under. `None` and `all` both mean always.
    pub media: Option<String>,
    /// The CSS itself, with any `@import` already resolved into it.
    pub text: String,
}

impl StyleSheetSource {
    /// The sheet's text under its media condition.
    ///
    /// A `media` attribute governs the whole sheet exactly as an `@media`
    /// block governs the rules inside it, so wrapping it lets the one
    /// evaluator answer for both.
    pub fn scoped_text(&self) -> String {
        match self.media.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() && !m.eq_ignore_ascii_case("all") => {
                format!(
                    "@media {m} {{
{}
}}",
                    self.text
                )
            }
            _ => self.text.clone(),
        }
    }
}

/// Concatenate sheets in document order, each under its own media condition.
///
/// Document order is the point: the cascade breaks a specificity tie by taking
/// the later rule.
pub fn merge_style_sources(sources: &[StyleSheetSource]) -> String {
    sources
        .iter()
        .map(StyleSheetSource::scoped_text)
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

/// Fetch every stylesheet the document names, each kept separately.
///
/// See [`fetch_external_css`] for the merged form, which is all a page that
/// never changes a sheet's `media` needs.
pub async fn fetch_style_sources(
    base_url: &str,
    html_content: &str,
    csp: &security::Csp,
) -> Result<Vec<StyleSheetSource>, NetworkError> {
    // An inline `<style>` block is inline content in the CSP sense, so a
    // policy without `'unsafe-inline'` drops it exactly as it drops an inline
    // script.
    let inline_allowed = csp.allows_inline(security::ResourceKind::Style);
    if !inline_allowed {
        log::warn!("inline <style> blocked by this page's Content-Security-Policy");
    }

    let sources = extract_css_sources(html_content);
    let link_count = sources
        .iter()
        .filter(|s| matches!(s, CssSource::Link { .. }))
        .count();
    if link_count > MAX_EXTERNAL_SHEETS {
        log::warn!(
            "Limited external stylesheets from {} to {}",
            link_count,
            MAX_EXTERNAL_SHEETS
        );
    }
    log::info!("Found {link_count} external stylesheet(s), fetching concurrently");

    // Resolve each link against the base URL, then put it through the page's
    // own policy and the mixed-content rules. A stylesheet can rewrite the
    // whole page, so an insecure one is dropped rather than upgraded and hoped
    // for. The slot each one occupies in the document is kept so the fetched
    // text can go back where it belongs.
    let mut resolved_urls: Vec<String> = Vec::new();
    let mut fetch_slot: Vec<Option<usize>> = Vec::with_capacity(sources.len());
    for source in &sources {
        match source {
            CssSource::Inline(_) => fetch_slot.push(None),
            CssSource::Link { href, .. } => {
                if resolved_urls.len() >= MAX_EXTERNAL_SHEETS {
                    fetch_slot.push(None);
                    continue;
                }
                let url = resolve_url(base_url, href);
                match security::check_subresource(
                    base_url,
                    csp,
                    &url,
                    security::ResourceKind::Style,
                ) {
                    security::SubresourceDecision::Load(url) => {
                        fetch_slot.push(Some(resolved_urls.len()));
                        resolved_urls.push(url);
                    }
                    security::SubresourceDecision::Block(reason) => {
                        log::warn!("stylesheet blocked: {reason}");
                        fetch_slot.push(None);
                    }
                }
            }
        }
    }

    if resolved_urls.is_empty() && !inline_allowed {
        return Ok(Vec::new());
    }

    // Fetch all external stylesheets concurrently using join_all
    let fetch_futures = resolved_urls.iter().map(|url| {
        let url_clone = url.clone();
        async move {
            match fetch_css_file(&url_clone).await {
                Ok(content) => {
                    log::info!(
                        "Fetched external stylesheet: {} ({} bytes)",
                        crate::diagnostics::mask_url(&url_clone),
                        content.len()
                    );
                    Some(content)
                }
                Err(e) => {
                    log::warn!(
                        "Failed to fetch external stylesheet {}: {}",
                        crate::diagnostics::mask_url(&url_clone),
                        crate::diagnostics::mask_error_text(&format!("{e:?}"))
                    );
                    None
                }
            }
        }
    });

    let results = futures::future::join_all(fetch_futures).await;

    // One visited set across every sheet: two of them importing the same file
    // should fetch it once, and a sheet importing itself must still stop.
    let mut visited = std::collections::HashSet::new();
    for url in &resolved_urls {
        visited.insert(url.clone());
    }

    // Put every sheet back in document order.
    let mut out: Vec<StyleSheetSource> = Vec::new();
    for (source, slot) in sources.iter().zip(fetch_slot) {
        match source {
            CssSource::Inline(text) => {
                if inline_allowed {
                    out.push(StyleSheetSource {
                        href: None,
                        media: None,
                        text: resolve_imports(text, base_url, &mut visited, 0).await,
                    });
                }
            }
            CssSource::Link { media, .. } => {
                let Some(text) = slot.and_then(|i| results[i].clone()) else {
                    continue;
                };
                // An `@import` inside a media-scoped sheet is scoped with it,
                // so it is resolved into the sheet rather than into the merged
                // text, where it would have escaped the condition.
                out.push(StyleSheetSource {
                    href: slot.map(|i| resolved_urls[i].clone()),
                    media: media.clone(),
                    text: resolve_imports(&text, base_url, &mut visited, 0).await,
                });
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------ Where a document's CSS comes from ------

    /// The cascade breaks a specificity tie by source order, so the sources
    /// have to come back in the order the document writes them. MediaWiki puts
    /// its per-article `<style>` blocks in the body, after the skin's `<link>`s
    /// in the head; gathering all inline CSS first reversed that.
    #[test]
    fn css_sources_come_back_in_document_order() {
        let html = r#"<html><head>
            <link rel="stylesheet" href="/skin.css">
            <style>a { color: red }</style>
            </head><body>
            <style>a { color: lime }</style>
            <link rel="stylesheet" href="/late.css">
            </body></html>"#;
        assert_eq!(
            extract_css_sources(html),
            vec![
                CssSource::Link {
                    href: "/skin.css".to_string(),
                    media: None
                },
                CssSource::Inline("a { color: red }".to_string()),
                CssSource::Inline("a { color: lime }".to_string()),
                CssSource::Link {
                    href: "/late.css".to_string(),
                    media: None
                },
            ]
        );
    }

    /// A `media` attribute governs the whole sheet. Ignoring it is how a
    /// `media="print"` stylesheet lands on the screen.
    #[test]
    fn a_links_media_attribute_is_kept() {
        let html = r#"<link rel="stylesheet" href="/p.css" media="print">
                      <link rel="stylesheet" href="/s.css" media="screen and (min-width: 640px)">"#;
        assert_eq!(
            extract_css_sources(html),
            vec![
                CssSource::Link {
                    href: "/p.css".to_string(),
                    media: Some("print".to_string())
                },
                CssSource::Link {
                    href: "/s.css".to_string(),
                    media: Some("screen and (min-width: 640px)".to_string())
                },
            ]
        );
    }

    #[test]
    fn a_non_stylesheet_link_is_not_a_css_source() {
        let html = r#"<link rel="icon" href="/favicon.ico">
                      <link rel="preload" href="/x.css">"#;
        assert!(extract_css_sources(html).is_empty());
    }

    #[test]
    fn empty_response_detail_names_bot_protection() {
        let detail = empty_response_detail("https://www.amazon.co.jp/", 202, Some("challenge"));
        assert!(detail.contains("https://www.amazon.co.jp/"));
        assert!(detail.contains("202"));
        assert!(
            detail.contains("bot protection"),
            "a WAF challenge must be named, not reported as a generic failure: {detail}"
        );
        assert!(
            detail.contains("JavaScript"),
            "says what it would take: {detail}"
        );
    }

    #[test]
    fn empty_response_detail_without_waf_header() {
        let detail = empty_response_detail("https://example.com/", 204, None);
        assert!(detail.contains("204"));
        assert!(detail.contains("empty body"));
        assert!(
            !detail.contains("bot protection"),
            "do not claim bot protection without the header: {detail}"
        );
    }

    #[tokio::test]
    #[ignore] // Requires network access and Amazon may return WAF challenge page
    async fn test_fetch_amazon() {
        // amazon.co.jp answers automated clients with an AWS WAF challenge:
        // HTTP 202, `x-amzn-waf-action: challenge`, and a zero-length body.
        // The old version of this test only checked the final URL, so it passed
        // green while the fetch returned nothing and the page rendered blank.
        //
        // Either outcome is legitimate depending on what the WAF decides, but a
        // silent empty success is not: assert we either get real content or a
        // named EmptyResponse.
        match fetch("https://www.amazon.co.jp").await {
            Ok(r) => {
                assert!(
                    r.final_url.contains("amazon"),
                    "should stay on amazon: {}",
                    r.final_url
                );
                assert!(
                    !r.content.trim().is_empty(),
                    "a successful fetch must carry a body"
                );
            }
            Err(NetworkError::EmptyResponse(detail)) => {
                println!("amazon.co.jp is gating this client: {detail}");
                assert!(detail.contains("amazon"), "detail names the URL: {detail}");
            }
            Err(e) => panic!("unexpected transport failure: {e:?}"),
        }
    }

    #[tokio::test]
    #[ignore] // Requires network access
    async fn test_fetch_example_com() {
        let result = fetch("http://example.com").await;
        assert!(result.is_ok());
        let fetch_result = result.unwrap();
        assert!(
            fetch_result.content.contains("<!DOCTYPE") || fetch_result.content.contains("<html")
        );
        assert!(fetch_result.final_url.starts_with("http://example.com"));
    }

    // ------ Browser identity: UA and navigation headers ------

    #[test]
    fn user_agent_names_a_current_chrome_and_aruto() {
        assert!(
            USER_AGENT.contains("Chrome/143.0.0.0"),
            "the UA must claim the same Chrome major the sec-ch-ua hints do: {USER_AGENT}"
        );
        assert!(
            USER_AGENT.ends_with(&format!(" aruto/{}", env!("CARGO_PKG_VERSION"))),
            "the UA must keep the aruto product token: {USER_AGENT}"
        );

        // The UA's Chrome major and the sec-ch-ua brand versions are one number;
        // a future bump that moves one without the other is exactly the drift
        // this guards against.
        let chrome_major = USER_AGENT
            .split("Chrome/")
            .nth(1)
            .and_then(|rest| rest.split('.').next())
            .expect("a Chrome major version");
        let headers = browser_default_headers();
        let sec_ch_ua = headers
            .get("sec-ch-ua")
            .and_then(|v| v.to_str().ok())
            .expect("sec-ch-ua");
        assert!(
            sec_ch_ua.contains(&format!("v=\"{chrome_major}\"")),
            "sec-ch-ua {sec_ch_ua} disagrees with the UA's Chrome/{chrome_major}"
        );
    }

    #[test]
    fn browser_default_headers_are_the_measured_navigation_set() {
        let headers = browser_default_headers();
        let expected = [
            (
                "accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
            ),
            ("accept-language", "ja,en-US;q=0.9,en;q=0.8"),
            (
                "sec-ch-ua",
                "\"Chromium\";v=\"143\", \"Google Chrome\";v=\"143\", \"Not.A/Brand\";v=\"24\"",
            ),
            ("sec-ch-ua-mobile", "?0"),
            ("sec-ch-ua-platform", "\"Windows\""),
            ("sec-fetch-dest", "document"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-site", "none"),
            ("sec-fetch-user", "?1"),
            ("upgrade-insecure-requests", "1"),
        ];
        assert_eq!(
            headers.len(),
            expected.len(),
            "no extra headers without a reason"
        );
        for (name, value) in expected {
            let sent = headers
                .get(name)
                .unwrap_or_else(|| panic!("{name} is missing from the defaults"));
            assert_eq!(sent.to_str().expect("ascii value"), value, "{name}");
        }
        // Deliberately absent: aruto cannot decompress a gzip body itself, so
        // advertising Accept-Encoding would risk an undecodable response.
        assert!(headers.get(reqwest::header::ACCEPT_ENCODING).is_none());
    }

    /// The defaults must actually reach the wire — that is the wiring a server
    /// sees, and what the measured browser-like probe got right.
    #[tokio::test]
    async fn the_client_sends_the_browser_headers_on_the_wire() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let addr = listener.local_addr().expect("local address");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = socket.read(&mut chunk).await.expect("read");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write response");
            request
        });

        let response = http_client()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("the request reaches the local listener");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let request = server.await.expect("server task");
        let sent: Vec<(String, String)> = request
            .lines()
            .skip(1)
            .take_while(|line| !line.trim().is_empty())
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();

        for (name, value) in browser_default_headers().iter() {
            let seen = sent
                .iter()
                .find(|(n, _)| n == name.as_str())
                .unwrap_or_else(|| panic!("{name} is not on the wire:\n{request}"));
            assert_eq!(
                seen.1,
                value.to_str().expect("ascii value"),
                "{name} carries the wrong value"
            );
        }
        let ua = sent
            .iter()
            .find(|(n, _)| n == "user-agent")
            .unwrap_or_else(|| panic!("user-agent is not on the wire:\n{request}"));
        assert_eq!(ua.1, USER_AGENT, "the wire UA is the shared constant");
    }

    /// Encode `text` with a named encoding, for round-trip decode tests.
    fn encode_as(label: &str, text: &str) -> Vec<u8> {
        let encoding = encoding_rs::Encoding::for_label(label.as_bytes()).unwrap();
        encoding.encode(text).0.into_owned()
    }

    /// The cookies the jar would send with a request to `url`.
    fn cookies_for(jar: &cookies::CookieJar, url: &str) -> String {
        use reqwest::cookie::CookieStore;
        jar.cookies(&url.parse().unwrap())
            .map(|v| v.to_str().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn the_shared_client_carries_the_shared_jar() {
        // The wiring is what matters: a client built per request would accept a
        // Set-Cookie and then discard it with the client.
        let jar = cookie_jar();
        jar.add_cookie_str(
            "wired=yes; Path=/",
            &"https://aruto.test/".parse().unwrap(),
        );
        assert_eq!(cookies_for(jar, "https://aruto.test/"), "wired=yes");

        // And the client is genuinely one instance, not rebuilt per call.
        assert!(std::ptr::eq(http_client(), http_client()));
    }

    /// The anonymous CORS gate (`*` accepted) is only sound while the request
    /// carries no credentials, so [`fetch_cors`] goes through the jar-less
    /// [`anon_client_for`]: a cookie the jar holds for the target origin must
    /// never appear on the wire, and a `Set-Cookie` in the answer must not
    /// reach the jar either.
    #[tokio::test]
    async fn the_anonymous_fetch_sends_no_cookies_and_accepts_a_wildcard() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let addr = listener.local_addr().expect("local address");
        let url = format!("http://{addr}/font.woff2");

        // A cookie the shared jar holds for this origin: the shared client
        // would send it, the anonymous one must not.
        let jar = cookie_jar();
        jar.add_cookie_str(
            "anonprobe=yes; Path=/",
            &format!("http://{addr}/").parse().expect("a valid URL"),
        );

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = socket.read(&mut chunk).await.expect("read");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let body = b"fontbytes";
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 access-control-allow-origin: *\r\n\
                 set-cookie: anonstored=1; Path=/\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.write_all(body).await.expect("write body");
            socket.flush().await.expect("flush");
            request
        });

        // A document from elsewhere, so the answer `*` is what lets the fetch
        // through at all: the anonymous gate is genuinely exercised
        // cross-origin, not passed by same-origin.
        let bytes = fetch_cors(&url, "http://elsewhere.test/", std::time::Duration::from_secs(10))
            .await
            .expect("a `*` answer must let an anonymous fetch through");
        assert_eq!(bytes, b"fontbytes");

        let request = server.await.expect("server task");
        assert!(
            !request
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("cookie:")),
            "the anonymous fetch must carry no cookie, got:\n{request}"
        );

        // The answer's Set-Cookie must not land in the jar either: an
        // anonymous fetch is not part of the browsing session.
        assert!(
            !cookies_for(jar, &format!("http://{addr}/")).contains("anonstored"),
            "an anonymous fetch must not store a Set-Cookie"
        );
    }

    /// The anonymous fetch must not fall back to a credentialed client when a
    /// redirect is involved: reqwest follows the 3xx on the same jar-less
    /// client it started with, so the walk stays anonymous end to end — no hop
    /// sends the jar's cookie, and no `Set-Cookie` on any hop reaches the jar.
    #[tokio::test]
    async fn an_anonymous_redirect_stays_anonymous_on_every_hop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let addr = listener.local_addr().expect("local address");
        let url = format!("http://{addr}/start");
        let final_url = format!("http://{addr}/final");

        // A cookie the shared jar holds for this origin: a credentialed walk
        // would send it on the first request; the anonymous one must not.
        let jar = cookie_jar();
        jar.add_cookie_str(
            "anonredir=yes; Path=/",
            &format!("http://{addr}/").parse().expect("a valid URL"),
        );

        let server = tokio::spawn(async move {
            async fn request_of(socket: &mut tokio::net::TcpStream) -> String {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = socket.read(&mut chunk).await.expect("read");
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&request).into_owned()
            }

            // Hop 1: a redirect that also tries to store a cookie.
            let (mut socket, _) = listener.accept().await.expect("accept hop 1");
            let first = request_of(&mut socket).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\n\
                 location: {final_url}\r\n\
                 set-cookie: anonredirstored=1; Path=/\r\n\
                 content-length: 0\r\n\
                 connection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
            drop(socket);

            // Hop 2: the answer, with a `*` the anonymous gate accepts.
            let (mut socket, _) = listener.accept().await.expect("accept hop 2");
            let second = request_of(&mut socket).await;
            let body = b"fontbytes";
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 access-control-allow-origin: *\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.write_all(body).await.expect("write body");
            socket.flush().await.expect("flush");
            (first, second)
        });

        let bytes = fetch_cors(&url, "http://elsewhere.test/", std::time::Duration::from_secs(10))
            .await
            .expect("a `*` answer must let the redirected anonymous fetch through");
        assert_eq!(bytes, b"fontbytes");

        let (first, second) = server.await.expect("server task");
        for (hop, request) in [("first", &first), ("redirected", &second)] {
            assert!(
                !request
                    .lines()
                    .any(|line| line.to_ascii_lowercase().starts_with("cookie:")),
                "the anonymous fetch must carry no cookie on the {hop} request, got:\n{request}"
            );
        }
        assert!(
            second
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("get /final")),
            "the client must actually have followed the redirect, got:\n{second}"
        );

        // Neither hop's Set-Cookie may land in the jar: an anonymous fetch is
        // not part of the browsing session, redirected or not.
        assert!(
            !cookies_for(jar, &format!("http://{addr}/")).contains("anonredirstored"),
            "an anonymous fetch must not store a Set-Cookie, even across redirects"
        );
    }

    /// The anonymous path picks the jar-less client up front and never reaches
    /// for the credentialed one: the cert-exception choice mirrors
    /// [`client_for`], but stays on the anonymous side, and the selection is
    /// stable per URL — a redirect followed on the same client cannot fall
    /// back to a jar-bearing one midway through a fetch.
    #[test]
    fn the_anonymous_client_never_falls_back_to_the_credentialed_one() {
        let anon = anon_client_for("http://anon-pin.test/font.woff2");
        assert!(std::ptr::eq(anon, &*ANON_HTTP_CLIENT));
        assert!(std::ptr::eq(anon, anon_client_for("http://anon-pin.test/other")));
        assert!(!std::ptr::eq(anon, http_client()));
        assert!(!std::ptr::eq(anon, &*INSECURE_CLIENT));

        security::add_cert_exception("anon-pin-insecure.test");
        let anon = anon_client_for("http://anon-pin-insecure.test/font.woff2");
        assert!(std::ptr::eq(anon, &*ANON_INSECURE_CLIENT));
        assert!(!std::ptr::eq(anon, http_client()));
        assert!(!std::ptr::eq(anon, &*INSECURE_CLIENT));
    }

    #[test]
    fn meta_charset_decodes_a_shift_jis_page() {
        // The header says nothing; only the document declares the encoding.
        let html = "<html><head><meta charset=\"Shift_JIS\"></head><body>日本語</body></html>";
        let bytes = encode_as("shift_jis", html);
        assert!(
            std::str::from_utf8(&bytes).is_err(),
            "the fixture must really be Shift_JIS, not UTF-8"
        );

        let (decoded, encoding) = decode_body(&bytes, Some("text/html"));
        assert_eq!(encoding, "Shift_JIS");
        assert!(decoded.contains("日本語"), "got: {decoded}");
    }

    #[test]
    fn http_equiv_meta_is_understood_too() {
        let html = "<html><head><meta http-equiv=\"Content-Type\" \
                    content=\"text/html; charset=EUC-JP\"></head><body>日本語</body></html>";
        let bytes = encode_as("euc-jp", html);

        let (decoded, encoding) = decode_body(&bytes, None);
        assert_eq!(encoding, "EUC-JP");
        assert!(decoded.contains("日本語"), "got: {decoded}");
    }

    #[test]
    fn content_type_header_beats_the_document() {
        // A header charset is authoritative; the meta tag must not override it.
        let html = "<html><head><meta charset=\"utf-8\"></head><body>日本語</body></html>";
        let bytes = encode_as("shift_jis", html);

        let (decoded, encoding) = decode_body(&bytes, Some("text/html; charset=Shift_JIS"));
        assert_eq!(encoding, "Shift_JIS");
        assert!(decoded.contains("日本語"), "got: {decoded}");
    }

    #[test]
    fn a_bom_wins_over_every_declaration() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("<meta charset=\"shift_jis\">日本語".as_bytes());

        let (decoded, encoding) = decode_body(&bytes, Some("text/html; charset=euc-jp"));
        assert_eq!(encoding, "UTF-8");
        assert!(decoded.contains("日本語"), "got: {decoded}");
        assert!(!decoded.starts_with('\u{feff}'), "the BOM is consumed");
    }

    #[test]
    fn plain_utf8_is_unaffected() {
        let html = "<html><body>日本語 and ASCII</body></html>";
        let (decoded, encoding) = decode_body(html.as_bytes(), Some("text/html; charset=utf-8"));
        assert_eq!(encoding, "UTF-8");
        assert_eq!(decoded, html);
    }

    #[test]
    fn a_meta_charset_past_the_prescan_window_is_not_used() {
        // Browsers only scan the first kilobyte; a declaration after it is too
        // late to change the decode.
        let padding = " ".repeat(CHARSET_PRESCAN_BYTES + 64);
        let html = format!("<html><head>{padding}<meta charset=\"shift_jis\"></head></html>");
        assert_eq!(decode_body(html.as_bytes(), None).1, "UTF-8");
    }

    #[test]
    fn charset_from_content_type_handles_quotes_and_extra_params() {
        assert_eq!(
            charset_from_content_type("text/html; charset=\"Shift_JIS\"; boundary=x").as_deref(),
            Some("Shift_JIS")
        );
        assert_eq!(
            charset_from_content_type("text/html; Charset = euc-jp").as_deref(),
            Some("euc-jp")
        );
        assert_eq!(charset_from_content_type("text/html").as_deref(), None);
    }

    #[test]
    fn prescan_ignores_attributes_that_merely_end_in_charset() {
        let html = "<html><head><meta data-charset=\"shift_jis\"></head></html>";
        assert_eq!(prescan_meta_charset(html.as_bytes()), None);
    }

    #[test]
    fn an_unknown_charset_label_falls_back_to_utf8() {
        let html = "<html><head><meta charset=\"not-a-real-encoding\"></head><body>x</body></html>";
        assert_eq!(decode_body(html.as_bytes(), None).1, "UTF-8");
    }

    #[test]
    fn test_fetch_result_fields() {
        let fr = FetchResult {
            content: "hello".to_string(),
            final_url: "https://example.com".to_string(),
            encoding: "UTF-8",
            csp: Vec::new(),
            status: 200,
            headers: vec![("content-type".to_string(), "text/html".to_string())],
        };
        assert_eq!(fr.content, "hello");
        assert_eq!(fr.final_url, "https://example.com");
        assert_eq!(fr.status, 200);
        assert_eq!(fr.headers, vec![("content-type".to_string(), "text/html".to_string())]);
    }

    #[test]
    fn test_extract_css_from_style_tags() {
        let html = r#"<!DOCTYPE html><html><head>
            <style>body { margin: 0; }</style>
            <style>.foo { color: red; }</style>
        </head><body><div>Hello</div></body></html>"#;

        let css = extract_css(html);
        assert!(css.contains("margin: 0"));
        assert!(css.contains("color: red"));
    }

    #[test]
    fn test_extract_css_empty_html() {
        let html = r#"<!DOCTYPE html><html><head></head><body></body></html>"#;
        let css = extract_css(html);
        assert!(css.is_empty());
    }

    #[test]
    fn test_extract_external_css_urls_single() {
        let html = r#"<!DOCTYPE html><html><head>
            <link rel="stylesheet" href="/css/main.css">
        </head><body></body></html>"#;

        let urls = extract_external_css_urls(html);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "/css/main.css");
    }

    #[test]
    fn test_extract_external_css_urls_multiple() {
        let html = r#"<!DOCTYPE html><html><head>
            <link rel="stylesheet" href="https://cdn.example.com/lib.css">
            <link rel="stylesheet" href="/css/main.css">
            <link rel="stylesheet" href="styles/theme.css">
            <link rel="icon" href="/favicon.ico">
        </head><body></body></html>"#;

        let urls = extract_external_css_urls(html);
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0], "https://cdn.example.com/lib.css");
        assert_eq!(urls[1], "/css/main.css");
        assert_eq!(urls[2], "styles/theme.css");
    }

    #[test]
    fn test_extract_external_css_urls_ignores_non_stylesheet() {
        let html = r#"<!DOCTYPE html><html><head>
            <link rel="icon" href="/favicon.ico">
            <link rel="preconnect" href="https://fonts.googleapis.com">
        </head><body></body></html>"#;

        let urls = extract_external_css_urls(html);
        assert_eq!(urls.len(), 0);
    }

    #[test]
    fn test_resolve_absolute_https_url() {
        assert_eq!(
            resolve_url(
                "https://example.com/page",
                "https://cdn.example.com/style.css"
            ),
            "https://cdn.example.com/style.css"
        );
    }

    #[test]
    fn test_resolve_absolute_http_url() {
        assert_eq!(
            resolve_url("https://example.com/page", "http://other.com/style.css"),
            "http://other.com/style.css"
        );
    }

    #[test]
    fn test_resolve_protocol_relative_url_https() {
        // Protocol-relative URL should inherit https scheme from base
        assert_eq!(
            resolve_url("https://example.com/page", "//cdn.example.com/style.css"),
            "https://cdn.example.com/style.css"
        );
    }

    #[test]
    fn test_resolve_protocol_relative_url_http() {
        // Protocol-relative URL should inherit http scheme from base
        assert_eq!(
            resolve_url("http://example.com/page", "//cdn.example.com/style.css"),
            "http://cdn.example.com/style.css"
        );
    }

    #[test]
    fn test_extract_external_css_urls_max_limit() {
        // Generate HTML with 60 <link> tags — only MAX_EXTERNAL_SHEETS (50) should be fetched
        let mut html = String::from("<html><head>");
        for i in 0..60 {
            html.push_str(&format!(
                r#"<link rel="stylesheet" href="/css/style{}.css">"#,
                i
            ));
        }
        html.push_str("</head><body></body></html>");

        let urls = extract_external_css_urls(&html);
        // extract_external_css_urls returns all URLs; fetch_external_css caps at MAX_EXTERNAL_SHEETS
        assert_eq!(urls.len(), 60, "extract should find all 60 URLs");

        // Verify the cap constant
        assert_eq!(MAX_EXTERNAL_SHEETS, 50);
    }

    #[test]
    fn test_resolve_root_relative_url() {
        assert_eq!(
            resolve_url("https://example.com/page/index.html", "/css/main.css"),
            "https://example.com/css/main.css"
        );
    }

    #[test]
    fn test_resolve_root_relative_url_http() {
        assert_eq!(
            resolve_url("http://example.com/path/", "/styles.css"),
            "http://example.com/styles.css"
        );
    }

    #[test]
    fn test_resolve_relative_url_with_directory() {
        assert_eq!(
            resolve_url("https://example.com/page/index.html", "css/style.css"),
            "https://example.com/page/css/style.css"
        );
    }

    #[test]
    fn test_resolve_relative_url_no_trailing_slash() {
        assert_eq!(
            resolve_url("https://example.com/page", "style.css"),
            "https://example.com/style.css"
        );
    }

    #[tokio::test]
    async fn test_fetch_external_css_no_external() {
        let html = r#"<!DOCTYPE html><html><head>
            <style>body { margin: 0; }</style>
        </head><body></body></html>"#;

        let result =
            fetch_external_css("https://example.com", html, &security::Csp::default()).await;
        assert!(result.is_ok());
        let css = result.unwrap();
        assert!(css.contains("margin: 0"));
    }

    #[tokio::test]
    async fn test_fetch_external_css_empty_graceful() {
        let html = r#"<!DOCTYPE html><html><head></head><body></body></html>"#;

        let result =
            fetch_external_css("https://example.com", html, &security::Csp::default()).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_resolve_image_relative_path() {
        assert_eq!(
            resolve_url("https://example.com/page/", "images/logo.png"),
            "https://example.com/page/images/logo.png"
        );
    }

    #[test]
    fn test_resolve_image_root_path() {
        assert_eq!(
            resolve_url("https://example.com/page/index.html", "/assets/img.png"),
            "https://example.com/assets/img.png"
        );
    }

    #[test]
    fn test_resolve_image_already_absolute() {
        assert_eq!(
            resolve_url("https://example.com", "https://cdn.example.com/image.jpg"),
            "https://cdn.example.com/image.jpg"
        );
    }

    // ------ Diagnostics: the tiny-body boundary, the fetch result, the
    // ------ redirect cap (task browserenginetest-20261218-003, finding 6)

    /// The tiny-body warning covers exactly the lengths under
    /// [`TINY_BODY_WARN_BYTES`], pinned at both ends so a change to the
    /// threshold or the comparison cannot silently widen or narrow it. An
    /// empty body never reaches the warning in the real flow — it is rejected
    /// as [`NetworkError::EmptyResponse`] first — but the predicate keeps 0
    /// out of the warning range regardless.
    #[test]
    fn the_tiny_body_warning_covers_exactly_the_lengths_under_the_threshold() {
        assert!(
            is_tiny_body(TINY_BODY_WARN_BYTES - 1),
            "one byte under the threshold is a stub"
        );
        assert!(
            !is_tiny_body(TINY_BODY_WARN_BYTES),
            "a body of exactly the threshold size is not a stub"
        );
        assert!(
            !is_tiny_body(TINY_BODY_WARN_BYTES + 1),
            "a body over the threshold is not a stub"
        );
        assert!(
            !is_tiny_body(0),
            "an empty body is the EmptyResponse case, not the tiny-body one"
        );
    }

    /// The status and every response header must survive the trip into a
    /// [`FetchResult`]: the diagnostics report shows both, and a readable
    /// 404 page is rendered like any other document rather than rejected.
    /// Built from a plain `http::Response` so the test needs no server.
    #[tokio::test]
    async fn into_fetch_result_carries_the_status_and_every_header() {
        let response = reqwest::Response::from(
            http::Response::builder()
                .status(404)
                .header("content-type", "text/html")
                .header("x-amzn-waf-action", "Challenge")
                .body("<html>not found</html>".to_string())
                .expect("a valid response"),
        );

        let result = into_fetch_result(response)
            .await
            .expect("a readable body is never an error, 404 or not");
        assert_eq!(result.status, 404);
        assert_eq!(result.content, "<html>not found</html>");

        let headers: Vec<(&str, &str)> = result
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert!(
            headers.contains(&("content-type", "text/html")),
            "the content type must be on the record, got: {headers:?}"
        );
        assert!(
            headers.contains(&("x-amzn-waf-action", "Challenge")),
            "every response header is collected for diagnostics, got: {headers:?}"
        );
    }

    /// An empty body is the one case that cannot be rendered, so it is the
    /// one case that is an error — even when the status looks fine.
    #[tokio::test]
    async fn into_fetch_result_rejects_an_empty_body() {
        let response = reqwest::Response::from(
            http::Response::builder()
                .status(200)
                .header("content-type", "text/html")
                .body(String::new())
                .expect("a valid response"),
        );

        let result = into_fetch_result(response).await;
        match result {
            Err(NetworkError::EmptyResponse(detail)) => {
                assert!(
                    detail.contains("empty body"),
                    "the detail must say what happened, got: {detail}"
                );
            }
            Ok(fetched) => {
                panic!("expected EmptyResponse, got a result for {}", fetched.final_url)
            }
            Err(other) => panic!("expected EmptyResponse, got: {other:?}"),
        }
    }

    /// The logging policy still enforces the redirect cap: a server that
    /// keeps answering 302 gets exactly [`MAX_REDIRECTS`] hops, then the
    /// fetch fails with a redirect error. A fresh client (no shared cookie
    /// jar) and a plain TCP listener keep the test independent of every
    /// other client in this module.
    #[tokio::test]
    async fn the_redirect_policy_stops_at_the_maximum_number_of_hops() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let addr = listener.local_addr().expect("local address");

        let served = Arc::new(AtomicUsize::new(0));
        let server_served = Arc::clone(&served);
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;

            async fn request_of(socket: &mut tokio::net::TcpStream) -> String {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = socket.read(&mut chunk).await.expect("read");
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                String::from_utf8_lossy(&request).into_owned()
            }

            // One 302 per request the policy allows: the initial request
            // plus MAX_REDIRECTS followed hops, each pointing at the next.
            // Counted before answering, so once the client has seen the
            // last response, every count below has certainly happened.
            // Each request is read to its end before the socket drops: a
            // socket dropped with an unread request gets reset on Windows,
            // which surfaces as ConnectionAborted on the client side.
            for hop in 0..=MAX_REDIRECTS {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let request = request_of(&mut socket).await;
                assert!(
                    request.starts_with("GET "),
                    "every hop is a plain GET, got:\n{request}"
                );
                server_served.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 302 Found\r\n\
                     location: /hop-{hop}\r\n\
                     content-length: 0\r\n\
                     connection: close\r\n\r\n"
                );
                socket.write_all(response.as_bytes()).await.expect("write");
                socket.flush().await.expect("flush");
                drop(socket);
            }
        });

        let client = reqwest::Client::builder()
            .redirect(logging_redirect_policy())
            .build()
            .expect("a client");
        let err = client
            .get(format!("http://{addr}/start"))
            .send()
            .await
            .expect_err("the policy must stop the walk");
        assert!(err.is_redirect(), "expected a redirect error, got: {err:?}");
        assert_eq!(
            served.load(Ordering::SeqCst),
            MAX_REDIRECTS + 1,
            "the server must have answered exactly the initial request plus the allowed hops"
        );

        server.abort();
    }
}
