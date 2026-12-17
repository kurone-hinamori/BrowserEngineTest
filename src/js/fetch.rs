//! `fetch()`, as a page sees it.
//!
//! `fetch()` is the same division of labour [`super::xhr`] makes, with a
//! promise instead of event handlers: the call itself only queues the
//! request and returns a promise that is still pending; the window thread
//! hands the request to the HTTP client on the tokio runtime, and the
//! answer comes back on the frame clock, resolving or rejecting the
//! promise then — never in the middle of a script that is already running.
//!
//! Every hop rides the jar-less [`crate::network::jarless_client_for`], and
//! the cookie jar is handled by hand instead: a credentialed hop's `Cookie`
//! header is taken from the jar, and a `Set-Cookie` on an answer is saved
//! into the jar only after that hop's share check passed. A client that
//! carries the jar would save every answer's cookies during the request
//! itself — including from an answer this request must refuse — which is how
//! a CORS-refused response used to reach the jar. Redirects are walked one
//! hop at a time here rather than by the HTTP client, so that every hop
//! passes the same scope checks the document's own request did. Nothing here
//! is a way around a site: the URL scoping rules are the same ones the rest
//! of the network layer applies.

use std::cell::RefCell;
use std::time::Duration;

use boa_engine::{
    Context, JsError, JsNativeError, JsResult, JsValue, NativeFunction, js_string,
    builtins::promise::ResolvingFunctions,
    object::{ObjectInitializer, builtins::JsPromise},
    property::Attribute,
};

use crate::network::security::{
    Csp, Origin, ResourceKind, SubresourceDecision, check_subresource, cors_allows,
    cors_allows_anonymous, same_origin,
};
use crate::network::MAX_REDIRECTS;

/// How long one request may take before it is failed, the same patience
/// [`super::xhr`] gives a request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

pub type FetchId = u32;

/// The `credentials` init value: whether the request carries the cookie
/// jar, and whether an answer that changes the jar is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Credentials {
    /// No cookies go out with the request, and none of an answer's come
    /// back into the jar.
    Omit,
    /// The jar goes with same-origin requests only (the default).
    #[default]
    SameOrigin,
    /// The jar goes with every request, cross-origin answers included.
    Include,
}

/// The `mode` init value: how an answer's readability is gated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FetchMode {
    /// Only a same-origin answer comes back readable.
    SameOrigin,
    /// The CORS gate decides, as it does for XHR (the default).
    #[default]
    Cors,
    /// A cross-origin answer comes back **opaque**, as a browser's does:
    /// status 0, no headers, no body, no URL. The request goes out whatever
    /// the answer's origin says; the page learns nothing from it. A
    /// same-origin answer is an ordinary readable response — the mode only
    /// hides answers from other origins.
    NoCors,
}

/// One fetch a page has asked for, waiting for the window thread.
#[derive(Debug, Clone)]
pub struct PendingFetch {
    pub id: FetchId,
    /// Which document asked for this fetch. The answer is delivered only
    /// while that generation is still current, so a reply that arrives
    /// after the page was left never reaches the next document.
    pub generation: u64,
    /// The document URL the fetch was scoped against. The request runs on
    /// the tokio runtime, where the window thread's document state is not
    /// visible, so the checks a redirect hop needs travel with the request.
    pub page_url: String,
    /// The document's Content Security Policy at call time, for the same
    /// reason as [`Self::page_url`].
    pub csp: Option<Csp>,
    pub method: String,
    /// The absolute URL, resolved and security-checked at call time.
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// Whether the request carries the cookie jar, and an answer that
    /// changes the jar is saved.
    pub credentials: Credentials,
    /// How the answer's readability is gated.
    pub mode: FetchMode,
}

/// What came back, delivered to the page on the frame clock.
#[derive(Debug, Clone)]
pub struct FetchResult {
    pub id: FetchId,
    /// The generation of the document that asked for the fetch; delivery
    /// drops an answer whose generation is no longer current.
    pub generation: u64,
    /// Whether the response's status is a success (200–299). An HTTP
    /// error status still arrives as a response: fetch resolves its
    /// promise with it, `ok` is false, and only a network failure
    /// rejects.
    pub ok: bool,
    pub status: u16,
    /// The response headers, pre-joined as `Name: value\r\n` per line.
    pub headers: String,
    pub text: String,
    /// The URL the answer finally came from, after redirects.
    pub url: String,
    /// Set when no response arrived at all. Delivery rejects the promise
    /// with this reason instead of resolving it with a Response.
    pub error: Option<String>,
}

/// What a settled Response holds, so `text()`, `json()` and the headers
/// can answer after the promise has resolved. The status, ok and url
/// travel on the Response object itself; only the body and headers are
/// kept aside, because only they are read after the fact.
#[derive(Clone)]
struct ResponseData {
    headers: String,
    text: String,
}

thread_local! {
    /// Fetches a script asked for, which only the window thread can start.
    static PENDING: RefCell<Vec<PendingFetch>> = const { RefCell::new(Vec::new()) };
    /// The id the next fetch will get.
    static NEXT_ID: RefCell<FetchId> = const { RefCell::new(1) };
    /// Settled responses, so a Response object's methods can answer later.
    static RESPONSES: RefCell<Vec<(FetchId, ResponseData)>> = RefCell::new(Vec::new());
    /// The promises a script is waiting on, so an answer can settle the
    /// right one.
    static HANDLES: RefCell<Vec<(FetchId, JsPromise, ResolvingFunctions)>> =
        RefCell::new(Vec::new());
    /// The document URL, for resolving relative URLs and scoping the request.
    static PAGE_URL: RefCell<String> = const { RefCell::new(String::new()) };
    /// The document's Content Security Policy, so a request is checked
    /// against `connect-src` before it is sent.
    static PAGE_CSP: RefCell<Option<Csp>> = const { RefCell::new(None) };
    /// Which document the fetches in this thread belong to. [`reset`]
    /// bumps it, so an answer taken out of the previous document's
    /// tables — a request already handed to the tokio runtime — can be
    /// told apart from the new document's.
    static GENERATION: RefCell<u64> = const { RefCell::new(0) };
}

/// Tell the bindings which document is running.
pub fn set_page_url(url: &str) {
    PAGE_URL.with(|page| *page.borrow_mut() = url.to_string());
}

/// Tell the bindings the document's Content Security Policy.
pub fn set_page_csp(csp: Option<&Csp>) {
    PAGE_CSP.with(|page| *page.borrow_mut() = csp.cloned());
}

/// Which document the pending fetches belong to.
pub fn current_generation() -> u64 {
    GENERATION.with(|generation| *generation.borrow())
}

/// Move the generation aside for another document's construction and return
/// the value it had, so the caller can restore it afterwards with
/// [`set_generation`].
///
/// Embedded documents are built while the window thread is still running the
/// parent's frame loop: fetches their inline scripts send must belong to the
/// frame's own generation, not the parent's, or the answer would be delivered
/// as if the parent had asked for it.
pub fn advance_generation() -> u64 {
    GENERATION.with(|generation| {
        let previous = *generation.borrow();
        *generation.borrow_mut() += 1;
        previous
    })
}

/// Put the generation back after [`advance_generation`].
pub fn set_generation(generation: u64) {
    GENERATION.with(|current| *current.borrow_mut() = generation);
}

