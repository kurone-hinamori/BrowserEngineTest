//! `XMLHttpRequest`, as a page sees it.
//!
//! The object a page holds is a handle: an id, its state, and the handlers it
//! has been given. The request itself belongs to the window thread, which hands
//! it to the XHR HTTP client on the tokio runtime; the answer comes back on
//! the frame clock, never in the middle of a script that is already running.
//! This is the same division [`super::websocket`] makes, for the same reason.
//!
//! The request goes through [`crate::network::jarless_client_for`], so it
//! carries the browser's standard headers and honours certificate
//! exceptions like every other fetch. It always carries credentials, but
//! the shared jar is handled by hand rather than by the client: a
//! credentialed hop's `Cookie` header is taken from the jar, and an
//! answer's `Set-Cookie` is stored only once that hop's share check
//! passed. Redirects are
//! walked one hop at a time here rather than by the HTTP client, so that every
//! hop passes the same scope checks the document's own request did. Nothing
//! here is a way around a site: the URL scoping rules are the same ones the
//! rest of the network layer applies.

use std::cell::RefCell;
use std::time::Duration;

use boa_engine::{
    Context, JsError, JsResult, JsValue, NativeFunction, js_string,
    object::{FunctionObjectBuilder, JsObject, ObjectInitializer},
    property::Attribute,
};

use crate::network::security::{
    Csp, Origin, ResourceKind, SubresourceDecision, check_subresource, cors_allows, same_origin,
};
use crate::network::MAX_REDIRECTS;

/// How long one request may take before it is failed, the same patience
/// [`crate::network::fetch_cors`] gives a subresource.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

pub type XhrId = u32;

/// One request a page has asked to send, waiting for the window thread.
#[derive(Debug, Clone)]
pub struct PendingRequest {
    pub id: XhrId,
    /// Which document sent this request. The answer is delivered only
    /// while that generation is still current, so a reply that arrives
    /// after the page was left never reaches the next document.
    pub generation: u64,
    /// The document URL the request was scoped against. The request runs on
    /// the tokio runtime, where the window thread's document state is not
    /// visible, so the checks a redirect hop needs travel with the request.
    pub page_url: String,
    /// The document's Content Security Policy at `open` time, for the same
    /// reason as [`Self::page_url`].
    pub csp: Option<Csp>,
    pub method: String,
    /// The absolute URL, resolved and security-checked at `open` time.
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// What came back, delivered to the page on the frame clock.
#[derive(Debug, Clone)]
pub struct XhrResult {
    pub id: XhrId,
    /// The generation of the document that sent the request; delivery
    /// drops an answer whose generation is no longer current.
    pub generation: u64,
    /// Whether a response arrived at all. An HTTP error status is still a
    /// response: XHR reports 404 through `onload`, and only a network failure
    /// goes to `onerror`.
    pub ok: bool,
    pub status: u16,
    /// The response headers, pre-joined as `getAllResponseHeaders` returns
    /// them (`Name: value\r\n` per line).
    pub headers: String,
    pub text: String,
}

/// Where one request is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Unsent,
    Opened,
    Sent,
    Done,
}

struct XhrState {
    phase: Phase,
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    status: u16,
    response_text: String,
    response_headers: String,
}

impl XhrState {
    fn unsent() -> Self {
        Self {
            phase: Phase::Unsent,
            method: String::new(),
            url: String::new(),
            headers: Vec::new(),
            status: 0,
            response_text: String::new(),
            response_headers: String::new(),
        }
    }
}

