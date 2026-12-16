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
    job::NativeJob, Context, JsError, JsResult, JsValue, NativeFunction, js_string,
};

/// Register `queueMicrotask` on the global object and on `window`.
pub fn install(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    let function =
        queue_microtask as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;
    context.register_global_callable(
        js_string!("queueMicrotask"),
        1,
        NativeFunction::from_fn_ptr(function),
    )?;
    let value = JsValue::from(
        NativeFunction::from_fn_ptr(function).to_js_function(&realm),
    );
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
            JsError::from_opaque(JsValue::from(js_string!(
                "TypeError: queueMicrotask expects a callable argument"
            )))
        })?;

    // The job calls the callback with `undefined` as `this` and no arguments,
    // the way a microtask does. An error inside is logged and turned into a
    // success: a failing job would clear boa's whole job queue, and one bad
    // microtask must not drop the page's other pending jobs.
    let job = NativeJob::new(move |context: &mut Context| {
        match callback.call(&JsValue::undefined(), &[], context) {
            Ok(_) => Ok(JsValue::undefined()),
            Err(error) => {
                log::warn!("a microtask threw and its continuation was dropped: {error}");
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
    fn a_non_callable_argument_throws_at_the_call() {
        let page = page_with(
            "try { queueMicrotask(42); \
                 document.getElementById('out').setAttribute('data-r', 'no-throw'); \
             } catch (e) { \
                 document.getElementById('out').setAttribute('data-r', 'threw'); \
             }",
        );
        assert_eq!(attribute(&page, "data-r"), Some("threw".to_string()));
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
}