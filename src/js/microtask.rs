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

    /// A page that clears the native-callback registries (timers, XHR,
    /// WebSocket) on drop, while its context is still alive.
    ///
    /// The same shape as the `TestPage` in each of those modules' own test
    /// suites: a parked handle must not outlive the GC heap, or its eventual
    /// release decrements freed memory — a use-after-free that only faults
    /// when the recycled bytes happen to read as a zero ref-count, which is
    /// why it surfaces as a rare, order-dependent panic between tests.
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
            crate::js::timers::reset();
            crate::js::xhr::reset();
            crate::js::websocket::reset();
        }
    }

    /// A page at `url` with the script run.
    ///
    /// The registries are process-global, so `page_at` clears them before
    /// building the page too: a test must never inherit handles left
    /// behind by an earlier one. The returned [`TestPage`] clears them
    /// again on drop, while its context is still alive, so no parked
    /// handle outlives the GC heap.
    fn page_at(url: &str, script: &str) -> TestPage {
        crate::js::timers::reset();
        crate::js::xhr::reset();
        crate::js::websocket::reset();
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

    fn page_with(script: &str) -> TestPage {
        page_at("https://example.test/", script)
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
        let mut page = page_at(
            "http://example.test/",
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

    #[test]
    fn a_microtask_that_queues_more_microtasks_drains_them_all() {
        // A microtask that enqueues further microtasks must have the whole
        // chain drained before its delivery returns: each callback runs
        // while the same job queue is still being drained, the way the
        // standard's "clean up after running a microtask" step says, rather
        // than lingering until some later script happens to drain.
        let page = page_with(
            "queueMicrotask(function () { \
                 document.getElementById('out').setAttribute('data-o', 'first'); \
                 queueMicrotask(function () { \
                     document.getElementById('out').setAttribute('data-o', \
                         document.getElementById('out').getAttribute('data-o') + '-second'); \
                     queueMicrotask(function () { \
                         document.getElementById('out').setAttribute('data-o', \
                             document.getElementById('out').getAttribute('data-o') + '-third'); \
                     }); \
                 }); \
             });",
        );
        assert_eq!(
            attribute(&page, "data-o"),
            Some("first-second-third".to_string())
        );
    }

    #[test]
    fn a_microtask_whose_await_awaits_again_finishes_within_the_same_drain() {
        // The same for `await`: an async continuation that awaits twice, and
        // a promise reaction queued from inside a microtask, must all finish
        // inside the one drain of the job queue — no further script needed.
        let page = page_with(
            "async function twice() { \
                 await null; \
                 await null; \
                 document.getElementById('out').setAttribute('data-o', 'twice-awaited'); \
             } \
             queueMicrotask(function () { \
                 twice().then(function () { \
                     document.getElementById('out').setAttribute('data-o', \
                         document.getElementById('out').getAttribute('data-o') + '-then'); \
                 }); \
             });",
        );
        assert_eq!(
            attribute(&page, "data-o"),
            Some("twice-awaited-then".to_string())
        );
    }

    #[test]
    fn a_microtask_callback_sees_no_this_and_no_arguments_in_strict_mode() {
        // The job calls the callback with `undefined` as `this` and no
        // arguments. A strict-mode callback keeps `undefined` (a sloppy one
        // would be coerced to the global object); `arguments.length` is 0.
        let page = page_with(
            "queueMicrotask(function () { \
                 'use strict'; \
                 document.getElementById('out').setAttribute('data-t', \
                     String(this === undefined) + ' ' + String(arguments.length)); \
             });",
        );
        assert_eq!(attribute(&page, "data-t"), Some("true 0".to_string()));
    }
}