/// Take the fetches a script has asked for.
pub fn take_pending() -> Vec<PendingFetch> {
    PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// Forget every fetch, as leaving a page does.
///
/// The generation goes up, so answers that were already on their way
/// are dropped on delivery instead of settling the next document's
/// promises. The id counter is deliberately not reset: ids keep climbing,
/// so a stale handle from the old document cannot collide with the new
/// document's first fetch.
///
/// The document's URL and policy go with it: the next document's inline
/// scripts run inside `Page::new`, before anything has stamped the new
/// values, and a fetch they send must be scoped to the new document —
/// not resolved or checked against the outgoing one.
pub fn reset() {
    PENDING.with(|pending| pending.borrow_mut().clear());
    RESPONSES.with(|responses| responses.borrow_mut().clear());
    HANDLES.with(|handles| handles.borrow_mut().clear());
    PAGE_URL.with(|page| page.borrow_mut().clear());
    PAGE_CSP.with(|page| *page.borrow_mut() = None);
    GENERATION.with(|generation| *generation.borrow_mut() += 1);
}

fn is_absolute(url: &str) -> bool {
    url.starts_with("http://")
        || url.starts_with("https://")
        || url.starts_with("data:")
        || url.starts_with(crate::network::INTERNAL_SCHEME)
}

/// Whether a header belongs to the browser, not to the page's script.
///
/// The Fetch standard's forbidden header names: a script may not set them
/// on a request the browser makes, so they are ignored here instead of
/// being sent. `Sec-*` covers the whole security-header family.
fn is_forbidden_header(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    matches!(
        lowered.as_str(),
        "cookie" | "user-agent" | "host" | "origin" | "referer"
    ) || lowered.starts_with("sec-")
}

/// Whether this document may fetch this URL, and what URL to fetch instead.
///
/// The same rules the rest of the network layer applies, in one place: the
/// page's CSP (`connect-src`), mixed content, and the refusal of internal
/// pages and non-HTTP schemes. A page with no policy of its own — a test
/// harness, for instance — gets the empty default, which allows everything.
fn scope_url(page_url: &str, requested: &str) -> Result<String, String> {
    if !is_absolute(requested) && page_url.is_empty() {
        return Err("SyntaxError: a relative URL needs a document to resolve against".to_string());
    }
    let resolved = crate::network::resolve_url(page_url, requested);
    let csp = PAGE_CSP.with(|page| page.borrow().clone().unwrap_or_default());
    check_url(page_url, &csp, requested, &resolved)
}

/// Every rule a URL a fetch may reach has to pass.
///
/// Run against the URL the page asked for, and against every hop of a
/// redirect: fetch does not let the HTTP client follow redirects on its
/// own, because a hop the page never asked for must not pass unexamined.
fn check_url(
    page_url: &str,
    csp: &Csp,
    requested: &str,
    resolved: &str,
) -> Result<String, String> {
    if resolved.starts_with(crate::network::INTERNAL_SCHEME) {
        return Err(format!(
            "SecurityError: {} is not a URL this document may fetch",
            requested
        ));
    }
    // Only http and https cross the network from here; `data:` and anything
    // else is refused rather than given to the HTTP client.
    if crate::network::security::Origin::parse(resolved).is_none() {
        return Err(format!(
            "SecurityError: {} is not a URL this document may fetch",
            requested
        ));
    }

    match check_subresource(page_url, csp, resolved, ResourceKind::Fetch) {
        SubresourceDecision::Load(url) => Ok(url),
        SubresourceDecision::Block(reason) => Err(format!(
            "SecurityError: {} was blocked: {}",
            requested, reason
        )),
    }
}

/// Whether a hop of this request goes out without the cookie jar.
///
/// The same question in three places: whether the hop's `Cookie` header is
/// sent, which CORS rule the answer is judged by, and whether the answer's
/// `Set-Cookie` is saved. `omit` never carries the jar. A tainted request
/// (one whose redirect chain left the page's origin and came back, or left
/// to another origin entirely) goes out anonymously from then on, whatever
/// its credentials mode says — the spec sends a tainted request without
/// credentials. The default `same-origin` mode carries the jar only while
/// the hop is same-origin as the page; `include` carries it until taint. A
/// hop that went out without credentials may be satisfied by a `*` answer;
/// a hop that carried the jar must be named exactly.
fn hop_anonymous(credentials: Credentials, tainted: bool, page_url: &str, url: &str) -> bool {
    match credentials {
        Credentials::Omit => true,
        Credentials::Include => tainted,
        Credentials::SameOrigin => tainted || !same_origin(page_url, url),
    }
}

/// Put `fetch` on the window.
pub fn install(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    let fetch_fn = JsValue::from(
        NativeFunction::from_fn_ptr(|_this, args, ctx| fetch_native(args, ctx))
            .to_js_function(&realm),
    );
    context.register_global_property(
        js_string!("fetch"),
        fetch_fn.clone(),
        Attribute::all(),
    )?;
    crate::js::dom::set_window_property(context, "fetch", fetch_fn);
    Ok(())
}

/// The `fetch()` call itself.
///
/// A non-string or missing argument is the one synchronous error: a
/// `TypeError` thrown at the call, as in a browser. Everything the request
/// can run into afterwards — a URL this document may not reach, a policy
/// refusal — is a rejection of the promise it returns, delivered on the
/// frame clock like any network answer.
fn fetch_native(args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let Some(input) = args.first() else {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "TypeError: failed to execute 'fetch' on 'Window': 1 argument required, but only 0 present"
        ))));
    };
    let Some(url) = input.as_string() else {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "TypeError: Failed to execute 'fetch' on 'Window': parameter 1 is not of type 'USVString'"
        ))));
    };
    let requested = url.to_std_string_escaped();

    // The init dictionary, read defensively: a missing or wrong-typed field
    // is ignored rather than thrown, as the Web IDL bindings do.
    let mut method = String::new();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut body: Option<String> = None;
    let mut credentials = Credentials::default();
    let mut mode = FetchMode::default();
    if let Some(init) = args.get(1)
        && let Some(init) = init.as_object()
    {
        if let Ok(value) = init.get(js_string!("method"), ctx)
            && let Some(value) = value.as_string()
        {
            method = value.to_std_string_escaped();
        }
        if let Ok(value) = init.get(js_string!("headers"), ctx) {
            headers = parse_headers(&value, ctx)?;
        }
        if let Ok(value) = init.get(js_string!("body"), ctx)
            && !value.is_undefined()
            && !value.is_null()
            && let Some(value) = value.as_string()
        {
            body = Some(value.to_std_string_escaped());
        }
        if let Ok(value) = init.get(js_string!("credentials"), ctx)
            && let Some(value) = value.as_string()
        {
            match value.to_std_string_escaped().as_str() {
                "omit" => credentials = Credentials::Omit,
                "same-origin" => credentials = Credentials::SameOrigin,
                "include" => credentials = Credentials::Include,
                _ => {
                    let error = JsValue::from(
                        JsNativeError::syntax()
                            .with_message("not a valid credentials value")
                            .to_opaque(ctx),
                    );
                    let (promise, resolvers) = JsPromise::new_pending(ctx);
                    let _ = resolvers.reject.call(&JsValue::undefined(), &[error], ctx);
                    return Ok(JsValue::from(promise));
                }
            }
        }
        if let Ok(value) = init.get(js_string!("mode"), ctx)
            && let Some(value) = value.as_string()
        {
            match value.to_std_string_escaped().as_str() {
                "same-origin" => mode = FetchMode::SameOrigin,
                "cors" => mode = FetchMode::Cors,
                "no-cors" => mode = FetchMode::NoCors,
                _ => {
                    let error = JsValue::from(
                        JsNativeError::syntax()
                            .with_message("not a valid mode value")
                            .to_opaque(ctx),
                    );
                    let (promise, resolvers) = JsPromise::new_pending(ctx);
                    let _ = resolvers.reject.call(&JsValue::undefined(), &[error], ctx);
                    return Ok(JsValue::from(promise));
                }
            }
        }
    }

    // A `same-origin` mode request to another origin is refused before it
    // is queued: the request may not go out at all. The answer would be
    // refused at the CORS gate anyway, but asking the network for an answer
    // that can never be read is not what the mode is for. The promise comes
    // back already rejected, the way the invalid method below does. A page
    // with no document URL skips the check — there is no origin to compare
    // against — and the gate on the answer still refuses it.
    if mode == FetchMode::SameOrigin {
        let page_url = PAGE_URL.with(|page| page.borrow().clone());
        if !page_url.is_empty() {
            let resolved = crate::network::resolve_url(&page_url, &requested);
            if !crate::network::security::same_origin(&page_url, &resolved) {
                let (promise, resolvers) = JsPromise::new_pending(ctx);
                let error = JsValue::from(
                    JsNativeError::typ()
                        .with_message(format!(
                            "a same-origin mode request to another origin is refused: {requested}"
                        ))
                        .to_opaque(ctx),
                );
                let _ = resolvers.reject.call(&JsValue::undefined(), &[error], ctx);
                return Ok(JsValue::from(promise));
            }
        }
    }

    let method = {
        let trimmed = method.trim().to_ascii_uppercase();
        if trimmed.is_empty() {
            "GET".to_string()
        } else if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
            // The promise rejects rather than the call throwing: the error
            // is about the request, not the call. There is nothing to wait
            // for, so the promise comes back already rejected.
            let (promise, resolvers) = JsPromise::new_pending(ctx);
            let error = JsValue::from(
                JsNativeError::syntax()
                    .with_message("not a valid HTTP method")
                    .to_opaque(ctx),
            );
            let _ = resolvers.reject.call(&JsValue::undefined(), &[error], ctx);
            return Ok(JsValue::from(promise));
        } else {
            trimmed
        }
    };

    let page_url = PAGE_URL.with(|page| page.borrow().clone());
    let scoped = match scope_url(&page_url, &requested) {
        Ok(url) => url,
        Err(_message) => {
            // A refused URL is a rejection, not a throw: the call still
            // returns a promise, and the rejection arrives on the frame
            // clock so a script sees `'pending'` until then.
            let id = next_id();
            let generation = current_generation();
            let (promise, resolvers) = JsPromise::new_pending(ctx);
            HANDLES.with(|handles| {
                handles.borrow_mut().push((id, promise.clone(), resolvers));
            });
            PENDING.with(|pending| {
                pending.borrow_mut().push(PendingFetch {
                    id,
                    generation,
                    method,
                    url: requested.clone(),
                    headers,
                    body,
                    page_url,
                    csp: PAGE_CSP.with(|page| page.borrow().clone()),
                    credentials,
                    mode,
                });
            });
            // The request will fail scoping on the runtime; deliver the
            // rejection through the same path a network answer takes.
            return Ok(JsValue::from(promise));
        }
    };

    let id = next_id();
    let generation = current_generation();
    let (promise, resolvers) = JsPromise::new_pending(ctx);
    HANDLES.with(|handles| {
        handles.borrow_mut().push((id, promise.clone(), resolvers));
    });
    PENDING.with(|pending| {
        pending.borrow_mut().push(PendingFetch {
            id,
            generation,
            method,
            url: scoped,
            headers,
            body,
            page_url,
            csp: PAGE_CSP.with(|page| page.borrow().clone()),
            credentials,
            mode,
        });
    });
    Ok(JsValue::from(promise))
}

/// The id the next fetch will get.
///
/// The counter is deliberately not reset when a page leaves, so a stale
/// handle from the old document can never collide with the new document's
/// first fetch.
fn next_id() -> FetchId {
    NEXT_ID.with(|next| {
        let mut next = next.borrow_mut();
        let id = *next;
        *next += 1;
        id
    })
}

/// Read a request's `headers` init member, in either of its two forms.
///
/// A string is split on lines and each `Name: value` pair on the first
/// colon, as the Fetch standard's `Headers` init does; an object is read
/// property by property. Forbidden names are dropped the same way
/// [`super::xhr`] drops them in `setRequestHeader`: the browser's own
/// headers are not the page's to set, and the attempt is ignored rather
/// than thrown.
fn parse_headers(value: &JsValue, ctx: &mut Context) -> JsResult<Vec<(String, String)>> {
    let mut headers: Vec<(String, String)> = Vec::new();

    let mut push_pair = |name: String, raw: String| {
        if is_forbidden_header(&name) {
            log::debug!(
                "ignored a script's attempt to set the forbidden header {name:?}"
            );
            return;
        }
        headers.push((name, raw));
    };

    if let Some(text) = value.as_string() {
        let text = text.to_std_string_escaped();
        for line in text.split('\n') {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((name, raw)) = line.split_once(':') else {
                log::debug!("ignored a malformed header line in a fetch's headers");
                continue;
            };
            let name = name.trim().to_string();
            let raw = raw.trim().to_string();
            if name.is_empty() {
                continue;
            }
            push_pair(name, raw);
        }
        return Ok(headers);
    }

    if let Some(object) = value.as_object() {
        let keys = object.own_property_keys(ctx)?;
        for key in keys {
            let Some(name) = JsValue::from(&key).as_string().map(|s| s.to_std_string_escaped())
            else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let Ok(entry) = object.get(key, ctx) else {
                continue;
            };
            let raw = match entry.as_string() {
                Some(text) => text.to_std_string_escaped(),
                None => entry.display().to_string(),
            };
            push_pair(name, raw);
        }
    }

    Ok(headers)
}

/// Hand one answer to the promise waiting for it, on the frame clock.
///
/// An answer whose generation is no longer current is dropped: the document
/// that asked for it is gone, and its promises belong to nobody now. A
/// network failure rejects; anything else — including an HTTP error status —
/// resolves with a Response.
pub fn deliver(context: &mut Context, result: &FetchResult) {
    let generation = current_generation();
    if result.generation != generation {
        log::debug!(
            "dropped a fetch answer from generation {} (current {})",
            result.generation,
            generation
        );
        return;
    }

    // Find the promise this answer settles, and take it out of the table:
    // a promise is settled once, and a second answer for the same id —
    // however it got here — finds nobody waiting.
    let handle = HANDLES.with(|handles| {
        let mut handles = handles.borrow_mut();
        let position = handles.iter().position(|(id, ..)| *id == result.id);
        position.map(|index| handles.remove(index))
    });
    let Some((_id, _promise, resolvers)) = handle else {
        return;
    };

    if let Some(reason) = &result.error {
        log::warn!("fetch failed: {reason}");
        let error = JsValue::from(
            JsNativeError::typ()
                .with_message(reason.clone())
                .to_opaque(context),
        );
        let _ = resolvers.reject.call(&JsValue::undefined(), &[error], context);
    } else {
        RESPONSES.with(|responses| {
            responses.borrow_mut().push((
                result.id,
                ResponseData {
                    headers: result.headers.clone(),
                    text: result.text.clone(),
                },
            ))
        });
        let response = response_object(context, result);
        let _ = resolvers.resolve.call(&JsValue::undefined(), &[response], context);
    }

    // Settling a promise queues the jobs its reactions are; run them now so
    // a script sees them on this frame rather than the next.
    context.run_jobs();
}

