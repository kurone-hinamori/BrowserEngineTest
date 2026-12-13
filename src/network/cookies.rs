//! The cookie jar, and the file it survives in.
//!
//! Cookies are what a session *is*: sign in, and the answer is a `Set-Cookie`
//! the browser is expected to hand back on every later request. The jar used to
//! be `reqwest::cookie::Jar`, which keeps them in memory and nowhere else — so
//! signing in worked until the window closed, and then the browser was a
//! stranger to the site again.
//!
//! What is written out is only what the site asked to be kept: a cookie with an
//! `Expires` or a `Max-Age`. A session cookie — no expiry, meaning "until the
//! browser closes" — is deliberately dropped on the way to disk, because
//! keeping it would outlive what the site asked for. Expired cookies are
//! discarded on the way back in.

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use reqwest::Url;
use reqwest::header::HeaderValue;

/// Every cookie the browser is holding, and where they are kept.
///
/// One jar for the process, because a cookie belongs to an origin rather than
/// to a tab: two tabs on one site are one session, which is what a reader
/// expects when they open a link in a second tab.
#[derive(Debug)]
pub struct CookieJar {
    store: RwLock<cookie_store::CookieStore>,
    path: Option<PathBuf>,
    /// Bumped by every response that sets a cookie, so a save can tell whether
    /// there is anything to write without comparing the whole jar.
    revision: AtomicU64,
    /// The revision at the last successful write.
    saved_revision: AtomicU64,
}

impl Default for CookieJar {
    fn default() -> Self {
        Self {
            store: RwLock::new(cookie_store::CookieStore::default()),
            path: None,
            revision: AtomicU64::new(0),
            saved_revision: AtomicU64::new(0),
        }
    }
}

/// The file the jar is kept in, inside the profile directory.
const FILE_NAME: &str = "cookies.json";

impl CookieJar {
    /// Read the jar the last run left behind, or start empty.
    pub fn load() -> Self {
        match crate::profile::profile_path(FILE_NAME) {
            Some(path) => Self::load_from(&path),
            None => {
                log::info!("no profile directory; cookies will last only for this run");
                Self::default()
            }
        }
    }

