//! `queueMicrotask` — the page's way to schedule a callback after the current
//! script, and the one hook that makes `await` and promise chains work here.
//!
//! Boa resolves promises and `await` continuations as jobs on its job queue,
//! and drains that queue only where the engine says so (`js::execute_script`
//! after evaluating a script, and now after every native callback delivery).
//! `queueMicrotask` puts a callback on that same queue, so a microtask and a
//! promise continuation run in the order they were enqueued — one queue, like
//! the HTML standard says.
//!
//! A callback that throws is logged and swallowed: the job queue boa uses
//! drops every job still waiting when one job fails, and one bad microtask
//! must not take a page's pending promise continuations down with it.

use boa_engine::{
    job::NativeJob, Context, JsError, JsNativeError, JsResult, JsValue, NativeFunction, js_string,
};

/// Register `queueMicrotask` on the global object and on `window`.
///
/// Both names must resolve to the *same* function object: the standard's
/// `queueMicrotask === window.queueMicrotask` has to hold. So the global
/// registration happens first and its value is read back, instead of
/// building a second function for `window`.
pub fn install(context: &mut Context) -> JsResult<()> {
    let function =
        queue_microtask as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    context.register_global_callable(
        js_string!("queueMicrotask"),
        1,
        NativeFunction::from_fn_ptr(function),
    )?;
    // Read the function back from the global object: `register_global_callable`
    // defines it there, and that very object is what `window` must point at.
    let value = context
        .global_object()
        .get(js_string!("queueMicrotask"), context)?;
    crate::js::dom::set_window_property(context, "queueMicrotask", value);
    Ok(())
}

/// The body of `queueMicrotask(callback)`: enqueue the callback as a job.
///
/// A non-callable argument throws at the call, like the standard says, rather
/// than being discovered when the queue is drained.
fn queue_microtask(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let callback = args
        .first()
        .and_then(|value| value.as_callable())
        .cloned()
        .ok_or_else(|| {
            // A real TypeError, so `instanceof TypeError` and the `name` /
            // `message` properties behave the way a browser's do.
            JsError::from_native(
                JsNativeError::typ()
                    .with_message("queueMicrotask expects a callable argument"),
            )
        })?;

    // The job calls the callback with `undefined` as `this` and no arguments,
    // the way a microtask does. An error inside is logged and turned into a
    // success: a failing job would clear boa's whole job queue, and one bad
    // microtask must not drop the page's other pending jobs.
    let job = NativeJob::new(move |context: &mut Context| {
        match callback.call(&JsValue::undefined(), &[], context) {
            Ok(_) => Ok(JsValue::undefined()),
            Err(error) => {
                // The callback itself threw; nothing of the page's jobs is
                // dropped — the error is swallowed here so the rest of the
                // queue still runs.
                log::warn!("a microtask threw: {error}");
                Ok(JsValue::undefined())
            }
        }
    });
    context.enqueue_job(job);
    Ok(JsValue::undefined())
}

#[cfg(test)]
mod tests {
    use crate::page::Page;

    fn page_with(script: &str) -> Page {
        let mut page = Page::new(
            "<html><body><div id='out'></div></body></html>",
            "",
            800.0,
            600.0,
        );
        page.page_url = "https://example.test/".to_string();
        page.eval_script(script);
        page
    }

    fn attribute(page: &Page, name: &str) -> Option<String> {
        page.arena
            .find_by_id("out")
            .and_then(|node| page.arena.get_attribute(node, name))
    }

    #[test]
    fn queue_microtask_exists_on_the_global_and_on_window() {
        let page = page_with(
            "document.getElementById('out').setAttribute('data-t', \
             [typeof queueMicrotask, typeof window.queueMicrotask].join(' '));",
        );
        assert_eq!(
            attribute(&page, "data-t"),
            Some("function function".to_string())
        );
    }

    /// Both names must be the *same* function object, not two equal ones:
    /// `queueMicrotask === window.queueMicrotask` holds in a browser.
    #[test]
    fn queue_microtask_is_the_same_function_on_the_global_and_on_window() {
        let page = page_with(
            "document.getElementById('out').setAttribute('data-same', \
             String(queueMicrotask === window.queueMicrotask));",
        );
        assert_eq!(
            attribute(&page, "data-same"),
            Some("true".to_string())
        );
    }

    #[test]
    fn the_callback_runs_after_the_current_script() {
        // The attribute write inside the microtask is invisible to the script
        // that scheduled it, and visible once the script is done and the
        // queue has been drained.
        let page = page_with(
            "document.getElementById('out').setAttribute('data-a', 'sync'); \
             queueMicrotask(function () { \
                 document.getElementById('out').setAttribute('data-b', 'micro'); \
             }); \
             document.getElementById('out').setAttribute('data-c', 'after');",
        );
        assert_eq!(attribute(&page, "data-a"), Some("sync".to_string()));
        assert_eq!(attribute(&page, "data-c"), Some("after".to_string()));
        assert_eq!(attribute(&page, "data-b"), Some("micro".to_string()));
    }

    #[test]
    fn microtasks_run_in_the_order_they_were_queued() {
        // Each microtask appends to the same attribute, so the value left
        // behind is the order they ran in.
        let page = page_with(
            "queueMicrotask(function () { \
                 document.getElementById('out').setAttribute('data-o', 'a'); }); \
             queueMicrotask(function () { \
                 var o = document.getElementById('out').getAttribute('data-o'); \
                 document.getElementById('out').setAttribute('data-o', o + 'b'); }); \
             queueMicrotask(function () { \
                 var o = document.getElementById('out').getAttribute('data-o'); \
                 document.getElementById('out').setAttribute('data-o', o + 'c'); });",
        );
        assert_eq!(attribute(&page, "data-o"), Some("abc".to_string()));
    }