/// Build the Response object a settled fetch resolves with.
///
/// The body is kept aside in [`RESPONSES`] under the fetch's id, so
/// `text()`, `json()` and `headers` can answer after the promise has
/// settled. The id travels on the object itself: native functions cannot
/// capture, so they read it back off `this`.
fn response_object(context: &mut Context, result: &FetchResult) -> JsValue {
    let id = result.id;
    let headers = JsValue::from(
        ObjectInitializer::new(context)
            .property(
                js_string!("__fetch_id"),
                JsValue::new(id as f64),
                Attribute::READONLY,
            )
            .function(
                NativeFunction::from_fn_ptr(headers_get),
                js_string!("get"),
                1,
            )
            .build(),
    );
    JsValue::from(
        ObjectInitializer::new(context)
            .property(
                js_string!("__fetch_id"),
                JsValue::new(id as f64),
                Attribute::READONLY,
            )
            .property(
                js_string!("status"),
                JsValue::new(result.status as f64),
                Attribute::READONLY,
            )
            .property(
                js_string!("ok"),
                JsValue::from(result.ok),
                Attribute::READONLY,
            )
            .property(
                js_string!("url"),
                js_string!(result.url.clone()),
                Attribute::READONLY,
            )
            .property(js_string!("headers"), headers, Attribute::READONLY)
            .function(
                NativeFunction::from_fn_ptr(response_text),
                js_string!("text"),
                0,
            )
            .function(
                NativeFunction::from_fn_ptr(response_json),
                js_string!("json"),
                0,
            )
            .build(),
    )
}

/// The fetch id a Response-side object carries, or None if it carries none.
fn fetch_id_of(this: &JsValue, ctx: &mut Context) -> Option<FetchId> {
    this.as_object()?
        .get(js_string!("__fetch_id"), ctx)
        .ok()?
        .as_number()
        .map(|number| number as FetchId)
}

/// The body a settled Response holds, by fetch id.
fn stored_text(id: FetchId) -> Option<String> {
    RESPONSES.with(|responses| {
        responses
            .borrow()
            .iter()
            .find(|(stored, _)| *stored == id)
            .map(|(_, data)| data.text.clone())
    })
}

/// `response.text()`: the body as text, empty if the body never arrived.
fn response_text(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let text = fetch_id_of(this, ctx).and_then(stored_text).unwrap_or_default();
    Ok(JsValue::from(js_string!(text)))
}

/// `response.json()`: the body parsed as JSON.
///
/// The platform's own `JSON.parse` does the parsing, so a malformed body
/// throws the same SyntaxError a browser's would.
fn response_json(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let Some(id) = fetch_id_of(this, ctx) else {
        return Err(JsError::from_opaque(JsValue::from(
            JsNativeError::typ()
                .with_message("this response is gone")
                .to_opaque(ctx),
        )));
    };
    let Some(text) = stored_text(id) else {
        return Err(JsError::from_opaque(JsValue::from(
            JsNativeError::typ()
                .with_message("this response is gone")
                .to_opaque(ctx),
        )));
    };
    let json = ctx.global_object().get(js_string!("JSON"), ctx)?;
    let parse_value = json
        .as_object()
        .and_then(|object| object.get(js_string!("parse"), ctx).ok());
    let Some(parse_value) = parse_value else {
        return Err(JsError::from_opaque(JsValue::from(
            JsNativeError::error()
                .with_message("JSON.parse is not available")
                .to_opaque(ctx),
        )));
    };
    let Some(parse) = parse_value.as_callable() else {
        return Err(JsError::from_opaque(JsValue::from(
            JsNativeError::error()
                .with_message("JSON.parse is not available")
                .to_opaque(ctx),
        )));
    };
    parse.call(&JsValue::undefined(), &[JsValue::from(js_string!(text))], ctx)
}

/// `response.headers.get(name)`: the first header line with that name,
/// compared without regard to case, or null.
fn headers_get(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let Some(name) = args
        .first()
        .and_then(|value| value.as_string())
        .map(|name| name.to_std_string_escaped())
    else {
        return Ok(JsValue::null());
    };
    let Some(id) = fetch_id_of(this, ctx) else {
        return Ok(JsValue::null());
    };
    let headers = RESPONSES.with(|responses| {
        responses
            .borrow()
            .iter()
            .find(|(stored, _)| *stored == id)
            .map(|(_, data)| data.headers.clone())
            .unwrap_or_default()
    });
    let wanted = name.to_ascii_lowercase();
    for line in headers.lines() {
        if let Some((header, value)) = line.split_once(':')
            && header.trim().eq_ignore_ascii_case(&wanted)
        {
            return Ok(JsValue::from(js_string!(value.trim().to_string())));
        }
    }
    Ok(JsValue::null())
}

/// Send one request on the tokio runtime and report what came back.
///
/// Runs on the runtime, never on the window thread: the answer reaches the
/// page through the channel the window thread drains on its frame clock.
/// The cookie jar is touched inside [`fetch_with_scopes`], hop by hop, and
/// only where a hop's share check passed.
pub async fn perform(request: PendingFetch, tx: std::sync::mpsc::Sender<FetchResult>) {
    let result = fetch_with_scopes(request).await;
    let _ = tx.send(result);
}

/// The fetch itself: every hop scoped, the answer gated by CORS.
///
/// The first URL is scoped again here rather than trusted from the window
/// thread: a URL the page may not reach is queued as asked, so its
/// rejection travels the same path as a network answer. Re-scoping an
/// already-scoped URL changes nothing — resolution leaves absolute URLs
/// alone, and the checks pass a second time.
///
/// Redirects are walked here rather than by the HTTP client, because a hop
/// the page never asked for must not pass unexamined: each one goes through
/// the same checks the document's own request did.
async fn fetch_with_scopes(request: PendingFetch) -> FetchResult {
    let id = request.id;
    let generation = request.generation;
    let credentials = request.credentials;
    let mode = request.mode;
    let default_csp = Csp::default();
    let csp = request.csp.as_ref().unwrap_or(&default_csp);
    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .unwrap_or(reqwest::Method::GET);

    let mut url = match check_url(
        &request.page_url,
        csp,
        &request.url,
        &crate::network::resolve_url(&request.page_url, &request.url),
    ) {
        Ok(url) => url,
        Err(message) => return network_error(id, generation, &message),
    };
    let mut hops = 0usize;
    // The fetch spec's taint flag: it starts `same-origin` and turns
    // `same-site` at the first redirect hop that is neither same-origin
    // with the previous URL nor same-origin with the request's origin —
    // page A → cross-origin B → back to A is tainted, and so is A → B →
    // B's cousin: that hop lands on an origin that is neither the
    // previous hop's nor the page's. A tainted hop goes out anonymously,
    // and its answer can only pass the `*` rule or name the serialized
    // origin `null`.
    let mut tainted = false;
    let response = loop {
        // Every hop rides the jar-less client: a client that carries the
        // jar saves every `Set-Cookie` during the request itself,
        // including from an answer this request must refuse. The jar is
        // handled by hand instead — a credentialed hop's `Cookie` header
        // is taken from it here, and an answer's `Set-Cookie` is saved
        // below only once that hop's share check passed.
        let hop_anonymous = hop_anonymous(credentials, tainted, &request.page_url, &url);
        let client = crate::network::jarless_client_for(&url);
        let mut builder = client.request(method.clone(), &url).timeout(REQUEST_TIMEOUT);
        // A cross-origin request names the page's origin, as a browser's
        // does. An opaque origin (a `null` page) sends nothing. A tainted
        // hop sends `Origin: null` whatever its URL: the spec treats a
        // tainted request's origin as opaque from the taint on, so a hop
        // that came back to the page's own origin still names nothing the
        // page could be read as.
        if tainted {
            builder = builder.header(reqwest::header::ORIGIN, "null");
        } else if !same_origin(&request.page_url, &url) {
            if let Some(origin) = Origin::parse(&request.page_url) {
                builder = builder.header(reqwest::header::ORIGIN, origin.serialize());
            }
        }
        if !hop_anonymous {
            // What the jar holds for this URL, or nothing: domain, path,
            // `Secure` and expiry are the jar's own rules to apply.
            if let Some(header) = crate::network::cookie_header(&url) {
                builder = builder.header(reqwest::header::COOKIE, header);
            }
        }
        for (name, value) in &request.headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                builder = builder.header(name, value);
            }
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }

        match builder.send().await {
            Ok(response) => {
                // The share check runs on every answer, the redirect hops
                // included: a hop's answer is as unshared as a final one.
                // `no-cors` skips the check — the request goes out
                // whatever the answer's origin says; below, its answer
                // comes back opaque when it is cross-origin or the request
                // is tainted, readable when it is neither.
                let allow_origin = response
                    .headers()
                    .get("access-control-allow-origin")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                if hop_allowed(
                    mode,
                    hop_anonymous,
                    tainted,
                    &request.page_url,
                    &url,
                    allow_origin.as_deref(),
                ) {
                    save_hop_cookies(&response, &url, hop_anonymous);
                } else {
                    return network_error(
                        id,
                        generation,
                        &format!("the answer from {url} was not shared with this origin"),
                    );
                }
                match redirect_target(&response) {
                    Some(location) => {
                        hops += 1;
                        if hops > MAX_REDIRECTS {
                            return network_error(
                                id,
                                generation,
                                &format!("{url} redirected more than {MAX_REDIRECTS} times"),
                            );
                        }
                        let resolved = crate::network::resolve_url(&url, &location);
                        match check_url(&request.page_url, csp, &location, &resolved) {
                            Ok(next) => {
                                // `same-origin` mode does not send a hop to
                                // another origin: the mode exists to keep the
                                // request inside the page's own origin, and
                                // the hop's answer could not be read under it
                                // anyway — the share check refuses it. The
                                // same refusal the first URL gets before it is
                                // queued, at every hop. A page with no document
                                // URL has no origin to compare against — the
                                // share check on the answer still refuses it.
                                if mode == FetchMode::SameOrigin
                                    && !request.page_url.is_empty()
                                    && !same_origin(&request.page_url, &next)
                                {
                                    return network_error(
                                        id,
                                        generation,
                                        &format!(
                                            "a same-origin mode request to another origin is refused: {next}"
                                        ),
                                    );
                                }
                                // The taint rule, checked against the
                                // previous URL (the spec's `lastURL`), not
                                // against the page: the first URL only sets
                                // the baseline, and every hop after it is
                                // compared with the hop before it and with
                                // the page's origin.
                                if !same_origin(&next, &url)
                                    && !same_origin(&request.page_url, &url)
                                {
                                    tainted = true;
                                }
                                url = next;
                            }
                            Err(message) => return network_error(id, generation, &message),
                        }
                    }
                    None => break response,
                }
            }
            Err(error) => {
                return network_error(id, generation, &format!("{url} failed: {error}"));
            }
        }
    };

    // The share check ran on this answer inside the hop loop, like every
    // other hop's. What is left is the shape the page sees: a `no-cors`
    // answer comes back **opaque**, as a browser's does — status 0, no
    // headers, no body — when it is from another origin than the page's,
    // or when the request was tainted on its way here: a chain that left
    // the page's origin and came back (A → B → A) ends on a same-origin
    // URL, but the request passed through another origin, and the mode
    // hides what it learned there. An untainted same-origin `no-cors`
    // answer is an ordinary readable response.
    if mode == FetchMode::NoCors && (tainted || !same_origin(&request.page_url, &url)) {
        return opaque_result(id, generation);
    }

    // The status and headers are read only once the answer is known to be
    // readable: an opaque result never looks at the response at all.
    let status = response.status().as_u16();
    let headers = response.headers();

    // The Response's headers hide `Set-Cookie` the way XHR's do: a page
    // reads its own cookies through the jar.
    let header_text = headers
        .iter()
        .filter(|(name, _)| name.as_str() != "set-cookie")
        .filter_map(|(name, value)| {
            Some(format!("{}: {}\r\n", name.as_str(), value.to_str().ok()?))
        })
        .collect::<String>();
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    match response.bytes().await {
        Ok(bytes) => {
            let (text, _encoding) =
                crate::network::decode_body(&bytes, content_type.as_deref());
            FetchResult {
                id,
                generation,
                ok: (200..=299).contains(&status),
                status,
                headers: header_text,
                text,
                url,
                error: None,
            }
        }
        Err(error) => {
            log::warn!("reading the fetch body failed: {error}");
            FetchResult {
                id,
                generation,
                ok: (200..=299).contains(&status),
                status,
                headers: header_text,
                text: String::new(),
                url,
                error: None,
            }
        }
    }
}