    /// Read a jar from a specific file.
    ///
    /// A file that is missing, unreadable or corrupt gives an empty jar rather
    /// than an error: the cost is signing in again, and refusing to browse
    /// would be the worse answer.
    pub fn load_from(path: &Path) -> Self {
        let store = match std::fs::File::open(path) {
            Ok(file) => match cookie_store::serde::json::load(BufReader::new(file)) {
                Ok(store) => {
                    log::info!(
                        "loaded {} cookies from {}",
                        store.iter_unexpired().count(),
                        path.display()
                    );
                    store
                }
                Err(e) => {
                    log::warn!("could not read the cookie jar at {}: {e}", path.display());
                    cookie_store::CookieStore::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                cookie_store::CookieStore::default()
            }
            Err(e) => {
                log::warn!("could not open the cookie jar at {}: {e}", path.display());
                cookie_store::CookieStore::default()
            }
        };

        Self {
            store: RwLock::new(store),
            path: Some(path.to_path_buf()),
            revision: AtomicU64::new(0),
            saved_revision: AtomicU64::new(0),
        }
    }

    /// Add a cookie by hand, as a `Set-Cookie` header would.
    ///
    /// This is also the path a page's `document.cookie = ...` takes, so two
    /// rules of the storage model (RFC 6265 §5.3) apply on top of the plain
    /// insert: the `HttpOnly` attribute on the incoming string is ignored —
    /// a cookie marked HttpOnly is one script cannot read back, and
    /// honouring the flag would let a page write a cookie into a hole it
    /// cannot see — and an HttpOnly cookie the jar already holds is never
    /// replaced, because those are the site's to set and script's not to
    /// touch. Only a *response* may replace one; the store's own check
    /// covers non-http request URIs, not a script write over https.
    pub fn add_cookie_str(&self, cookie: &str, url: &Url) {
        let Ok(parsed) = cookie::Cookie::parse(cookie.to_string()) else {
            return;
        };
        let mut parsed = parsed.into_owned();
        if parsed.http_only().unwrap_or(false) {
            parsed.set_http_only(None);
        }

        // Refuse to overwrite an HttpOnly cookie already in the jar. The
        // key is derived exactly as `CookieStore::insert` derives it — the
        // same domain (host-only or attribute), the same default-path rule,
        // the same name — so this finds the cookie a response set.
        if let Ok(scoped) = cookie_store::Cookie::try_from_raw_cookie(&parsed, url) {
            if let (Some(domain), Ok(store)) = (scoped.domain.as_cow(), self.store.read()) {
                let held = store
                    .get_any(&domain, &scoped.path, parsed.name())
                    .map(|held| held.http_only().unwrap_or(false))
                    .unwrap_or(false);
                if held {
                    log::debug!(
                        "ignoring a script write over the HttpOnly cookie `{}`",
                        parsed.name()
                    );
                    return;
                }
            }
        }

        if let Ok(mut store) = self.store.write() {
            store.store_response_cookies(std::iter::once(parsed), url);
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The cookies a page sees through `document.cookie`, as the
    /// `name=value; ...` string it is read as.
    ///
    /// The same rules the request header uses — domain and path matching,
    /// `Secure` over plaintext, and expiry — with `HttpOnly` taken out, since
    /// those cookies are script's to neither read nor write.
    pub fn document_cookie(&self, url: &Url) -> String {
        let Ok(store) = self.store.read() else {
            return String::new();
        };
        store
            .matches(url)
            .iter()
            .filter(|cookie| !cookie.http_only().unwrap_or(false))
            .map(|cookie| cookie.name_value())
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// How many unexpired cookies the jar is holding.
    pub fn len(&self) -> usize {
        self.store
            .read()
            .map(|store| store.iter_unexpired().count())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Which sites the jar is holding cookies for, and how many each has.
    ///
    /// Enough to answer "what does this browser remember about me", which is
    /// the question the reader is really asking before they clear it. Names and
    /// values are deliberately not reported: a session cookie *is* the session,
    /// and showing it puts it wherever the page is shown.
    pub fn sites(&self) -> Vec<(String, usize)> {
        let Ok(store) = self.store.read() else {
            return Vec::new();
        };
        let mut counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for cookie in store.iter_unexpired() {
            let host = cookie
                .domain
                .as_cow()
                .map(|d| d.into_owned())
                .unwrap_or_else(|| "(不明)".to_string());
            *counts.entry(host).or_insert(0) += 1;
        }
        counts.into_iter().collect()
    }

    /// Throw every cookie away, on disk as well as in memory.
    ///
    /// This is "sign me out of everything and forget that I was here", so it
    /// has to reach the file too — clearing only memory would put every cookie
    /// back on the next start.
    pub fn clear(&self) {
        if let Ok(mut store) = self.store.write() {
            store.clear();
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
        if let Some(path) = &self.path {
            match std::fs::remove_file(path) {
                Ok(()) => log::info!("cleared the cookie jar and removed {}", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log::warn!("could not remove {}: {e}", path.display()),
            }
        }
        self.saved_revision
            .store(self.revision.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Write the jar out, but only if a response has changed it since the last
    /// write.
    ///
    /// Called where a page load has finished rather than on every frame: the
    /// file is small, but it is still a file.
    pub fn save_if_changed(&self) {
        let revision = self.revision.load(Ordering::Relaxed);
        if revision == self.saved_revision.load(Ordering::Relaxed) {
            return;
        }
        if let Err(e) = self.save() {
            log::warn!("could not save cookies: {e}");
            return;
        }
        self.saved_revision.store(revision, Ordering::Relaxed);
    }

    /// Write the jar out now.
    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let Ok(store) = self.store.read() else {
            return Ok(());
        };

        // Built in memory and written in one call: a jar half-written by an
        // interrupted run would be read back as a corrupt file, and the reader
        // would be signed out of everything.
        let mut bytes: Vec<u8> = Vec::new();
        // Only unexpired, persistent cookies — session cookies are meant to die
        // with the browser, so they never reach the file.
        cookie_store::serde::json::save(&store, &mut bytes)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        std::fs::write(path, bytes)
    }
}

impl reqwest::cookie::CookieStore for CookieJar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let parsed = cookie_headers.filter_map(|value| {
            let text = value.to_str().ok()?;
            cookie::Cookie::parse(text.to_string())
                .ok()
                .map(|c| c.into_owned())
        });

        let Ok(mut store) = self.store.write() else {
            return;
        };
        store.store_response_cookies(parsed, url);
        // Bumped for any `Set-Cookie` at all, not only a new name: a refreshed
        // session cookie has the same name and a different value, and losing
        // that is losing the session.
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let store = self.store.read().ok()?;
        // `get_request_values` is what applies the rules: domain and path
        // matching, `Secure` over plaintext, and expiry.
        let header = store
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        if header.is_empty() {
            return None;
        }
        HeaderValue::from_str(&header).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::cookie::CookieStore as _;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("a valid URL")
    }

    /// Feed the jar a `Set-Cookie` the way a response would.
    fn set(jar: &CookieJar, header: &str, at: &str) {
        let value = HeaderValue::from_str(header).expect("a header value");
        jar.set_cookies(&mut [&value].into_iter(), &url(at));
    }

    /// What the jar would send back to `at`.
    fn sent(jar: &CookieJar, at: &str) -> String {
        jar.cookies(&url(at))
            .map(|v| v.to_str().unwrap_or_default().to_string())
            .unwrap_or_default()
    }

    /// The same, sorted — the header's order is the store's business, and a
    /// test that pins it is testing the wrong thing.
    fn sent_sorted(jar: &CookieJar, at: &str) -> Vec<String> {
        let header = sent(jar, at);
        let mut parts: Vec<String> = header
            .split("; ")
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .collect();
        parts.sort();
        parts
    }

    /// A jar backed by a file in a directory of this test's own.
    fn jar_in(dir: &Path) -> CookieJar {
        CookieJar::load_from(&dir.join(FILE_NAME))
    }

    /// A scratch directory that is removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("aruto-cookie-{name}"));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("a scratch directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_cookie_comes_back_on_the_next_request_to_the_same_site() {
        let jar = CookieJar::default();
        set(&jar, "session=abc; Path=/", "https://example.com/login");

        assert_eq!(sent(&jar, "https://example.com/account"), "session=abc");
        // A different site is a different jar as far as the site can tell.
        assert_eq!(sent(&jar, "https://other.example.org/"), "");
    }

    #[test]
    fn document_cookie_shows_the_cookies_a_page_may_read() {
        let jar = CookieJar::default();
        set(&jar, "visible=1; Path=/", "https://example.com/");
        set(&jar, "secret=2; Path=/; HttpOnly", "https://example.com/");

        // HttpOnly is the site's to set and script's not to see.
        assert_eq!(jar.document_cookie(&url("https://example.com/")), "visible=1");
        // The same scoping rules apply as for the request header.
        assert_eq!(jar.document_cookie(&url("https://other.example.org/")), "");
    }

    #[test]
    fn document_cookie_of_an_empty_jar_is_empty() {
        let jar = CookieJar::default();
        assert_eq!(jar.document_cookie(&url("https://example.com/")), "");
    }

    #[test]
    fn a_script_write_ignores_the_httponly_attribute_it_claims() {
        let jar = CookieJar::default();
        // `document.cookie` is the only way to reach `add_cookie_str`, and a
        // cookie marked HttpOnly is one script cannot read back — so the
        // attribute is dropped rather than honoured, and the cookie lands
        // where script can see it instead of in a hole it cannot.
        jar.add_cookie_str("mine=1; HttpOnly; Path=/", &url("https://example.com/"));

        assert_eq!(sent(&jar, "https://example.com/"), "mine=1");
        assert_eq!(jar.document_cookie(&url("https://example.com/")), "mine=1");
    }

    #[test]
    fn a_script_write_cannot_replace_an_httponly_cookie() {
        let jar = CookieJar::default();
        // The site set this one; only a response may replace it.
        set(&jar, "secret=1; HttpOnly; Path=/", "https://example.com/");

        jar.add_cookie_str(
            "secret=hijacked; HttpOnly; Path=/",
            &url("https://example.com/"),
        );
        jar.add_cookie_str("secret=hijacked; Path=/", &url("https://example.com/"));

        // The request still carries the site's value, and script still cannot
        // see it — the write was refused, not merely out of sight.
        assert_eq!(sent(&jar, "https://example.com/"), "secret=1");
        assert_eq!(jar.document_cookie(&url("https://example.com/")), "");
    }

    #[test]
    fn a_script_write_still_replaces_an_ordinary_cookie() {
        let jar = CookieJar::default();
        set(&jar, "visible=1; Path=/", "https://example.com/");

        // An ordinary cookie is script's to replace — even when the
        // replacement claims HttpOnly, which is ignored rather than honoured,
        // so the replaced cookie does not become unreadable.
        jar.add_cookie_str(
            "visible=2; HttpOnly; Path=/",
            &url("https://example.com/"),
        );

        assert_eq!(sent(&jar, "https://example.com/"), "visible=2");
        assert_eq!(jar.document_cookie(&url("https://example.com/")), "visible=2");
    }

    #[test]
    fn a_secure_cookie_is_not_sent_over_plaintext() {
        let jar = CookieJar::default();
        set(&jar, "token=xyz; Secure", "https://example.com/");

        assert_eq!(sent(&jar, "https://example.com/"), "token=xyz");
        assert_eq!(sent(&jar, "http://example.com/"), "");
    }

    #[test]
    fn path_and_domain_decide_who_gets_the_cookie() {
        let jar = CookieJar::default();
        set(&jar, "deep=1; Path=/account", "https://example.com/account");
        set(
            &jar,
            "wide=1; Domain=example.com",
            "https://www.example.com/",
        );

        // Both apply: the wide one covers the whole site, the deep one adds
        // to it below /account.
        assert_eq!(
            sent_sorted(&jar, "https://example.com/account/orders"),
            ["deep=1", "wide=1"]
        );
        assert_eq!(sent(&jar, "https://example.com/"), "wide=1");
        // A subdomain gets the cookie its parent set for the whole domain.
        assert_eq!(sent(&jar, "https://www.example.com/"), "wide=1");
    }

    #[test]
    fn a_cookie_survives_being_written_and_read_back() {
        let dir = TempDir::new("roundtrip");
        let jar = jar_in(&dir.0);
        set(
            &jar,
            "session=abc; Max-Age=3600; Path=/",
            "https://example.com/login",
        );
        jar.save_if_changed();

        let reopened = jar_in(&dir.0);
        assert_eq!(
            sent(&reopened, "https://example.com/account"),
            "session=abc"
        );
    }

    #[test]
    fn a_session_cookie_dies_with_the_browser() {
        let dir = TempDir::new("session");
        let jar = jar_in(&dir.0);
        // No Expires and no Max-Age: the site asked for it to last as long as
        // the browser is open, and no longer.
        set(&jar, "temp=1", "https://example.com/");
        set(&jar, "kept=1; Max-Age=3600", "https://example.com/");
        assert_eq!(
            sent_sorted(&jar, "https://example.com/"),
            ["kept=1", "temp=1"]
        );

        jar.save_if_changed();
        let reopened = jar_in(&dir.0);
        assert_eq!(sent(&reopened, "https://example.com/"), "kept=1");
    }

    #[test]
    fn an_expired_cookie_is_not_read_back() {
        let dir = TempDir::new("expired");
        // Written by hand rather than by waiting: what is being checked is that
        // a past expiry is dropped on the way in, not that time passes.
        std::fs::write(
            dir.0.join(FILE_NAME),
            r#"[
              {"raw_cookie": "stale=1; Path=/; Max-Age=3600",
               "path": ["/", true],
               "domain": {"HostOnly": "example.com"},
               "expires": {"AtUtc": "2020-01-01T00:00:00Z"}},
              {"raw_cookie": "fresh=1; Path=/; Max-Age=3600",
               "path": ["/", true],
               "domain": {"HostOnly": "example.com"},
               "expires": {"AtUtc": "2999-01-01T00:00:00Z"}}
            ]"#,
        )
        .expect("a jar with one stale cookie");

        let jar = jar_in(&dir.0);
        assert_eq!(sent(&jar, "https://example.com/"), "fresh=1");
    }

    #[test]
    fn the_jar_can_say_which_sites_it_holds_cookies_for() {
        let jar = CookieJar::default();
        set(&jar, "a=1", "https://example.com/");
        set(&jar, "b=2", "https://example.com/");
        set(&jar, "c=3", "https://other.test/");

        assert_eq!(
            jar.sites(),
            vec![
                ("example.com".to_string(), 2),
                ("other.test".to_string(), 1)
            ]
        );
    }

    #[test]
    fn clearing_the_jar_empties_the_file_too() {
        let dir = TempDir::new("clear");
        let jar = jar_in(&dir.0);
        set(&jar, "session=abc; Max-Age=3600", "https://example.com/");
        jar.save_if_changed();
        assert!(dir.0.join(FILE_NAME).exists());

        jar.clear();
        assert!(jar.is_empty());
        assert_eq!(sent(&jar, "https://example.com/"), "");

        // And it stays gone: the next start does not sign the reader back in.
        let reopened = jar_in(&dir.0);
        assert_eq!(sent(&reopened, "https://example.com/"), "");
    }

    #[test]
    fn saving_an_unchanged_jar_does_not_touch_the_file() {
        let dir = TempDir::new("unchanged");
        let jar = jar_in(&dir.0);
        set(&jar, "session=abc; Max-Age=3600", "https://example.com/");
        jar.save_if_changed();

        // A save with nothing new is not merely harmless, it does not happen:
        // page loads call this and most of them set no cookie.
        std::fs::write(dir.0.join(FILE_NAME), "sentinel").expect("a marker");
        jar.save_if_changed();
        assert_eq!(
            std::fs::read_to_string(dir.0.join(FILE_NAME)).unwrap(),
            "sentinel"
        );
    }

    #[test]
    fn a_corrupt_file_gives_an_empty_jar_rather_than_a_failure() {
        let dir = TempDir::new("corrupt");
        std::fs::write(dir.0.join(FILE_NAME), "{ not json at all").expect("a broken jar");

        let jar = jar_in(&dir.0);
        assert!(jar.is_empty());
        // And it is usable: the reader signs in again, and that is saved.
        set(&jar, "session=abc; Max-Age=3600", "https://example.com/");
        assert_eq!(sent(&jar, "https://example.com/"), "session=abc");
    }
}