    #[test]
    fn a_microtask_and_a_promise_continuation_share_one_queue() {
        // `Promise.resolve().then(...)` on an already-resolved promise
        // enqueues its continuation at once; a microtask queued after it runs
        // after that continuation, and one queued before runs before it —
        // one microtask queue, in enqueue order.
        let page = page_with(
            "var order = []; \
             Promise.resolve().then(function () { order.push('promise'); }); \
             queueMicrotask(function () { order.push('micro-before'); }); \
             queueMicrotask(function () { order.push('micro-after-promise'); \
                 document.getElementById('out').setAttribute('data-o', order.join(',')); });",
        );
        assert_eq!(
            attribute(&page, "data-o"),
            Some("promise,micro-before,micro-after-promise".to_string())
        );
    }

    #[test]
    fn a_non_callable_argument_throws_a_real_type_error() {
        let page = page_with(
            "try { queueMicrotask(42); \
                 document.getElementById('out').setAttribute('data-r', 'no-throw'); \
             } catch (e) { \
                 document.getElementById('out').setAttribute('data-r', \
                     (e instanceof TypeError) + ' ' + e.name + ' ' + e.message); \
             }",
        );
        assert_eq!(
            attribute(&page, "data-r"),
            Some("true TypeError queueMicrotask expects a callable argument".to_string())
        );
    }

    #[test]
    fn a_callback_that_throws_does_not_take_the_queue_down() {
        // The throwing microtask is logged and swallowed; the microtask after
        // it still runs.
        let page = page_with(
            "queueMicrotask(function () { throw new Error('bad microtask'); }); \
             queueMicrotask(function () { \
                 document.getElementById('out').setAttribute('data-o', 'survived'); \
             });",
        );
        assert_eq!(attribute(&page, "data-o"), Some("survived".to_string()));
    }

    #[test]
    fn await_works_after_a_script_has_run() {
        // An async function called from script suspends at its first `await`;
        // the continuation is a job, and draining the job queue after the
        // script is what lets it finish. This is the shape every native
        // callback delivery now follows.
        let page = page_with(
            "async function later() { \
                 await null; \
                 document.getElementById('out').setAttribute('data-o', 'awaited'); \
             } \
             later(); \
             document.getElementById('out').setAttribute('data-sync', 'sync');",
        );
        assert_eq!(attribute(&page, "data-sync"), Some("sync".to_string()));
        assert_eq!(attribute(&page, "data-o"), Some("awaited".to_string()));
    }

    #[test]
    fn an_async_timer_handler_finishes_within_its_delivery() {
        // The handler suspends at its first `await`; the continuation is a
        // job, and the delivery itself must drain the queue, so the page
        // sees the finished handler without any further script running.
        let mut page = page_with(
            "setTimeout(async function () { \
                 await null; \
                 document.getElementById('out').setAttribute('data-o', 'timer-await'); \
             }, 10);",
        );
        let due = crate::js::timers::take_due(
            std::time::Instant::now() + std::time::Duration::from_millis(20),
        );
        assert_eq!(due.len(), 1);
        page.deliver_timer_callback(&due[0]);
        assert_eq!(attribute(&page, "data-o"), Some("timer-await".to_string()));
    }

    #[test]
    fn an_async_xhr_handler_finishes_within_its_delivery() {
        // Same shape for XHR: the `onload` handler's `await` continuation
        // must run while the answer is still being delivered.
        let mut page = page_with(
            "var xhr = new XMLHttpRequest(); \
             xhr.open('GET', 'https://example.test/x'); \
             xhr.onload = async function () { \
                 await null; \
                 document.getElementById('out').setAttribute('data-o', 'xhr-await ' + xhr.status); \
             }; \
             xhr.send();",
        );
        let id = crate::js::xhr::take_pending()[0].id;
        page.deliver_xhr_result(&crate::js::xhr::XhrResult {
            id,
            generation: crate::js::xhr::current_generation(),
            ok: true,
            status: 200,
            headers: String::new(),
            text: String::new(),
        });
        assert_eq!(attribute(&page, "data-o"), Some("xhr-await 200".to_string()));
    }

    #[test]
    fn an_async_websocket_handler_finishes_within_its_delivery() {
        // And for WebSocket: an `onmessage` handler that awaits must have
        // its continuation run by the delivery itself.
        let mut page = Page::new(
            "<html><body><div id='out'></div></body></html>",
            "",
            800.0,
            600.0,
        );
        page.page_url = "http://example.test/".to_string();
        page.eval_script(
            "var s = new WebSocket('ws://example.test/live'); \
             s.onmessage = async function (e) { \
                 await null; \
                 document.getElementById('out').setAttribute('data-o', 'socket-await ' + e.data); \
             };",
        );
        let id = crate::js::websocket::take_requested()[0].id;
        crate::js::websocket::set_ready_state(id, crate::network::websocket::ReadyState::Open);
        page.deliver_socket_event(
            id,
            &crate::network::websocket::SocketEvent::Message("hi".to_string()),
        );
        assert_eq!(attribute(&page, "data-o"), Some("socket-await hi".to_string()));
    }
}