/// Whether one hop's answer may be read, by the request's `mode` and the
/// hop's credentials.
///
/// The share check runs on every answer the hop loop sees, the redirect
/// hops included: a hop's answer is as unshared as a final one. Which rule
/// applies is the same split the final answer used to get:
/// - `same-origin` reads only a same-origin answer.
/// - `cors` (the default) goes through the CORS gate. A hop that carried
///   the cookie jar — `include` anywhere, `same-origin` on a same-origin
///   hop — must be named exactly — `*` is refused, as in a browser. A hop
///   that went out without credentials — `omit` anywhere, every
///   cross-origin hop of a `same-origin` request, and every hop of a
///   tainted request — can be satisfied by `*`, because it carried nothing
///   to protect.
///
/// `no-cors` skips the check — the request goes out whatever the answer's
/// origin says. A cross-origin answer comes back opaque ([`opaque_result`]);
/// a same-origin one is an ordinary readable response, so the check would
/// have nothing to refuse either way.
///
/// A **tainted** hop is the exception to the same-origin shortcut: only
/// the `*` rule, or an answer naming the serialized origin `null`, can
/// pass its answer, even when the hop came back to the page's own
/// origin. The taint means the request passed through another origin on
/// its way here, and the spec's "serialize a request origin" then returns
/// the string `null` rather than the page's origin, so an answer naming
/// the page's origin exactly can never match. A same-origin answer with
/// no `Access-Control-Allow-Origin` at all is not shared with it either.
fn hop_allowed(
    mode: FetchMode,
    hop_anonymous: bool,
    tainted: bool,
    page_url: &str,
    url: &str,
    allow_origin: Option<&str>,
) -> bool {
    match mode {
        FetchMode::NoCors => true,
        FetchMode::SameOrigin => same_origin(page_url, url),
        FetchMode::Cors => {
            if tainted {
                // The spec's "serialize a request origin" returns the
                // string `null` once a redirect tainted the request, and
                // the CORS check compares that serialized origin against
                // the answer's `Access-Control-Allow-Origin`: an answer
                // naming the page's origin exactly can never match, so
                // only the `*` rule or an answer naming the serialized
                // origin `null` can pass (the spec allows `*` for a
                // request that carries no credentials, and a tainted hop
                // always goes out anonymously).
                matches!(allow_origin.map(str::trim), Some("*") | Some("null"))
            } else if hop_anonymous {
                cors_allows_anonymous(page_url, url, allow_origin)
            } else {
                cors_allows(page_url, url, allow_origin)
            }
        }
    }
}

/// Save a hop's `Set-Cookie` answers into the shared jar.
///
/// Only called once that hop's share check passed and the hop went out
/// carrying the jar (`!anonymous`): an answer a request must not read, or
/// one the request went out anonymously for, must not change the jar
/// either — that is how a CORS-refused response used to reach it. The
/// jar-less clients every hop rides save nothing themselves, so this is
/// the one place the jar is touched per hop, so a later hop's request sees
/// what an earlier hop's answer set.
fn save_hop_cookies(response: &reqwest::Response, url: &str, anonymous: bool) {
    if anonymous {
        return;
    }
    crate::network::save_cookie_header(response, url);
}

/// The opaque answer a `no-cors` fetch that is cross-origin — or that a
/// tainted redirect chain brought back to the page's own origin — resolves
/// with: status 0, no headers, no body, no URL — what a browser hands the
/// page for an answer it did not agree to share. `ok` is false, as it is in
/// a browser: an opaque answer's status is 0, and only 2xx counts as ok.
/// The request did go out; the page learns nothing from it beyond that it
/// happened.
fn opaque_result(id: FetchId, generation: u64) -> FetchResult {
    FetchResult {
        id,
        generation,
        ok: false,
        status: 0,
        headers: String::new(),
        text: String::new(),
        url: String::new(),
        error: None,
    }
}