thread_local! {
    /// The state of every request this page has made.
    static STATES: RefCell<Vec<(XhrId, XhrState)>> = const { RefCell::new(Vec::new()) };
    /// Requests a script asked to send, which only the window thread can start.
    static PENDING: RefCell<Vec<PendingRequest>> = const { RefCell::new(Vec::new()) };
    /// Ids a script has aborted, so a late answer is dropped instead of fired.
    static CANCELLED: RefCell<Vec<XhrId>> = const { RefCell::new(Vec::new()) };
    /// The id the next request will get.
    static NEXT_ID: RefCell<XhrId> = const { RefCell::new(1) };
    /// The page's handle objects, so an answer reaches the right one.
    static HANDLES: RefCell<Vec<(XhrId, JsObject)>> = RefCell::new(Vec::new());
    /// The document URL, for resolving relative URLs and scoping the request.
    static PAGE_URL: RefCell<String> = const { RefCell::new(String::new()) };
    /// The document's Content Security Policy, so a request is checked
    /// against `connect-src` before it is sent.
    static PAGE_CSP: RefCell<Option<Csp>> = const { RefCell::new(None) };
    /// Which document the requests in this thread belong to. [`reset`]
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

/// Which document the pending requests belong to.
pub fn current_generation() -> u64 {
    GENERATION.with(|generation| *generation.borrow())
}

/// Move the generation aside for another document's construction and return
/// the value it had, so the caller can restore it afterwards with
/// [`set_generation`].
///
/// Embedded documents are built while the window thread is still running the
/// parent's frame loop: requests their inline scripts send must belong to the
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

/// Take the requests a script has asked to send.
pub fn take_pending() -> Vec<PendingRequest> {
    PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// Forget every request, as leaving a page does.
///
/// The generation goes up, so answers that were already on their way
/// are dropped on delivery instead of firing on the next document. The
/// id counter is deliberately not reset: ids keep climbing, so a stale
/// handle from the old document cannot collide with the new document's
/// first request.
///
/// The document's URL and policy go with it: the next document's inline
/// scripts run inside `Page::new`, before anything has stamped the new
/// values, and a request they send must be scoped to the new document —
/// not resolved or checked against the outgoing one.
pub fn reset() {
    STATES.with(|states| states.borrow_mut().clear());
    PENDING.with(|pending| pending.borrow_mut().clear());
    CANCELLED.with(|cancelled| cancelled.borrow_mut().clear());
    HANDLES.with(|handles| handles.borrow_mut().clear());
    PAGE_URL.with(|page| page.borrow_mut().clear());
    PAGE_CSP.with(|page| *page.borrow_mut() = None);
    GENERATION.with(|generation| *generation.borrow_mut() += 1);
}

fn with_state<R>(id: XhrId, f: impl FnOnce(&mut XhrState) -> R) -> Option<R> {
    STATES.with(|states| {
        let mut states = states.borrow_mut();
        states
            .iter_mut()
            .find(|(known, _)| *known == id)
            .map(|(_, state)| f(state))
    })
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

/// Every rule a URL an XHR request may reach has to pass.
///
/// Run against the URL the page asked for, and against every hop of a
/// redirect: XHR does not let the HTTP client follow redirects on its own,
/// because a hop the page never asked for must not pass unexamined.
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

/// Build the `XMLHttpRequest` constructor.
pub fn install(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    let constructor = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|_this, _args, ctx| {
            let id = NEXT_ID.with(|next| {
                let mut next = next.borrow_mut();
                let id = *next;
                *next += 1;
                id
            });
            STATES.with(|states| states.borrow_mut().push((id, XhrState::unsent())));

            let handle = build_handle(ctx, id);
            HANDLES.with(|handles| handles.borrow_mut().push((id, handle.clone())));
            Ok(JsValue::from(handle))
        }),
    )
    .name(js_string!("XMLHttpRequest"))
    .length(0)
    .constructor(true)
    .build();

    let constructor = JsValue::from(constructor);
    if let Some(object) = constructor.as_object() {
        for (name, value) in [
            ("UNSENT", 0.0),
            ("OPENED", 1.0),
            ("HEADERS_RECEIVED", 2.0),
            ("LOADING", 3.0),
            ("DONE", 4.0),
        ] {
            let _ = object.set(
                js_string!(name.to_string()),
                JsValue::new(value),
                false,
                context,
            );
        }
    }
    context.register_global_property(
        js_string!("XMLHttpRequest"),
        constructor.clone(),
        Attribute::all(),
    )?;
    crate::js::dom::set_window_property(context, "XMLHttpRequest", constructor);
    Ok(())
}

/// The object a page holds onto for one request.
fn build_handle(context: &mut Context, id: XhrId) -> JsObject {
    let realm = context.realm().clone();

    let ready_state_getter = NativeFunction::from_fn_ptr(|this, _args, ctx| {
        let phase = xhr_id(this, ctx)
            .and_then(|id| with_state(id, |state| state.phase))
            .unwrap_or(Phase::Unsent);
        let value = match phase {
            Phase::Unsent => 0.0,
            Phase::Opened | Phase::Sent => 1.0,
            Phase::Done => 4.0,
        };
        Ok(JsValue::new(value))
    })
    .to_js_function(&realm);

    let status_getter = NativeFunction::from_fn_ptr(|this, _args, ctx| {
        let status = xhr_id(this, ctx)
            .and_then(|id| with_state(id, |state| state.status))
            .unwrap_or(0);
        Ok(JsValue::new(status as f64))
    })
    .to_js_function(&realm);

    let response_text_getter = NativeFunction::from_fn_ptr(|this, _args, ctx| {
        let text = xhr_id(this, ctx)
            .and_then(|id| {
                with_state(id, |state| {
                    if state.phase == Phase::Done {
                        state.response_text.clone()
                    } else {
                        String::new()
                    }
                })
            })
            .unwrap_or_default();
        Ok(JsValue::from(js_string!(text)))
    })
    .to_js_function(&realm);

    ObjectInitializer::new(context)
        .property(js_string!("__xhr_id"), JsValue::new(id as f64), Attribute::READONLY)
        .property(js_string!("onload"), JsValue::null(), Attribute::all())
        .property(js_string!("onerror"), JsValue::null(), Attribute::all())
        .property(
            js_string!("onreadystatechange"),
            JsValue::null(),
            Attribute::all(),
        )
        .accessor(
            js_string!("readyState"),
            Some(ready_state_getter),
            None,
            Attribute::all(),
        )
        .accessor(
            js_string!("status"),
            Some(status_getter),
            None,
            Attribute::all(),
        )
        .accessor(
            js_string!("responseText"),
            Some(response_text_getter),
            None,
            Attribute::all(),
        )
        .function(
            NativeFunction::from_fn_ptr(move |this, args, ctx| {
                let Some(id) = xhr_id(this, ctx) else {
                    return Ok(JsValue::undefined());
                };
                let method = text(args.first()).trim().to_ascii_uppercase();
                if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Err(JsError::from_opaque(JsValue::from(js_string!(
                        "SyntaxError: not a valid HTTP method"
                    ))));
                }
                let page_url = PAGE_URL.with(|page| page.borrow().clone());
                let url = match scope_url(&page_url, &text(args.get(1))) {
                    Ok(url) => url,
                    Err(message) => {
                        return Err(JsError::from_opaque(JsValue::from(js_string!(message))));
                    }
                };
                with_state(id, |state| {
                    *state = XhrState::unsent();
                    state.phase = Phase::Opened;
                    state.method = method;
                    state.url = url;
                });
                Ok(JsValue::undefined())
            }),
            js_string!("open"),
            2,
        )
        .function(
            NativeFunction::from_fn_ptr(|this, args, ctx| {
                let Some(id) = xhr_id(this, ctx) else {
                    return Ok(JsValue::undefined());
                };
                let opened = with_state(id, |state| state.phase == Phase::Opened)
                    .unwrap_or(false);
                if !opened {
                    return Err(JsError::from_opaque(JsValue::from(js_string!(
                        "InvalidStateError: open() has not been called"
                    ))));
                }
                let name = text(args.first());
                let value = text(args.get(1));
                // Headers the browser sets for the page itself are not the
                // script's to set: a page cannot smuggle a Cookie, a spoofed
                // User-Agent, or a forged Origin through XHR. The Fetch
                // standard makes these forbidden, and silently ignores the
                // attempt rather than throwing.
                if is_forbidden_header(&name) {
                    log::debug!(
                        "ignored a script's attempt to set the forbidden header {name:?}"
                    );
                    return Ok(JsValue::undefined());
                }
                with_state(id, |state| state.headers.push((name, value)));
                Ok(JsValue::undefined())
            }),
            js_string!("setRequestHeader"),
            2,
        )
        .function(
            NativeFunction::from_fn_ptr(|this, args, ctx| {
                let Some(id) = xhr_id(this, ctx) else {
                    return Ok(JsValue::undefined());
                };
                let opened = with_state(id, |state| state.phase == Phase::Opened)
                    .unwrap_or(false);
                if !opened {
                    return Err(JsError::from_opaque(JsValue::from(js_string!(
                        "InvalidStateError: open() has not been called"
                    ))));
                }
                let (method, url, headers) = with_state(id, |state| {
                    state.phase = Phase::Sent;
                    (
                        state.method.clone(),
                        state.url.clone(),
                        state.headers.clone(),
                    )
                })
                .unwrap_or((String::new(), String::new(), Vec::new()));
                let body = args
                    .first()
                    .filter(|value| !value.is_undefined() && !value.is_null())
                    .map(|value| text(Some(value)));
                PENDING.with(|pending| {
                    pending.borrow_mut().push(PendingRequest {
                        id,
                        generation: current_generation(),
                        page_url: PAGE_URL.with(|page| page.borrow().clone()),
                        csp: PAGE_CSP.with(|page| page.borrow().clone()),
                        method,
                        url,
                        headers,
                        body,
                    })
                });
                Ok(JsValue::undefined())
            }),
            js_string!("send"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(|this, _args, ctx| {
                let Some(id) = xhr_id(this, ctx) else {
                    return Ok(JsValue::undefined());
                };
                // A request the window thread has not picked up yet is dropped
                // from the queue; one already in flight is silenced by the
                // `CANCELLED` record when its answer comes back. Either way no
                // event fires, which is what `abort` means.
                PENDING.with(|pending| {
                    pending.borrow_mut().retain(|wanted| wanted.id != id);
                });
                CANCELLED.with(|cancelled| {
                    if !cancelled.borrow().contains(&id) {
                        cancelled.borrow_mut().push(id);
                    }
                });
                with_state(id, |state| *state = XhrState::unsent());
                Ok(JsValue::undefined())
            }),
            js_string!("abort"),
            0,
        )
        .function(
            NativeFunction::from_fn_ptr(|this, _args, ctx| {
                let headers = xhr_id(this, ctx)
                    .and_then(|id| with_state(id, |state| state.response_headers.clone()))
                    .unwrap_or_default();
                Ok(JsValue::from(js_string!(headers)))
            }),
            js_string!("getAllResponseHeaders"),
            0,
        )
        .build()
}

/// Deliver one answer to the page's handle for it.
///
/// The state is recorded first, so a handler that reads `status` or
/// `responseText` sees the finished request, then `onreadystatechange` and the
/// load or error handler fire.
///
/// An answer for a request the previous document made is dropped: the page
/// that asked for it is gone, and its handlers must not run against this one.
pub fn deliver(context: &mut Context, result: &XhrResult) {
    if result.generation != current_generation() {
        log::debug!(
            "dropping an XMLHttpRequest answer from a page generation this is not (id {})",
            result.id
        );
        return;
    }
    let cancelled = CANCELLED.with(|cancelled| cancelled.borrow().contains(&result.id));
    if cancelled {
        return;
    }

    let handle = HANDLES.with(|handles| {
        handles
            .borrow()
            .iter()
            .find(|(known, _)| *known == result.id)
            .map(|(_, handle)| handle.clone())
    });
    let Some(handle) = handle else {
        return;
    };

    with_state(result.id, |state| {
        state.phase = Phase::Done;
        state.status = result.status;
        state.response_text = result.text.clone();
        state.response_headers = result.headers.clone();
    });

    let ready = event_with(context, "readystatechange");
    fire(context, &handle, "onreadystatechange", &ready);
    // A `readystatechange` handler may have queued a microtask; run it before
    // the load handler fires, so the page sees microtasks drain between the
    // two phases, the way the event loop would.
    context.run_jobs();
    let (kind, name) = if result.ok { ("load", "onload") } else { ("error", "onerror") };
    let done = event_with(context, kind);
    fire(context, &handle, name, &done);

    // An `async` handler suspends at its first `await`, leaving the
    // continuation as a job; it must run while this delivery is still on the
    // frame clock, not linger until some other script happens to drain.
    context.run_jobs();
}

fn fire(context: &mut Context, handle: &JsObject, property: &str, event: &JsValue) {
    if let Ok(handler) = handle.get(js_string!(property.to_string()), context)
        && let Some(callable) = handler.as_callable()
        && let Err(error) =
            callable.call(&JsValue::from(handle.clone()), std::slice::from_ref(event), context)
    {
        log::warn!("an XMLHttpRequest handler threw: {error}");
    }
}

/// The event object a handler is called with.
fn event_with(context: &mut Context, kind: &str) -> JsValue {
    JsValue::from(
        ObjectInitializer::new(context)
            .property(js_string!("type"), js_string!(kind.to_string()), Attribute::all())
            .build(),
    )
}

fn text(value: Option<&JsValue>) -> String {
    value
        .map(|value| match value.as_string() {
            Some(string) => string.to_std_string_escaped(),
            None => value.display().to_string(),
        })
        .unwrap_or_default()
}

fn xhr_id(this: &JsValue, ctx: &mut Context) -> Option<XhrId> {
    this.as_object()?
        .get(js_string!("__xhr_id"), ctx)
        .ok()?
        .as_number()
        .map(|number| number as XhrId)
}

/// Send one request on the tokio runtime and report what came back.
///
/// Runs on the runtime, never on the window thread: the answer reaches the
/// page through the channel the window thread drains on its frame clock.
pub async fn perform(request: PendingRequest, tx: std::sync::mpsc::Sender<XhrResult>) {
    let result = fetch_with_scopes(request).await;
    let _ = tx.send(result);
}

/// The fetch itself: every hop scoped, the answer gated by CORS.
///
/// Redirects are walked here rather than by the HTTP client, because a hop
/// the page never asked for must not pass unexamined: each one goes through
/// the same checks the document's own request did.
async fn fetch_with_scopes(request: PendingRequest) -> XhrResult {
    let id = request.id;
    let generation = request.generation;
    let default_csp = Csp::default();
    let csp = request.csp.as_ref().unwrap_or(&default_csp);
    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .unwrap_or(reqwest::Method::GET);

    // The first URL was already scoped when `open` ran; each redirect hop
    // gets the same treatment here.
    let mut url = request.url.clone();
    let mut hops = 0usize;
    let response = loop {
        // Every hop rides the jar-less client: a client that carries the
        // jar saves every `Set-Cookie` during the request itself,
        // including from an answer this request must refuse. XHR always
        // carries credentials, so the jar is handled by hand instead —
        // the hop's `Cookie` header is taken from it here, and an
        // answer's `Set-Cookie` is saved below only once that hop's
        // share check passed.
        let client = crate::network::jarless_client_for(&url);
        let mut builder = client.request(method.clone(), &url).timeout(REQUEST_TIMEOUT);
        // A cross-origin request names the page's origin, as a browser's
        // does. An opaque origin (a `null` page) sends nothing.
        if !same_origin(&request.page_url, &url) {
            if let Some(origin) = Origin::parse(&request.page_url) {
                builder = builder.header(reqwest::header::ORIGIN, origin.serialize());
            }
        }
        // What the jar holds for this URL, or nothing: domain, path,
        // `Secure` and expiry are the jar's own rules to apply. XHR always
        // carries credentials, so every hop takes the header.
        if let Some(header) = crate::network::cookie_header(&url) {
            builder = builder.header(reqwest::header::COOKIE, header);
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
                // XHR always carries credentials, so the answer must name
                // this origin exactly — `*` is refused, as in a browser.
                let allow_origin = response
                    .headers()
                    .get("access-control-allow-origin")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                if cors_allows(&request.page_url, &url, allow_origin.as_deref()) {
                    save_hop_cookies(&response, &url);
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
                            Ok(next) => url = next,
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

    let status = response.status().as_u16();
    let headers = response.headers();

    // The share check ran on this answer inside the hop loop, like every
    // other hop's. What is left is the shape the page reads.

    // `getAllResponseHeaders` hides the forbidden names, `Set-Cookie`
    // among them: a page reads its own cookies through the jar.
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
            XhrResult {
                id,
                generation,
                ok: true,
                status,
                headers: header_text,
                text,
            }
        }
        Err(error) => {
            log::warn!("reading the XMLHttpRequest body failed: {error}");
            XhrResult {
                id,
                generation,
                ok: false,
                status,
                headers: header_text,
                text: String::new(),
            }
        }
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

/// Save a hop's `Set-Cookie` answers into the shared jar.
///
/// Only called once that hop's share check passed: an answer a request
/// must not read must not change the jar either — that is how a
/// CORS-refused response used to reach it. The jar-less clients every hop
/// rides save nothing themselves, so this is the one place the jar is
/// touched, and per hop, so a later hop's request sees what an earlier
/// hop's answer set.
fn save_hop_cookies(response: &reqwest::Response, url: &str) {
    crate::network::save_cookie_header(response, url);
}

/// What the page sees when a request never produced a usable answer: a
/// network error, status 0, nothing readable — as in a browser.
fn network_error(id: XhrId, generation: u64, reason: &str) -> XhrResult {
    log::warn!("XMLHttpRequest failed: {reason}");
    XhrResult {
        id,
        generation,
        ok: false,
        status: 0,
        headers: String::new(),
        text: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;

    /// A test page that clears the request tables when it is dropped.
    ///
    /// Every parked handle object is a `JsObject` into the page's boa
    /// context, and the context owns the GC heap those handles point at.
    /// Dropping the page frees that heap, so the handles must be released
    /// while the context is still alive. `Drop::drop` runs before the `page`
    /// field is dropped — exactly that point — so the tables are cleared on
    /// live GC boxes instead of on freed memory.
    ///
    /// Without this the handles outlive the heap and their eventual release
    /// decrements freed memory: a use-after-free that only faults when the
    /// recycled bytes happen to read as a zero ref-count, which is why it
    /// surfaced as a rare, order-dependent panic between tests.
    struct TestPage {
        page: Page,
    }

    impl std::ops::Deref for TestPage {
        type Target = Page;
        fn deref(&self) -> &Page {
            &self.page
        }
    }

    impl std::ops::DerefMut for TestPage {
        fn deref_mut(&mut self) -> &mut Page {
            &mut self.page
        }
    }

    impl Drop for TestPage {
        fn drop(&mut self) {
            reset();
        }
    }

    /// A page at `url` with the script run.
    ///
    /// The returned [`TestPage`] clears the request tables on drop, while its
    /// context is still alive, so no parked handle outlives the GC heap.
    fn page_at(url: &str, script: &str) -> TestPage {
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
        TestPage { page }
    }

    fn attribute(page: &Page, name: &str) -> Option<String> {
        page.arena
            .find_by_id("out")
            .and_then(|node| page.arena.get_attribute(node, name))
    }

    #[test]
    fn the_constructor_and_its_constants_exist() {
        let page = page_at(
            "https://example.test/",
            "document.getElementById('out').setAttribute('data-t', typeof XMLHttpRequest + ' ' + XMLHttpRequest.DONE);",
        );
        assert_eq!(
            attribute(&page, "data-t"),
            Some("function 4".to_string())
        );
    }

    #[test]
    fn a_new_request_is_unsent_and_open_makes_it_opened() {
        let page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             document.getElementById('out').setAttribute('data-new', String(xhr.readyState));
             var xhr2 = new XMLHttpRequest();
             xhr2.open('GET', 'https://example.test/page');
             document.getElementById('out').setAttribute('data-opened', String(xhr2.readyState));",
        );
        assert_eq!(attribute(&page, "data-new"), Some("0".to_string()));
        assert_eq!(attribute(&page, "data-opened"), Some("1".to_string()));
    }

    #[test]
    fn open_resolves_relative_urls_against_the_page() {
        let page = page_at(
            "https://example.test/dir/page.html",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'data.html');
             document.getElementById('out').setAttribute('data-ok', 'yes');",
        );
        assert_eq!(attribute(&page, "data-ok"), Some("yes".to_string()));
        let url = STATES.with(|states| {
            states
                .borrow()
                .iter()
                .find(|(_, state)| state.method == "GET")
                .map(|(_, state)| state.url.clone())
                .unwrap_or_default()
        });
        assert_eq!(url, "https://example.test/dir/data.html");
    }

    #[test]
    fn internal_pages_cannot_be_fetched() {
        let page = page_at(
            "https://example.test/",
            "try { var xhr = new XMLHttpRequest(); xhr.open('GET', 'aruto://newtab');
             document.getElementById('out').setAttribute('data-r', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-r', 'threw'); }",
        );
        assert_eq!(attribute(&page, "data-r"), Some("threw".to_string()));
    }

    #[test]
    fn mixed_content_is_blocked() {
        let page = page_at(
            "https://example.test/",
            "try { var xhr = new XMLHttpRequest(); xhr.open('GET', 'http://example.test/x');
             document.getElementById('out').setAttribute('data-r', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-r', 'threw'); }",
        );
        assert_eq!(attribute(&page, "data-r"), Some("threw".to_string()));
    }

    #[test]
    fn send_queues_the_request_for_the_window_thread() {
        let page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('POST', 'https://example.test/x');
             xhr.setRequestHeader('X-Test', '1');
             xhr.send('body');",
        );
        let pending = take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].method, "POST");
        assert_eq!(pending[0].url, "https://example.test/x");
        assert_eq!(
            pending[0].headers,
            vec![("X-Test".to_string(), "1".to_string())]
        );
        assert_eq!(pending[0].body.as_deref(), Some("body"));
    }

    #[test]
    fn send_without_open_throws() {
        let page = page_at(
            "https://example.test/",
            "try { var xhr = new XMLHttpRequest(); xhr.send();
             document.getElementById('out').setAttribute('data-r', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-r', 'threw'); }",
        );
        assert_eq!(attribute(&page, "data-r"), Some("threw".to_string()));
        assert!(take_pending().is_empty());
    }

    #[test]
    fn abort_silences_a_queued_request() {
        let page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/x');
             xhr.send();
             xhr.abort();
             document.getElementById('out').setAttribute('data-state', String(xhr.readyState));",
        );
        assert!(take_pending().is_empty());
        assert_eq!(attribute(&page, "data-state"), Some("0".to_string()));
    }

    #[test]
    fn deliver_records_the_answer_and_fires_the_handlers() {
        let mut page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/x');
             xhr.onload = function () {
                 document.getElementById('out').setAttribute(
                     'data-said', 'load ' + xhr.status + ' ' + xhr.responseText);
             };
             xhr.send();",
        );
        let id = take_pending()[0].id;
        page.deliver_xhr_result(&XhrResult {
            id,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: "content-type: text/plain\r\n".to_string(),
            text: "hello".to_string(),
        });
        assert_eq!(
            attribute(&page, "data-said"),
            Some("load 200 hello".to_string())
        );
    }

    #[test]
    fn deliver_skips_aborted_requests() {
        let mut page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/x');
             xhr.onload = function () {
                 document.getElementById('out').setAttribute('data-said', 'load');
             };
             xhr.send();
             xhr.abort();",
        );
        let id = STATES.with(|states| {
            states.borrow().first().map(|(id, _)| *id).unwrap_or(0)
        });
        page.deliver_xhr_result(&XhrResult {
            id,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: String::new(),
            text: "hello".to_string(),
        });
        assert_eq!(attribute(&page, "data-said"), None);
    }

    #[test]
    fn an_answer_for_a_request_the_page_never_made_is_harmless() {
        let mut page = page_at("https://example.test/", "");
        page.deliver_xhr_result(&XhrResult {
            id: 404,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: String::new(),
            text: "nobody".to_string(),
        });
        assert_eq!(attribute(&page, "data-said"), None);
    }

    #[tokio::test]
    async fn perform_fetches_from_a_local_server() {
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
            let body = b"xhr ok";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            socket.write_all(body).await.expect("write");
            socket.flush().await.expect("flush");
            String::from_utf8_lossy(&request).into_owned()
        });

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingRequest {
                id: 1,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![("x-test".to_string(), "1".to_string())],
                body: None,
                page_url: format!("http://{addr}/"),
                csp: None,
            },
            tx,
        )
        .await;

        let result = rx.try_recv().expect("a result");
        assert!(result.ok);
        assert_eq!(result.status, 200);
        assert_eq!(result.text, "xhr ok");
        assert!(result.headers.to_ascii_lowercase().contains("content-type"));

        let request_text = server.await.expect("server task");
        assert!(request_text.starts_with("GET /"));
        assert!(request_text.to_ascii_lowercase().contains("x-test: 1"));
    }

    #[test]
    fn a_script_cannot_set_the_headers_browsers_reserve() {
        let page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/x');
             xhr.setRequestHeader('Cookie', 'secret=1');
             xhr.setRequestHeader('User-Agent', 'not-a-browser');
             xhr.setRequestHeader('Referer', 'https://elsewhere.test/');
             xhr.setRequestHeader('Origin', 'https://elsewhere.test');
             xhr.setRequestHeader('Sec-WebSocket-Key', 'whatever');
             xhr.setRequestHeader('X-Test', '1');
             xhr.send();
             document.getElementById('out').setAttribute('data-ok', 'yes');",
        );
        // The forbidden attempts are ignored, not thrown: the script runs
        // to its end, and only its own header reaches the request.
        assert_eq!(attribute(&page, "data-ok"), Some("yes".to_string()));
        let pending = take_pending();
        assert_eq!(
            pending[0].headers,
            vec![("X-Test".to_string(), "1".to_string())]
        );
    }

    #[test]
    fn a_connect_src_policy_blocks_a_fetch() {
        reset();
        set_page_url("https://example.test/");
        let mut page = TestPage {
            page: Page::new(
                "<html><body><div id='out'></div></body></html>",
                "",
                800.0,
                600.0,
            ),
        };
        page.page_url = "https://example.test/".to_string();
        // The policy travels with the document: `make_active` copies it into
        // the XHR scope before any script runs.
        page.csp = Csp::parse(&["connect-src 'none'".to_string()]);
        page.eval_script(
            "try { var xhr = new XMLHttpRequest(); xhr.open('GET', 'https://example.test/x');
             document.getElementById('out').setAttribute('data-r', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-r', 'threw'); }",
        );
        assert_eq!(attribute(&page, "data-r"), Some("threw".to_string()));
        set_page_csp(None);
    }

    #[test]
    fn an_answer_from_a_previous_page_generation_is_dropped() {
        // The generation this thread had before the page below was set up.
        let previous = current_generation();
        let mut page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/x');
             xhr.onload = function () {
                 document.getElementById('out').setAttribute('data-said', 'load');
             };
             xhr.send();",
        );
        let pending = take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].generation, current_generation());
        assert_ne!(pending[0].generation, previous);

        // An answer that was already on its way when the page was left
        // carries the old generation: delivery must drop it, not fire it
        // against this document.
        page.deliver_xhr_result(&XhrResult {
            id: pending[0].id,
            generation: previous,
            ok: true,
            status: 200,
            headers: String::new(),
            text: "stale".to_string(),
        });
        assert_eq!(attribute(&page, "data-said"), None);

        // The drop was the generation, not a missing handle: the current
        // generation still gets through.
        page.deliver_xhr_result(&XhrResult {
            id: pending[0].id,
            generation: current_generation(),
            ok: true,
            status: 200,
            headers: String::new(),
            text: "fresh".to_string(),
        });
        assert_eq!(attribute(&page, "data-said"), Some("load".to_string()));
    }

    #[test]
    fn a_new_documents_inline_script_runs_under_the_new_documents_own_scope() {
        // The order app.rs follows when it loads a new document: reset
        // everything the previous document left, then stamp the new
        // document's URL and CSP *before* construction, and pass the URL
        // into the constructor as well.
        // Construction's Stage 1.5 runs the document's inline scripts, so
        // they must see the new document's scope — not the old document's,
        // not the empty one the reset leaves behind.
        crate::js::timers::reset();
        reset();
        crate::js::websocket::reset();
        crate::js::dom::set_page_url("");

        let csp = Csp::parse(&["script-src 'unsafe-inline'; connect-src 'self'".to_string()]);
        let new_url = "https://freshdoc.test/page.html";
        set_page_url(new_url);
        set_page_csp(Some(&csp));
        crate::js::websocket::set_page_url(new_url);
        crate::js::dom::set_page_url(new_url);

        // Seed the shared cookie jar: one cookie for the new document's
        // origin and one for somewhere else. The inline script's
        // `document.cookie` must show only the first.
        let jar = crate::network::cookie_jar();
        jar.add_cookie_str(
            "freshdoc_seen=yes; Path=/",
            &reqwest::Url::parse(new_url).expect("a valid URL"),
        );
        jar.add_cookie_str(
            "elsewhere_seen=no; Path=/",
            &reqwest::Url::parse("https://elsewhere.test/").expect("a valid URL"),
        );

        let html = "<html><body><div id='out'></div>
            <script>
                var out = document.getElementById('out');
                try {
                    var xhr = new XMLHttpRequest();
                    xhr.open('GET', 'api/data');
                    xhr.send();
                } catch (e) {
                    out.setAttribute('data-same-blocked', 'yes');
                }
                try {
                    var other = new XMLHttpRequest();
                    other.open('GET', 'https://elsewhere.test/x');
                    other.send();
                } catch (e) {
                    out.setAttribute('data-cross-blocked', 'yes');
                }
                out.setAttribute('data-cookie', document.cookie);
            </script>
            </body></html>";

        let page = TestPage {
            page: Page::new_with_csp(html, "", new_url, 800.0, 600.0, &csp),
        };

        // The inline XHR resolved against the *new* document's URL, and it
        // went out carrying the new document's URL and CSP.
        let pending = take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].page_url, new_url);
        assert_eq!(pending[0].url, "https://freshdoc.test/api/data");
        assert!(pending[0].csp.is_some());

        // The new document's CSP governed the inline script's fetches: the
        // same-origin connect was allowed, the cross-origin one was blocked
        // at open(). Neither would happen under the empty default policy.
        assert_eq!(attribute(&page, "data-same-blocked"), None);
        assert_eq!(
            attribute(&page, "data-cross-blocked"),
            Some("yes".to_string())
        );

        // The cookie read saw the new document's jar scope only.
        let cookie = attribute(&page, "data-cookie").unwrap_or_default();
        assert!(
            cookie.contains("freshdoc_seen=yes"),
            "the inline script must see its own document's cookies, got: {cookie:?}"
        );
        assert!(
            !cookie.contains("elsewhere_seen"),
            "the inline script must not see another origin's cookies, got: {cookie:?}"
        );
    }

    #[test]
    fn the_page_ready_handlers_see_the_new_documents_url() {
        // The order app.rs follows when it loads a new document: reset
        // everything the previous document left, stamp the new document's
        // URL and CSP before construction, and pass the URL into the
        // constructor. `fire_load_events` runs at the end of construction,
        // and the handlers it fires must see the *new* document's scope —
        // not the empty one the reset leaves behind.
        crate::js::timers::reset();
        reset();
        crate::js::websocket::reset();
        crate::js::dom::set_page_url("");

        let csp = Csp::parse(&["script-src 'unsafe-inline'; connect-src 'self'".to_string()]);
        let new_url = "https://loadhandler.test/page.html";
        set_page_url(new_url);
        set_page_csp(Some(&csp));
        crate::js::websocket::set_page_url(new_url);
        crate::js::dom::set_page_url(new_url);

        // Seed the shared cookie jar: one cookie for the new document's
        // origin and one for somewhere else. The handlers' `document.cookie`
        // must show only the first.
        let jar = crate::network::cookie_jar();
        jar.add_cookie_str(
            "load_seen=yes; Path=/",
            &reqwest::Url::parse(new_url).expect("a valid URL"),
        );
        jar.add_cookie_str(
            "elsewhere_seen=no; Path=/",
            &reqwest::Url::parse("https://elsewhere.test/").expect("a valid URL"),
        );

        let html = "<html><body><div id='out'></div>
            <script>
                var out = document.getElementById('out');
                document.addEventListener('DOMContentLoaded', function () {
                    out.setAttribute('data-dcl-fired', 'yes');
                    out.setAttribute('data-dcl-cookie', document.cookie);
                    try {
                        var dclXhr = new XMLHttpRequest();
                        dclXhr.open('GET', 'api/dcl');
                        dclXhr.send();
                    } catch (e) {
                        out.setAttribute('data-dcl-xhr-blocked', 'yes');
                    }
                });
                window.addEventListener('load', function () {
                    out.setAttribute('data-load-fired', 'yes');
                    out.setAttribute('data-load-cookie', document.cookie);
                    try {
                        var loadXhr = new XMLHttpRequest();
                        loadXhr.open('GET', 'api/load');
                        loadXhr.send();
                    } catch (e) {
                        out.setAttribute('data-load-xhr-blocked', 'yes');
                    }
                });
            </script>
            </body></html>";

        let page = TestPage {
            page: Page::new_with_csp(html, "", new_url, 800.0, 600.0, &csp),
        };

        // Both page-ready events fired.
        assert_eq!(
            attribute(&page, "data-dcl-fired"),
            Some("yes".to_string())
        );
        assert_eq!(attribute(&page, "data-load-fired"), Some("yes".to_string()));

        // Each handler's cookie read saw the new document's jar scope only:
        // under an empty document URL it would have seen nothing at all.
        let dcl_cookie = attribute(&page, "data-dcl-cookie").unwrap_or_default();
        assert!(
            dcl_cookie.contains("load_seen=yes"),
            "the DOMContentLoaded handler must see its own document's cookies, got: {dcl_cookie:?}"
        );
        assert!(
            !dcl_cookie.contains("elsewhere_seen"),
            "the DOMContentLoaded handler must not see another origin's cookies, got: {dcl_cookie:?}"
        );
        let load_cookie = attribute(&page, "data-load-cookie").unwrap_or_default();
        assert!(
            load_cookie.contains("load_seen=yes"),
            "the load handler must see its own document's cookies, got: {load_cookie:?}"
        );
        assert!(
            !load_cookie.contains("elsewhere_seen"),
            "the load handler must not see another origin's cookies, got: {load_cookie:?}"
        );

        // The same-origin XHRs both handlers sent resolved against the new
        // document's URL — not the empty one — and neither was blocked.
        assert_eq!(attribute(&page, "data-dcl-xhr-blocked"), None);
        assert_eq!(attribute(&page, "data-load-xhr-blocked"), None);
        let pending = take_pending();
        assert_eq!(pending.len(), 2);
        assert!(
            pending
                .iter()
                .all(|request| request.page_url == new_url),
            "both handlers' requests must carry the new document's URL, got: {:?}",
            pending.iter().map(|r| &r.page_url).collect::<Vec<_>>()
        );
        let urls: Vec<&str> = pending.iter().map(|r| r.url.as_str()).collect();
        assert!(urls.contains(&"https://loadhandler.test/api/dcl"));
        assert!(urls.contains(&"https://loadhandler.test/api/load"));
    }

    #[test]
    fn xhr_ids_keep_climbing_across_pages() {
        // Both pages stay alive while their requests are taken: the queued
        // handles point into each page's GC heap, so the heap must outlive
        // the take. Dropping a page now clears the tables on drop, which
        // would empty the queue before `take_pending` saw it.
        let _first_page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/x');
             xhr.send();",
        );
        let first = take_pending()[0].id;

        let _second_page = page_at(
            "https://example.test/",
            "var xhr = new XMLHttpRequest();
             xhr.open('GET', 'https://example.test/y');
             xhr.send();",
        );
        let second = take_pending()[0].id;

        // `reset` deliberately leaves the id counter alone: a stale handle
        // from the previous document cannot collide with this one's first
        // request.
        assert!(second > first);
    }

    /// One request served once: the request text comes back for inspection.
    async fn serve_once(listener: tokio::net::TcpListener, extra_headers: &str) -> String {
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
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n{extra_headers}content-length: {}\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.expect("write");
        socket.write_all(body).await.expect("write");
        socket.flush().await.expect("flush");
        String::from_utf8_lossy(&request).into_owned()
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

        // The named server also sets a cookie: `getAllResponseHeaders`
        // must not expose it. The wildcard server does too — the point is
        // that a credentialed request demands an exact share, so `*` is
        // refused: XHR always carries credentials.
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
            PendingRequest {
                id: 1,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{named_addr}/"),
                headers: vec![],
                body: None,
                page_url: page_url.to_string(),
                csp: None,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(result.ok);
        assert_eq!(result.status, 200);
        assert_eq!(result.text, "the answer");
        assert!(result.headers.to_ascii_lowercase().contains("content-type"));
        assert!(
            !result.headers.to_ascii_lowercase().contains("set-cookie"),
            "Set-Cookie must stay out of getAllResponseHeaders"
        );

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingRequest {
                id: 2,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{wildcard_addr}/"),
                headers: vec![],
                body: None,
                page_url: page_url.to_string(),
                csp: None,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "the request carried cookies, so a `*` share is a network error"
        );
        assert_eq!(result.status, 0);
        assert_eq!(result.text, "");

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingRequest {
                id: 3,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{quiet_addr}/"),
                headers: vec![],
                body: None,
                page_url: page_url.to_string(),
                csp: None,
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
            PendingRequest {
                id: 1,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                page_url: format!("http://{first_addr}/"),
                csp: Some(Csp::parse(&["connect-src 'self'".to_string()])),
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

        redirect_server.await.expect("redirect server");
    }

    #[tokio::test]
    async fn a_refused_cross_origin_answer_leaves_no_cookie_in_the_jar() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let server = tokio::spawn(serve_once(
            listener,
            "set-cookie: d_refused=no; Path=/\r\n",
        ));

        // XHR always carries credentials, so the jar's cookie for the
        // destination rides out by hand. The answer names no share, so the
        // CORS gate refuses it — and the answer's `Set-Cookie` must not
        // reach the jar either: a hop rides the jar-less client, and the
        // jar is touched only once a hop's share check passed. The seeded
        // cookie must survive untouched, which is what tells "the jar was
        // left alone" apart from "the jar was emptied".
        let target = reqwest::Url::parse(&format!("http://{addr}/")).expect("a valid URL");
        crate::network::cookie_jar().add_cookie_str("c_seeded_kept=yes; Path=/", &target);

        let (tx, rx) = std::sync::mpsc::channel();
        perform(
            PendingRequest {
                id: 1,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![],
                body: None,
                page_url: "http://example.test/".to_string(),
                csp: None,
            },
            tx,
        )
        .await;
        let result = rx.try_recv().expect("a result");
        assert!(
            !result.ok,
            "a cross-origin answer with no share is a network error"
        );
        assert_eq!(result.status, 0);
        assert_eq!(result.text, "", "a refused answer exposes no body");

        let request = server.await.expect("server");
        assert!(
            request.to_ascii_lowercase().contains("get /"),
            "the refused request must still have gone out"
        );
        assert!(
            request.to_ascii_lowercase().contains("cookie:"),
            "an XHR request always carries the jar, seeded or not"
        );
        let jar_cookies = crate::network::cookie_jar().document_cookie(&target);
        assert!(
            !jar_cookies.contains("d_refused"),
            "a refused answer's Set-Cookie must not reach the jar"
        );
        assert!(
            jar_cookies.contains("c_seeded_kept"),
            "the jar's own cookie must survive a refused answer untouched"
        );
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
        // URL would have followed through and read it. XHR always carries
        // credentials, so even a `*` answer would be refused here; the
        // absent header makes the hop unshared under any rule.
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
            PendingRequest {
                id: 1,
                generation: current_generation(),
                method: "GET".to_string(),
                url: format!("http://{first_addr}/start"),
                headers: vec![],
                body: None,
                page_url: format!("http://{first_addr}/"),
                csp: None,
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

        // Both servers were reached: the hop went out and its answer is
        // what the gate judged, not a refusal before the send.
        first_server.await.expect("first server");
        second_server.await.expect("second server");
    }
}