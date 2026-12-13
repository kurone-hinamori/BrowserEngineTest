//! `XMLHttpRequest`, as a page sees it.
//!
//! The object a page holds is a handle: an id, its state, and the handlers it
//! has been given. The request itself belongs to the window thread, which hands
//! it to the shared HTTP client on the tokio runtime; the answer comes back on
//! the frame clock, never in the middle of a script that is already running.
//! This is the same division [`super::websocket`] makes, for the same reason.
//!
//! The request goes through [`crate::network::client_for`], so it carries the
//! browser's standard headers, shares the process-wide cookie jar, honours
//! certificate exceptions, and follows the same redirect limit as every other
//! fetch. Nothing here is a way around a site: the URL scoping rules are the
//! same ones the rest of the network layer applies.

use std::cell::RefCell;
use std::time::Duration;

use boa_engine::{
    Context, JsError, JsResult, JsValue, NativeFunction, js_string,
    object::{FunctionObjectBuilder, JsObject, ObjectInitializer},
    property::Attribute,
};

use crate::network::security::{MixedContent, ResourceKind, check_mixed_content};

/// How long one request may take before it is failed, the same patience
/// [`crate::network::fetch_cors`] gives a subresource.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

pub type XhrId = u32;

/// One request a page has asked to send, waiting for the window thread.
#[derive(Debug, Clone)]
pub struct PendingRequest {
    pub id: XhrId,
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
}

/// Tell the bindings which document is running.
pub fn set_page_url(url: &str) {
    PAGE_URL.with(|page| *page.borrow_mut() = url.to_string());
}

/// Take the requests a script has asked to send.
pub fn take_pending() -> Vec<PendingRequest> {
    PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// Forget every request, as leaving a page does.
pub fn reset() {
    STATES.with(|states| states.borrow_mut().clear());
    PENDING.with(|pending| pending.borrow_mut().clear());
    CANCELLED.with(|cancelled| cancelled.borrow_mut().clear());
    HANDLES.with(|handles| handles.borrow_mut().clear());
    NEXT_ID.with(|next| *next.borrow_mut() = 1);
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

/// Whether this document may fetch this URL, and what URL to fetch instead.
///
/// The same rules the rest of the network layer applies: no internal pages,
/// and no plaintext request from a secure document.
fn scope_url(page_url: &str, requested: &str) -> Result<String, String> {
    if !is_absolute(requested) && page_url.is_empty() {
        return Err("SyntaxError: a relative URL needs a document to resolve against".to_string());
    }
    let resolved = crate::network::resolve_url(page_url, requested);

    if resolved.starts_with(crate::network::INTERNAL_SCHEME) {
        return Err(format!(
            "SecurityError: {} is not a URL this document may fetch",
            requested
        ));
    }
    // Only http and https cross the network from here; `data:` and anything
    // else is refused rather than given to the HTTP client.
    if crate::network::security::Origin::parse(&resolved).is_none() {
        return Err(format!(
            "SecurityError: {} is not a URL this document may fetch",
            requested
        ));
    }

    match check_mixed_content(page_url, &resolved, ResourceKind::Script) {
        MixedContent::Allowed => Ok(resolved),
        MixedContent::Upgrade(upgraded) => Ok(upgraded),
        MixedContent::Blocked => Err(format!(
            "SecurityError: {} was blocked as mixed content",
            requested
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
pub fn deliver(context: &mut Context, result: &XhrResult) {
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
    let (kind, name) = if result.ok { ("load", "onload") } else { ("error", "onerror") };
    let done = event_with(context, kind);
    fire(context, &handle, name, &done);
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
    let client = crate::network::client_for(&request.url);
    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .unwrap_or(reqwest::Method::GET);
    let mut builder = client.request(method, &request.url).timeout(REQUEST_TIMEOUT);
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

    let result = match builder.send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            let headers = response.headers();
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
                        id: request.id,
                        ok: true,
                        status,
                        headers: header_text,
                        text,
                    }
                }
                Err(error) => {
                    log::warn!("reading the XMLHttpRequest body failed: {error}");
                    XhrResult {
                        id: request.id,
                        ok: false,
                        status,
                        headers: header_text,
                        text: String::new(),
                    }
                }
            }
        }
        Err(error) => {
            log::warn!("XMLHttpRequest to {} failed: {error}", request.url);
            XhrResult {
                id: request.id,
                ok: false,
                status: 0,
                headers: String::new(),
                text: String::new(),
            }
        }
    };

    // A response may have carried `Set-Cookie`; the jar is process-wide and
    // persists on the same trigger as a page load.
    crate::network::save_cookies();
    let _ = tx.send(result);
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
                method: "GET".to_string(),
                url: format!("http://{addr}/"),
                headers: vec![("x-test".to_string(), "1".to_string())],
                body: None,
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
}