/// Where a redirect response points, if it points anywhere.
///
/// Only the statuses the Fetch spec calls redirects count, and only with a
/// `Location` header: any other 3xx is an answer like any other status.
fn redirect_target(response: &reqwest::Response) -> Option<String> {
    let status = response.status().as_u16();
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// What the page sees when a fetch never produced a usable answer: the
/// promise rejects, with the reason a browser's network error would carry.
fn network_error(id: FetchId, generation: u64, reason: &str) -> FetchResult {
    log::warn!("fetch failed: {reason}");
    FetchResult {
        id,
        generation,
        ok: false,
        status: 0,
        headers: String::new(),
        text: String::new(),
        url: String::new(),
        error: Some(reason.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;

    fn page_at(url: &str, script: &str) -> Page {
        reset();
        set_page_url(url);
        let mut page = Page::new(
            "<html><body><div id='out'></div></body></html>",
            "",
            800.0,
            600.0,
        );
        page.page_url = url.to_string();
        page.eval_script(script);
        page
    }

    fn attribute(page: &Page, name: &str) -> Option<String> {
        page.arena
            .find_by_id("out")
            .and_then(|node| page.arena.get_attribute(node, name))
    }

    #[test]
    fn fetch_is_a_function_on_the_window() {
        let page = page_at(
            "https://example.test/",
            "document.getElementById('out').setAttribute('data-t', typeof fetch);",
        );
        assert_eq!(attribute(&page, "data-t"), Some("function".to_string()));
    }

    #[test]
    fn a_missing_or_non_string_argument_throws_at_the_call() {
        let page = page_at(
            "https://example.test/",
            "try { fetch();
             document.getElementById('out').setAttribute('data-none', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-none', 'threw'); }
             try { fetch(42);
             document.getElementById('out').setAttribute('data-number', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-number', 'threw'); }",
        );
        assert_eq!(attribute(&page, "data-none"), Some("threw".to_string()));
        assert_eq!(
            attribute(&page, "data-number"),
            Some("threw".to_string())
        );
        assert!(take_pending().is_empty());
    }

    #[test]
    fn an_invalid_method_rejects_the_promise_without_asking_the_network() {
        let page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x', {method: 'BAD METHOD'}).then(
                 function () { document.getElementById('out').setAttribute('data-r', 'resolved'); },
                 function () { document.getElementById('out').setAttribute('data-r', 'rejected'); }
             );",
        );
        // The rejection is queued the moment the call returns, so the
        // handler runs before `eval_script` finishes — no network, no
        // queued request.
        assert_eq!(attribute(&page, "data-r"), Some("rejected".to_string()));
        assert!(take_pending().is_empty());
    }

    #[test]
    fn an_invalid_credentials_value_rejects_the_promise_without_asking_the_network() {
        let page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x', {credentials: 'always'}).then(
                 function () { document.getElementById('out').setAttribute('data-r', 'resolved'); },
                 function (e) {
                     document.getElementById('out').setAttribute('data-r', 'rejected');
                     document.getElementById('out').setAttribute('data-m', e && e.message);
                 }
             );",
        );
        // Same shape as an invalid method: the call returns a promise that
        // is already rejected, and nothing is queued for the network.
        assert_eq!(attribute(&page, "data-r"), Some("rejected".to_string()));
        assert_eq!(
            attribute(&page, "data-m"),
            Some("not a valid credentials value".to_string())
        );
        assert!(take_pending().is_empty());
    }

    #[test]
    fn an_invalid_mode_value_rejects_the_promise_without_asking_the_network() {
        let page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x', {mode: 'elsewhere'}).then(
                 function () { document.getElementById('out').setAttribute('data-r', 'resolved'); },
                 function (e) {
                     document.getElementById('out').setAttribute('data-r', 'rejected');
                     document.getElementById('out').setAttribute('data-m', e && e.message);
                 }
             );",
        );
        assert_eq!(attribute(&page, "data-r"), Some("rejected".to_string()));
        assert_eq!(
            attribute(&page, "data-m"),
            Some("not a valid mode value".to_string())
        );
        assert!(take_pending().is_empty());
    }

    #[test]
    fn a_same_origin_mode_request_to_another_origin_is_refused_before_it_is_queued() {
        let page = page_at(
            "https://example.test/",
            "fetch('https://other.test/x', {mode: 'same-origin'}).then(
                 function () { document.getElementById('out').setAttribute('data-r', 'resolved'); },
                 function (e) {
                     document.getElementById('out').setAttribute('data-r', 'rejected');
                     document.getElementById('out').setAttribute('data-m', e && e.message);
                 }
             );",
        );
        // The same shape as the invalid method: the promise comes back
        // already rejected — the request never reaches the queue, so nothing
        // goes out to the network, not even to be refused at the answer.
        assert_eq!(attribute(&page, "data-r"), Some("rejected".to_string()));
        assert_eq!(
            attribute(&page, "data-m"),
            Some(
                "a same-origin mode request to another origin is refused: https://other.test/x"
                    .to_string()
            )
        );
        assert!(take_pending().is_empty());
    }

    #[test]
    fn valid_credentials_and_mode_values_reach_the_request() {
        let _page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x', {credentials: 'omit', mode: 'no-cors'});
             fetch('https://example.test/y', {credentials: 'include', mode: 'same-origin'});
             fetch('https://example.test/z');",
        );
        let pending = take_pending();
        assert_eq!(pending.len(), 3);
        assert_eq!(pending[0].credentials, Credentials::Omit);
        assert_eq!(pending[0].mode, FetchMode::NoCors);
        assert_eq!(pending[1].credentials, Credentials::Include);
        assert_eq!(pending[1].mode, FetchMode::SameOrigin);
        // The defaults stay as a browser's: `same-origin` credentials and
        // `cors` mode.
        assert_eq!(pending[2].credentials, Credentials::SameOrigin);
        assert_eq!(pending[2].mode, FetchMode::Cors);
    }

    #[test]
    fn a_relative_url_resolves_against_the_page() {
        let _page = page_at(
            "https://example.test/dir/page.html",
            "fetch('data.html');",
        );
        let pending = take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "https://example.test/dir/data.html");
        assert_eq!(pending[0].method, "GET");
    }

    #[test]
    fn a_script_cannot_set_the_headers_browsers_reserve() {
        let _page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x', {headers: {
                 'Cookie': 'secret=1',
                 'User-Agent': 'not-a-browser',
                 'Referer': 'https://elsewhere.test/',
                 'Origin': 'https://elsewhere.test',
                 'Sec-WebSocket-Key': 'whatever',
                 'X-Test': '1'
             }});
             fetch('https://example.test/y', {headers: 'X-One: 1\\nX-Two: 2'});",
        );
        // The forbidden attempts are ignored, not thrown: only the page's
        // own headers reach the request, in either init form.
        let pending = take_pending();
        assert_eq!(pending.len(), 2);
        assert_eq!(
            pending[0].headers,
            vec![("X-Test".to_string(), "1".to_string())]
        );
        assert_eq!(
            pending[1].headers,
            vec![
                ("X-One".to_string(), "1".to_string()),
                ("X-Two".to_string(), "2".to_string())
            ]
        );
    }

    #[test]
    fn a_connect_src_policy_blocks_a_fetch() {
        reset();
        set_page_url("https://example.test/");
        let mut page = Page::new(
            "<html><body><div id='out'></div></body></html>",
            "",
            800.0,
            600.0,
        );
        page.page_url = "https://example.test/".to_string();
        // The policy travels with the document: `make_active` copies it
        // into the fetch scope before any script runs.
        page.csp = Csp::parse(&["connect-src 'none'".to_string()]);
        page.eval_script(
            "fetch('https://example.test/x').then(
                 function () { document.getElementById('out').setAttribute('data-r', 'resolved'); },
                 function () { document.getElementById('out').setAttribute('data-r', 'rejected'); }
             );",
        );
        // The refusal is a rejection on the frame clock, not a throw at
        // the call: the request is queued as asked, and the runtime will
        // fail it when it re-checks the scope.
        let pending = take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "https://example.test/x");
        page.deliver_fetch_result(&FetchResult {
            id: pending[0].id,
            generation: current_generation(),
            ok: false,
            status: 0,
            headers: String::new(),
            text: String::new(),
            url: String::new(),
            error: Some("SecurityError: blocked".to_string()),
        });
        assert_eq!(attribute(&page, "data-r"), Some("rejected".to_string()));
        set_page_csp(None);
    }

    #[test]
    fn deliver_resolves_the_promise_with_a_response() {
        let mut page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x').then(function (response) {
                 document.getElementById('out').setAttribute('data-said',
                     response.status + ' ' + response.ok + ' ' +
                     response.headers.get('Content-Type'));
                 return response.text();
             }).then(function (body) {
                 document.getElementById('out').setAttribute('data-body', body);
             });",
        );
        let id = take_pending()[0].id;
        page.deliver_fetch_result(&FetchResult {
            id,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: "content-type: text/plain\r\n".to_string(),
            text: "hello".to_string(),
            url: "https://example.test/x".to_string(),
            error: None,
        });
        assert_eq!(
            attribute(&page, "data-said"),
            Some("200 true text/plain".to_string())
        );
        assert_eq!(attribute(&page, "data-body"), Some("hello".to_string()));
    }

    #[test]
    fn a_settled_response_parses_json() {
        let mut page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x').then(function (response) {
                 return response.json();
             }).then(function (data) {
                 document.getElementById('out').setAttribute('data-a', String(data.a));
             });",
        );
        let id = take_pending()[0].id;
        page.deliver_fetch_result(&FetchResult {
            id,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: "content-type: application/json\r\n".to_string(),
            text: "{\"a\": 1}".to_string(),
            url: "https://example.test/x".to_string(),
            error: None,
        });
        assert_eq!(attribute(&page, "data-a"), Some("1".to_string()));
    }

    #[test]
    fn a_network_failure_rejects_the_promise() {
        let mut page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x').then(
                 function () { document.getElementById('out').setAttribute('data-r', 'resolved'); },
                 function () { document.getElementById('out').setAttribute('data-r', 'rejected'); }
             );",
        );
        let id = take_pending()[0].id;
        page.deliver_fetch_result(&FetchResult {
            id,
            generation: current_generation(),
            ok: false,
            status: 0,
            headers: String::new(),
            text: String::new(),
            url: String::new(),
            error: Some("the network failed".to_string()),
        });
        assert_eq!(attribute(&page, "data-r"), Some("rejected".to_string()));
    }

    #[test]
    fn an_answer_from_a_previous_page_generation_is_dropped() {
        // The generation this thread had before the page below was set up.
        let previous = current_generation();
        let mut page = page_at(
            "https://example.test/",
            "fetch('https://example.test/x').then(function () {
                 document.getElementById('out').setAttribute('data-said', 'load');
             });",
        );
        let pending = take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].generation, current_generation());
        assert_ne!(pending[0].generation, previous);

        // An answer that was already on its way when the page was left
        // carries the old generation: delivery must drop it, not settle
        // this document's promise.
        page.deliver_fetch_result(&FetchResult {
            id: pending[0].id,
            generation: previous,
            ok: true,
            status: 200,
            headers: String::new(),
            text: "stale".to_string(),
            url: "https://example.test/x".to_string(),
            error: None,
        });
        assert_eq!(attribute(&page, "data-said"), None);

        // The drop was the generation, not a missing handle: the current
        // generation still gets through.
        page.deliver_fetch_result(&FetchResult {
            id: pending[0].id,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: String::new(),
            text: "fresh".to_string(),
            url: "https://example.test/x".to_string(),
            error: None,
        });
        assert_eq!(attribute(&page, "data-said"), Some("load".to_string()));
    }

    #[test]
    fn an_answer_for_a_fetch_the_page_never_made_is_harmless() {
        let mut page = page_at("https://example.test/", "");
        page.deliver_fetch_result(&FetchResult {
            id: 404,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: String::new(),
            text: "nobody".to_string(),
            url: String::new(),
            error: None,
        });
        assert_eq!(attribute(&page, "data-said"), None);
    }

    #[test]
    fn fetch_ids_keep_climbing_across_pages() {
        page_at(
            "https://example.test/",
            "fetch('https://example.test/x');",
        );
        let first = take_pending()[0].id;

        page_at(
            "https://example.test/",
            "fetch('https://example.test/y');",
        );
        let second = take_pending()[0].id;

        // `reset` deliberately leaves the id counter alone: a stale handle
        // from the previous document cannot collide with this one's first
        // request.
        assert!(second > first);
    }

    /// One request served once with a 200: the request text comes back for
    /// inspection.
    async fn serve_once(listener: tokio::net::TcpListener, extra_headers: &str) -> String {
        serve_with_status(listener, "200 OK", extra_headers).await
    }

    /// One request served once with a chosen status line, so a test can ask
    /// what an answer with an error status looks like.
    async fn serve_with_status(
        listener: tokio::net::TcpListener,
        status_line: &str,
        extra_headers: &str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        let body = b"the answer";
        let response = format!(
            "HTTP/1.1 {status_line}\r\ncontent-type: text/plain\r\n{extra_headers}content-length: {}\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.expect("write");
        socket.write_all(body).await.expect("write");
        socket.flush().await.expect("flush");
        String::from_utf8_lossy(&request).into_owned()
    }

    /// One request answered with a `302` to `location`, and the request
    /// text returned, so a multi-hop test can ask what each hop carried.
    /// The strings are owned, so a test can `tokio::spawn` the call with
    /// an address formatted into them.
    async fn serve_redirect(
        listener: tokio::net::TcpListener,
        location: String,
        extra_headers: String,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        let response = format!(
            "HTTP/1.1 302 Found\r\nlocation: {location}\r\n{extra_headers}content-length: 0\r\n\r\n"
        );
        socket.write_all(response.as_bytes()).await.expect("write");
        socket.flush().await.expect("flush");
        String::from_utf8_lossy(&request).into_owned()
    }

    /// Two requests served in turn on one listener: the first answered
    /// with a `302` to `location`, the second with a plain 200 and no
    /// `Access-Control-Allow-Origin`. Both request texts come back, so a
    /// chain that visits the same origin twice can ask what each visit
    /// carried. The first socket is dropped before the second connection
    /// is accepted, so the client cannot ride it back.
    async fn serve_redirect_then_plain(
        listener: tokio::net::TcpListener,
        location: String,
    ) -> (String, String) {
        serve_redirect_then_answer(listener, location, String::new()).await
    }

    /// Like [`serve_redirect_then_plain`], but the second answer carries
    /// `extra_headers`, so a test can give the final hop a specific
    /// `Access-Control-Allow-Origin` (an empty string answers none).
    async fn serve_redirect_then_answer(
        listener: tokio::net::TcpListener,
        location: String,
        extra_headers: String,
    ) -> (String, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        let response = format!(
            "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\n\r\n"
        );
        socket.write_all(response.as_bytes()).await.expect("write");
        socket.flush().await.expect("flush");
        drop(socket);
        let first_request = String::from_utf8_lossy(&request).into_owned();

        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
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
        let body = b"the answer";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n{extra_headers}\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.expect("write");
        socket.write_all(body).await.expect("write");
        socket.flush().await.expect("flush");
        (first_request, String::from_utf8_lossy(&request).into_owned())
    }

    #[tokio::test]
    async fn omit_walks_a_cross_origin_redirect_with_checks_at_every_hop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let refused = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let refused_target = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let refused_addr = refused.local_addr().expect("local address");
        let refused_target_addr = refused_target.local_addr().expect("local address");

        // `connect-src 'self'` names only the first server's origin. A
        // redirect hop to another origin must be examined at the hop
        // itself even with `credentials: 'omit'` — the request carries
        // nothing the page would notice, but a hop the page never asked
        // for must not pass unexamined. If the client followed the
        // redirect on its own, the second server's `*` share would have
        // made the answer readable.
        let refused_server = tokio::spawn(async move {
            let (mut socket, _) = refused.accept().await.expect("accept");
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
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{refused_target_addr}/leak\r\ncontent-length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
        });
        // If the hop had been followed on the client's own, the second
        // server would hear from it; the notification says whether it
        // ever did.
        let (target_heard_tx, mut target_heard_rx) = tokio::sync::oneshot::channel::<()>();
        // Not awaited: if the hop were ever followed this task would
        // answer, and the `target_heard_rx` check below is what catches
        // it. It is left running so a regression is observable rather
        // than deadlocked.
        let _target_server = tokio::spawn(async move {
            let (mut socket, _) = refused_target.accept().await.expect("accept");
            let _ = target_heard_tx.send(());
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
            let response = "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n\
access-control-allow-origin: *\r\ncontent-length: 10\r\n\r\nthe answer";
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.flush().await;
        });

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{refused_addr}/"),
                csp: Some(Csp::parse(&["connect-src 'self'".to_string()])),
                method: "GET".to_string(),
                url: format!("http://{refused_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Omit,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "an omit redirect out of connect-src must be refused at the hop"
        );
        assert_eq!(result.status, 0);
        assert!(result.error.is_some());
        assert!(
            target_heard_rx.try_recv().is_err(),
            "the refused hop's target must never be reached"
        );
        refused_server.await.expect("redirect server");

        // With no policy in the way, the same omit fetch walks the
        // redirect itself — every hop examined against its own origin,
        // every hop's gate passed — and the final answer's `*` share is
        // a valid anonymous share.
        let walked = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let walked_target = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let walked_addr = walked.local_addr().expect("local address");
        let walked_target_addr = walked_target.local_addr().expect("local address");

        let walked_server = tokio::spawn(async move {
            let (mut socket, _) = walked.accept().await.expect("accept");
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
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{walked_target_addr}/final\r\ncontent-length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
            String::from_utf8_lossy(&request).into_owned()
        });
        let walked_target_server =
            tokio::spawn(serve_once(walked_target, "access-control-allow-origin: *\r\n"));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 2,
                generation: current_generation(),
                page_url: format!("http://{walked_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{walked_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Omit,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(result.ok, "an allowed omit redirect must be followed");
        assert_eq!(result.status, 200);
        assert_eq!(result.text, "the answer");
        assert_eq!(
            result.url,
            format!("http://{walked_target_addr}/final"),
            "the answer is judged against the final url"
        );
        assert!(result.error.is_none());

        walked_server.await.expect("redirect server");
        walked_target_server.await.expect("target server");
    }

    #[tokio::test]
    async fn a_redirect_hop_without_a_share_is_refused_at_the_hop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let first = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let second = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let first_addr = first.local_addr().expect("local address");
        let second_addr = second.local_addr().expect("local address");

        // The page's own origin points at a second server, which points
        // back home. The second server's answer carries no share header:
        // the gate judges the hop's answer itself, so the walk stops there
        // even though the final answer the walk would have reached — a
        // same-origin 200 — is readable. A walk that gated only the final
        // URL would have followed through and read it.
        let first_server = tokio::spawn(async move {
            let (mut socket, _) = first.accept().await.expect("accept");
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
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{second_addr}/mid\r\ncontent-length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
        });
        // The answer under judgment: a 302 back to the page's origin, but
        // with no `Access-Control-Allow-Origin` — a hop's answer is as
        // unshared as a final one.
        let second_server = tokio::spawn(async move {
            let (mut socket, _) = second.accept().await.expect("accept");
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
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{first_addr}/final\r\ncontent-length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
        });

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{first_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "a hop whose answer is unshared must stop the walk"
        );
        assert_eq!(result.status, 0);
        let error = result.error.expect("a rejection reason");
        assert!(
            error.contains("was not shared with this origin"),
            "the refusal must say the hop's answer was not shared, got: {error}"
        );
        assert!(
            error.contains(&format!("http://{second_addr}/mid")),
            "the refusal must name the hop that was judged, got: {error}"
        );

        // Both servers were reached: the hop went out and its answer is
        // what the gate judged, not a refusal before the send.
        first_server.await.expect("first server");
        second_server.await.expect("second server");
    }

    #[tokio::test]
    async fn a_same_origin_mode_redirect_to_another_origin_is_refused_before_the_hop_is_sent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let start = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let other = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let start_addr = start.local_addr().expect("local address");
        let other_addr = other.local_addr().expect("local address");

        // The page and the first server share an origin; the redirect
        // points at another one (a different port is a different origin).
        // `same-origin` mode must refuse the hop BEFORE the request goes
        // out: the mode keeps the request inside the page's own origin,
        // and the other origin's answer could never be read under it.
        let start_server = tokio::spawn(async move {
            let (mut socket, _) = start.accept().await.expect("accept");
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
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{other_addr}/elsewhere\r\ncontent-length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
        });
        // If the hop were ever sent, the other server would hear from it
        // and notify; the notification says whether it ever did. The
        // answer it would give is a `*` share, which `same-origin` mode
        // refuses at the answer gate too — so a regression shows up as the
        // gate's refusal ("was not shared") rather than the hop's, and the
        // error-wording assertion below tells the two apart.
        let (other_heard_tx, mut other_heard_rx) = tokio::sync::oneshot::channel::<()>();
        // Not awaited: if the hop were ever sent this task would answer,
        // and the `other_heard_rx` check below is what catches it. It is
        // left running so a regression is observable rather than
        // deadlocked.
        let _other_server = tokio::spawn(async move {
            let (mut socket, _) = other.accept().await.expect("accept");
            let _ = other_heard_tx.send(());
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
            let response = "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n\
access-control-allow-origin: *\r\ncontent-length: 10\r\n\r\nthe answer";
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.flush().await;
        });

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{start_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{start_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::SameOrigin,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "a same-origin mode redirect to another origin must be refused"
        );
        assert_eq!(result.status, 0);
        // The refusal names the hop: it happened before the hop was sent,
        // not at the gate on the final answer.
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("is refused")),
            "the refusal must be the hop's, not the answer gate's: {:?}",
            result.error
        );
        assert!(
            other_heard_rx.try_recv().is_err(),
            "the other-origin server must never be reached"
        );
        start_server.await.expect("redirect server");
    }

    #[tokio::test]
    async fn a_cross_origin_answer_is_readable_only_when_the_origin_is_named() {
        let named = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let wildcard = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let quiet = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let named_addr = named.local_addr().expect("local address");
        let wildcard_addr = wildcard.local_addr().expect("local address");
        let quiet_addr = quiet.local_addr().expect("local address");

        // The named server also sets a cookie: the Response's headers must
        // not expose it. The wildcard request is credentialed
        // (`credentials: 'include'`), so its hop's gate is the exact-match
        // rule: `*` is not a share it may read.
        let named_server = tokio::spawn(serve_once(
            named,
            "access-control-allow-origin: http://example.test\r\nset-cookie: session=abc; path=/\r\n",
        ));
        let wildcard_server =
            tokio::spawn(serve_once(wildcard, "access-control-allow-origin: *\r\n"));
        let quiet_server = tokio::spawn(serve_once(quiet, ""));

        let page_url = "http://example.test/";
        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: page_url.to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{named_addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(result.ok);
        assert_eq!(result.status, 200);
        assert_eq!(result.text, "the answer");
        assert_eq!(result.url, format!("http://{named_addr}/"));
        assert!(result.headers.to_ascii_lowercase().contains("content-type"));
        assert!(
            !result.headers.to_ascii_lowercase().contains("set-cookie"),
            "Set-Cookie must stay out of the Response's headers"
        );
        assert!(result.error.is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 2,
                generation: current_generation(),
                page_url: page_url.to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{wildcard_addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "a credentialed hop demands the origin named exactly, so a `*` share is a network error"
        );
        assert_eq!(result.status, 0);
        assert_eq!(result.text, "");
        assert!(result.error.is_some());

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 3,
                generation: current_generation(),
                page_url: page_url.to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{quiet_addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "a cross-origin answer without a share header is a network error"
        );
        assert_eq!(result.status, 0);
        assert_eq!(result.text, "");
        assert!(result.error.is_some());

        named_server.await.expect("named server");
        wildcard_server.await.expect("wildcard server");
        quiet_server.await.expect("quiet server");
    }

    #[tokio::test]
    async fn a_redirect_hop_must_pass_the_page_policy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let first = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let second = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let first_addr = first.local_addr().expect("local address");
        let second_addr = second.local_addr().expect("local address");

        // The first server points at the second, which would answer with
        // `*` if it were ever reached. `connect-src 'self'` names only the
        // first server's origin, so the hop must be refused before it gets
        // there — a hop the page never asked for must not pass unexamined.
        let redirect_server = tokio::spawn(async move {
            let (mut socket, _) = first.accept().await.expect("accept");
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
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: http://{second_addr}/leak\r\ncontent-length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.flush().await.expect("flush");
        });
        // Deliberately not awaited: if the hop had been followed, this
        // server's answer would have come back `ok`, and the assertion
        // below would have failed.
        tokio::spawn(serve_once(second, "access-control-allow-origin: *\r\n"));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{first_addr}/"),
                csp: Some(Csp::parse(&["connect-src 'self'".to_string()])),
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "a redirect out of connect-src must not be followed"
        );
        assert_eq!(result.status, 0);
        assert!(result.error.is_some());

        redirect_server.await.expect("redirect server");
    }

    #[tokio::test]
    async fn an_error_status_resolves_with_ok_false() {
        let not_found = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let server_error = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let not_found_addr = not_found.local_addr().expect("local address");
        let server_error_addr = server_error.local_addr().expect("local address");

        let not_found_server = tokio::spawn(serve_with_status(not_found, "404 Not Found", ""));
        let server_error_server =
            tokio::spawn(serve_with_status(server_error, "500 Internal Server Error", ""));

        // An error status is an answer, not a network failure: the promise
        // resolves, and `ok` says the status is out of the 200s.
        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{not_found_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{not_found_addr}/missing"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok, "404 is not a success");
        assert_eq!(result.status, 404);
        assert_eq!(result.text, "the answer");
        assert!(result.error.is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 2,
                generation: current_generation(),
                page_url: format!("http://{server_error_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{server_error_addr}/boom"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok, "500 is not a success");
        assert_eq!(result.status, 500);
        assert!(result.error.is_none());

        not_found_server.await.expect("not found server");
        server_error_server.await.expect("server error server");
    }

    #[tokio::test]
    async fn no_cors_mode_goes_out_whatever_the_answer_says() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        // No `Access-Control-Allow-Origin` at all: under the default `cors`
        // mode this answer would be refused, but `no-cors` skips the gate.
        let server = tokio::spawn(serve_once(listener, ""));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::NoCors,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        // The request went out whatever the answer says — but the answer
        // itself comes back opaque: the promise resolves, while the
        // status, headers, body and url all stay empty. The page learns
        // only that the request happened. `ok` is false, as in a browser:
        // an opaque answer's status is 0, and only 2xx counts as ok.
        assert!(!result.ok, "an opaque answer's status is 0, not ok");
        assert_eq!(result.status, 0, "a no-cors answer is opaque");
        assert_eq!(result.text, "");
        assert_eq!(result.headers, "");
        assert_eq!(result.url, "");
        assert!(result.error.is_none());

        server.await.expect("server");
    }

    #[tokio::test]
    async fn same_origin_mode_refuses_a_cross_origin_answer_even_when_named() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "access-control-allow-origin: http://example.test\r\n",
        ));

        // `same-origin` mode reads only a same-origin answer: the server
        // naming the page's origin does not make this one readable.
        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::SameOrigin,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "same-origin mode must not read a cross-origin answer"
        );
        assert_eq!(result.status, 0);
        assert!(result.error.is_some());

        server.await.expect("server");
    }

    #[tokio::test]
    async fn omit_credentials_sends_no_jar_and_accepts_a_wildcard_share() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "access-control-allow-origin: *\r\nset-cookie: session=abc; path=/\r\n",
        ));

        // `omit` asked for no part in the cookie jar: the request goes out
        // without it — so a `*` share is allowed, where the credentialed
        // default refuses — and the answer's `Set-Cookie` is not saved.
        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::Omit,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "a request that carried no credentials may read a `*` share"
        );
        assert_eq!(result.status, 200);
        assert_eq!(result.text, "the answer");

        let request = server.await.expect("server");
        assert!(
            !request.to_ascii_lowercase().contains("cookie:"),
            "an omit request must not carry the cookie jar"
        );
    }

    #[tokio::test]
    async fn default_credentials_carry_no_cookie_across_the_origin_line() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "access-control-allow-origin: http://example.test\r\n",
        ));

        // The jar holds a cookie for the destination's host. The default
        // `same-origin` credentials carry the jar only while the hop is
        // same-origin as the page, so this cross-origin hop goes out on the
        // jar-less client: the seeded cookie must not ride along, and it
        // stays in the jar for the same-origin requests it was meant for.
        let target = reqwest::Url::parse(&format!("http://{addr}/")).expect("a valid URL");
        crate::network::cookie_jar().add_cookie_str("b_seeded_seen=yes; Path=/", &target);

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "the named share must let the answer through: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);

        let request = server.await.expect("server");
        assert!(
            !request.to_ascii_lowercase().contains("cookie:"),
            "a default-credentials request must not carry the jar to another origin"
        );
        assert!(
            crate::network::cookie_jar()
                .document_cookie(&target)
                .contains("b_seeded_seen=yes"),
            "the seeded cookie belongs to the jar and must survive the fetch"
        );
    }

    #[tokio::test]
    async fn omit_never_sends_a_seeded_cookie_and_never_saves_the_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "access-control-allow-origin: *\r\nset-cookie: c_answered=no; Path=/\r\n",
        ));

        // The jar holds a cookie for the destination's host, and the answer
        // tries to plant another. `omit` takes no part in the jar in either
        // direction: the seeded cookie must not ride out, and the answer's
        // `Set-Cookie` must not be saved.
        let target = reqwest::Url::parse(&format!("http://{addr}/")).expect("a valid URL");
        crate::network::cookie_jar().add_cookie_str("c_seeded_seen=yes; Path=/", &target);

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::Omit,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "a request that carried no credentials may read a `*` share: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);

        let request = server.await.expect("server");
        assert!(
            !request.to_ascii_lowercase().contains("cookie:"),
            "an omit request must not carry the jar, seeded or not"
        );
        assert!(
            !crate::network::cookie_jar()
                .document_cookie(&target)
                .contains("c_answered"),
            "an omit answer's Set-Cookie must not reach the jar"
        );
    }

    #[tokio::test]
    async fn a_refused_cross_origin_answer_leaves_no_cookie_in_the_jar() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "access-control-allow-origin: http://elsewhere.test\r\nset-cookie: d_refused=no; Path=/\r\n",
        ));

        // The answer names a different origin, so the CORS gate refuses it.
        // The hop went out on the jar-less client — a default-credentials
        // request carries nothing across the origin line — so the answer's
        // `Set-Cookie` has no jar to land in, refused or not. The request
        // itself still went out: the gate judges the answer, not the asking.
        let target = reqwest::Url::parse(&format!("http://{addr}/")).expect("a valid URL");

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok);
        assert_eq!(result.status, 0);
        let error = result.error.expect("a rejection reason");
        assert!(
            error.contains("was not shared with this origin"),
            "the refusal must say the answer was not shared, got: {error}"
        );

        let request = server.await.expect("server");
        assert!(
            request.to_ascii_lowercase().contains("get /"),
            "the refused request must still have gone out"
        );
        assert!(
            !crate::network::cookie_jar()
                .document_cookie(&target)
                .contains("d_refused"),
            "a refused answer's Set-Cookie must not reach the jar"
        );
    }

    #[tokio::test]
    async fn an_include_hop_carries_the_jar_and_must_be_named_exactly() {
        let named = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let named_addr = named.local_addr().expect("local address");
        let named_server = tokio::spawn(serve_once(
            named,
            "access-control-allow-origin: http://example.test\r\n",
        ));
        let wildcard = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let wildcard_addr = wildcard.local_addr().expect("local address");
        let wildcard_server = tokio::spawn(serve_once(
            wildcard,
            "access-control-allow-origin: *\r\n",
        ));

        // `include` carries the jar on every hop until the chain is
        // tainted — a cross-origin hop included. The jar holds a cookie
        // for the first server's host, and that answer names the page's
        // origin exactly: the hop is readable and the cookie rode out.
        let target = reqwest::Url::parse(&format!("http://{named_addr}/")).expect("a valid URL");
        crate::network::cookie_jar().add_cookie_str("a_include_rides=yes; Path=/", &target);

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{named_addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "an exactly-named share is readable: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);

        let request = named_server.await.expect("server");
        assert!(
            request.to_ascii_lowercase().contains("a_include_rides"),
            "an include hop carries the jar across the origin line"
        );

        // The second server answers `*`. This hop carried the jar, so `*`
        // is not enough — the answer is refused, as a browser's would be.
        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 2,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{wildcard_addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok);
        assert_eq!(result.status, 0);
        let error = result.error.expect("a rejection reason");
        assert!(
            error.contains("was not shared with this origin"),
            "the refusal must say the answer was not shared, got: {error}"
        );

        wildcard_server.await.expect("server");
    }

    #[tokio::test]
    async fn a_wildcard_answer_from_an_anonymous_hop_never_reaches_the_jar() {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let first_addr = first.local_addr().expect("local address");
        let second = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let second_addr = second.local_addr().expect("local address");

        // The first hop is a cross-origin hop that carried the jar
        // (`include`, untainted), so its 302 must name the page's origin
        // exactly to pass the share check. The chain leaves the page's
        // origin and does not come back, so the second hop is tainted and
        // goes out anonymously.
        let first_server = tokio::spawn(serve_redirect(
            first,
            format!("http://{second_addr}/"),
            "access-control-allow-origin: http://example.test\r\n".to_string(),
        ));
        // The tainted hop's `*` answer is enough to read — it carried
        // nothing to protect — but its `Set-Cookie` must not be saved:
        // an anonymous hop is not part of the browsing session, and the
        // `*` gate is only sound because no cookie went out either.
        let second_server = tokio::spawn(serve_once(
            second,
            "access-control-allow-origin: *\r\nset-cookie: b_star_saved_no=no; Path=/\r\n",
        ));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "the tainted hop reads its `*` answer: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);

        let second_request = second_server.await.expect("server");
        assert!(
            !second_request.to_ascii_lowercase().contains("cookie:"),
            "the tainted hop goes out without the jar"
        );
        let target =
            reqwest::Url::parse(&format!("http://{second_addr}/")).expect("a valid URL");
        assert!(
            !crate::network::cookie_jar()
                .document_cookie(&target)
                .contains("b_star_saved_no"),
            "an anonymous hop's Set-Cookie must not reach the jar"
        );

        first_server.await.expect("server");
    }

    #[tokio::test]
    async fn a_first_hops_set_cookie_rides_the_next_hops_request() {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let first_addr = first.local_addr().expect("local address");
        let second = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let second_addr = second.local_addr().expect("local address");

        // The page lives on the first server's own origin, so the chain
        // is never tainted: both hops carry the jar under `include`. The
        // first hop's answer sets a cookie; the second hop's request must
        // carry it — the jar is handled hop by hop, not only at the end.
        let first_server = tokio::spawn(serve_redirect(
            first,
            format!("http://{second_addr}/"),
            "set-cookie: c_hop_carry=yes; Path=/\r\n".to_string(),
        ));
        let second_header = format!("access-control-allow-origin: http://{first_addr}\r\n");
        let second_server = tokio::spawn(async move { serve_once(second, &second_header).await });

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{first_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(result.ok, "the chain must complete: {:?}", result.error);
        assert_eq!(result.status, 200);

        let second_request = second_server.await.expect("server");
        assert!(
            second_request.to_ascii_lowercase().contains("c_hop_carry"),
            "the first hop's Set-Cookie must ride the next hop's request"
        );

        first_server.await.expect("server");
    }

    #[tokio::test]
    async fn a_tainted_chain_goes_anonymous_from_the_first_cross_origin_hop_on() {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let first_addr = first.local_addr().expect("local address");
        let second = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let second_addr = second.local_addr().expect("local address");
        let third = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let third_addr = third.local_addr().expect("local address");

        // The page is on `example.test`. The first hop (include,
        // untainted) carries the seeded cookie; the chain then leaves the
        // page's origin — A to B taints it — and stays tainted: the hops
        // after it go out anonymously, and the cookie never rides again,
        // not even back to a host it would still match by domain (the
        // jar's key is the host, ports aside).
        let first_server = tokio::spawn(serve_redirect(
            first,
            format!("http://{second_addr}/"),
            "access-control-allow-origin: http://example.test\r\n".to_string(),
        ));
        let second_server = tokio::spawn(serve_redirect(
            second,
            format!("http://{third_addr}/"),
            "access-control-allow-origin: *\r\n".to_string(),
        ));
        let third_server = tokio::spawn(serve_once(
            third,
            "access-control-allow-origin: *\r\n",
        ));

        let target =
            reqwest::Url::parse(&format!("http://{first_addr}/")).expect("a valid URL");
        crate::network::cookie_jar().add_cookie_str("d_taint_stops=yes; Path=/", &target);

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "the final hop reads its `*` answer anonymously: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);

        let first_request = first_server.await.expect("server");
        assert!(
            first_request.to_ascii_lowercase().contains("d_taint_stops"),
            "the first hop carries the jar before the chain is tainted"
        );
        let second_request = second_server.await.expect("server");
        assert!(
            !second_request.to_ascii_lowercase().contains("d_taint_stops"),
            "the tainted hop goes out without the jar"
        );
        let third_request = third_server.await.expect("server");
        assert!(
            !third_request.to_ascii_lowercase().contains("d_taint_stops"),
            "a tainted chain stays anonymous once it has left the origin"
        );
    }

    #[tokio::test]
    async fn a_tainted_chain_back_home_names_no_origin_and_needs_a_wildcard_share() {
        let home = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let home_addr = home.local_addr().expect("local address");
        let away = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let away_addr = away.local_addr().expect("local address");

        // The page is on the home origin and the chain leaves and comes
        // back: home → away → home. The first hop is same-origin and
        // untainted, so the jar rides it. The away hop is named exactly
        // by the page's origin and readable; the redirect it answers with
        // is what taints the request. The last hop is back on the page's
        // own origin, but the request is tainted from here on: it goes
        // out without the jar, names `Origin: null`, and its answer may
        // only pass the `*` rule or name the serialized origin `null` —
        // one with no `Access-Control-Allow-Origin` at all is refused
        // even though the URL is same-origin.
        let home_server = tokio::spawn(serve_redirect_then_plain(
            home,
            format!("http://{away_addr}/"),
        ));
        let away_server = tokio::spawn(serve_redirect(
            away,
            format!("http://{home_addr}/back"),
            format!("access-control-allow-origin: http://{home_addr}\r\n"),
        ));

        let target = reqwest::Url::parse(&format!("http://{home_addr}/")).expect("a valid URL");
        crate::network::cookie_jar().add_cookie_str("d_tainted_include=yes; Path=/", &target);

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{home_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{home_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok);
        assert_eq!(result.status, 0);
        let error = result.error.expect("a rejection reason");
        assert!(
            error.contains("was not shared with this origin"),
            "a tainted hop's answer must pass the `*` rule or name the serialized origin `null`, got: {error}"
        );

        let (first_request, last_request) = home_server.await.expect("server");
        assert!(
            first_request.to_ascii_lowercase().contains("d_tainted_include"),
            "the first hop is same-origin and untainted: the jar rides it"
        );
        assert!(
            !first_request.to_ascii_lowercase().contains("origin:"),
            "an untainted same-origin hop names no Origin header"
        );
        assert!(
            last_request.to_ascii_lowercase().contains("origin: null"),
            "a tainted hop names `Origin: null`, got: {last_request}"
        );
        assert!(
            !last_request.to_ascii_lowercase().contains("d_tainted_include"),
            "a tainted hop goes out without the jar"
        );
        let away_request = away_server.await.expect("server");
        assert!(
            away_request
                .to_ascii_lowercase()
                .contains(&format!("origin: http://{home_addr}")),
            "the untainted cross-origin hop names the page's origin, got: {away_request}"
        );
    }

    #[tokio::test]
    async fn a_tainted_hop_back_home_reads_an_answer_sharing_the_serialized_null_origin() {
        let home = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let home_addr = home.local_addr().expect("local address");
        let away = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let away_addr = away.local_addr().expect("local address");

        // The same chain as the wildcard-share test above — home →
        // away → home, the request tainted at the away hop — but the
        // last answer names the serialized origin `null`, which is
        // exactly what the spec's "serialize a request origin" returns
        // for a tainted request. That share matches, so the tainted hop
        // reads the answer.
        let home_server = tokio::spawn(serve_redirect_then_answer(
            home,
            format!("http://{away_addr}/"),
            "access-control-allow-origin: null\r\n".to_string(),
        ));
        let away_server = tokio::spawn(serve_redirect(
            away,
            format!("http://{home_addr}/back"),
            format!("access-control-allow-origin: http://{home_addr}\r\n"),
        ));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{home_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{home_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "a tainted hop's answer naming the serialized origin `null` is shared with it: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);
        assert_eq!(result.text, "the answer");

        let (_first_request, last_request) = home_server.await.expect("server");
        assert!(
            last_request.to_ascii_lowercase().contains("origin: null"),
            "the hop is still tainted and names `Origin: null`, got: {last_request}"
        );
        let _ = away_server.await.expect("server");
    }

    #[tokio::test]
    async fn an_untainted_hop_names_the_page_origin_and_a_tainted_one_names_null() {
        let page_host = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let page_host_addr = page_host.local_addr().expect("local address");
        let second = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let second_addr = second.local_addr().expect("local address");
        let third = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let third_addr = third.local_addr().expect("local address");

        // The page is on the first origin and the chain runs A → B → C.
        // The first hop is same-origin and names no Origin header. The
        // second hop is cross-origin but untainted, so it names the
        // page's origin and must be named exactly back. The redirect to
        // the third origin taints the request, so the third hop names
        // `Origin: null` — the page's origin is no longer what the
        // request stands for — and its answer may only pass the `*`
        // rule.
        let first_server = tokio::spawn(serve_redirect(
            page_host,
            format!("http://{second_addr}/"),
            "".to_string(),
        ));
        let second_server = tokio::spawn(serve_redirect(
            second,
            format!("http://{third_addr}/"),
            format!("access-control-allow-origin: http://{page_host_addr}\r\n"),
        ));
        let third_server = tokio::spawn(serve_once(
            third,
            "access-control-allow-origin: *\r\n",
        ));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{page_host_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{page_host_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "the tainted final hop reads its `*` answer: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);

        let first_request = first_server.await.expect("server");
        assert!(
            !first_request.to_ascii_lowercase().contains("origin:"),
            "the same-origin first hop names no Origin header"
        );
        let second_request = second_server.await.expect("server");
        let second_lower = second_request.to_ascii_lowercase();
        assert!(
            second_lower.contains(&format!("origin: http://{page_host_addr}")),
            "the untainted cross-origin hop names the page's origin, got: {second_request}"
        );
        assert!(
            !second_lower.contains("origin: null"),
            "the untainted hop must not name `null`"
        );
        let third_request = third_server.await.expect("server");
        let third_lower = third_request.to_ascii_lowercase();
        assert!(
            third_lower.contains("origin: null"),
            "the tainted hop names `Origin: null`, got: {third_request}"
        );
        assert!(
            !third_lower.contains("origin: http"),
            "the tainted hop must not name the page's origin"
        );
    }

    #[tokio::test]
    async fn a_no_cors_chain_that_returns_home_stays_opaque() {
        let home = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let home_addr = home.local_addr().expect("local address");
        let away = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let away_addr = away.local_addr().expect("local address");

        // The page is on the home origin and a `no-cors` chain leaves and
        // comes back, home → away → home. The final URL is the page's own
        // origin again, but the request passed through another origin, so
        // the answer comes back opaque — status 0, no headers, no body —
        // even though `no-cors` skips the share check at every hop.
        let home_server = tokio::spawn(serve_redirect_then_plain(
            home,
            format!("http://{away_addr}/"),
        ));
        let away_server = tokio::spawn(serve_redirect(
            away,
            format!("http://{home_addr}/back"),
            "".to_string(),
        ));

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{home_addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{home_addr}/start"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::NoCors,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok, "an opaque answer is not ok");
        assert_eq!(result.status, 0);
        assert!(
            result.error.is_none(),
            "an opaque answer is not a rejection"
        );
        assert!(result.headers.is_empty(), "an opaque answer has no headers");
        assert!(result.text.is_empty(), "an opaque answer has no body");
        assert!(result.url.is_empty(), "an opaque answer has no URL");

        // The chain really did visit the home origin a second time: the
        // opacity is a property of the answer's shape, not of a chain
        // that stopped early.
        let (_first_request, last_request) = home_server.await.expect("server");
        assert!(
            last_request.to_ascii_lowercase().contains("get /back"),
            "the chain must have come back home, got: {last_request}"
        );
        let _away_request = away_server.await.expect("server");
    }

    #[tokio::test]
    async fn an_include_answer_refused_by_cors_lands_no_cookie() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "set-cookie: d_include_refused=1; Path=/\r\n",
        ));

        // `include` carries the jar on a cross-origin hop, so the
        // answer's `Set-Cookie` would have somewhere to land — except
        // the CORS gate refuses the answer (no `Access-Control-Allow-
        // Origin` at all), and a refused answer changes nothing, jar
        // included. The existing refused-answer test runs under the
        // default `same-origin` credentials, where the hop goes out
        // anonymously anyway; this one is the gate doing the work.
        let target = reqwest::Url::parse(&format!("http://{addr}/")).expect("a valid URL");

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: "http://example.test/".to_string(),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::Include,
                mode: FetchMode::default(),
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(!result.ok);
        assert_eq!(result.status, 0);
        let error = result.error.expect("a rejection reason");
        assert!(
            error.contains("was not shared with this origin"),
            "an unnamed, `*`-less answer is refused, got: {error}"
        );

        let request = server.await.expect("server");
        assert!(
            request.to_ascii_lowercase().contains("get /"),
            "the refused request must still have gone out"
        );
        assert!(
            !crate::network::cookie_jar()
                .document_cookie(&target)
                .contains("d_include_refused"),
            "a CORS-refused answer's Set-Cookie must not reach the jar"
        );
    }

    #[tokio::test]
    async fn a_same_origin_no_cors_answer_is_ordinary_and_readable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(listener, ""));

        // `no-cors` hides cross-origin answers, not same-origin ones: an
        // untainted same-origin `no-cors` fetch is an ordinary readable
        // response — status, headers and body all there.
        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingFetch {
                id: 1,
                generation: current_generation(),
                page_url: format!("http://{addr}/"),
                csp: None,
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                credentials: Credentials::default(),
                mode: FetchMode::NoCors,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            result.ok,
            "a same-origin `no-cors` answer is readable: {:?}",
            result.error
        );
        assert_eq!(result.status, 200);
        assert!(result.error.is_none());
        assert!(
            result.headers.to_ascii_lowercase().contains("content-type"),
            "the readable answer keeps its headers: {}",
            result.headers
        );
        assert_eq!(result.text, "the answer");
        assert_eq!(result.url, format!("http://{addr}/"));

        let request = server.await.expect("server");
        assert!(
            request.to_ascii_lowercase().contains("get /"),
            "the request must have gone out"
        );
    }
}