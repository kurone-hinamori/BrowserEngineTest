pub mod canvas;
pub mod dom;
pub mod dragdrop;
pub mod fetch;
pub mod microtask;
pub mod navigator;
pub mod observers;
pub mod storage;
pub mod timers;
pub mod websocket;
pub mod xhr;

use boa_engine::{
    Context, JsError, Source,
    context::ContextBuilder,
    job::{FutureJob, JobQueue, NativeJob},
};
use log::{error, info};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

/// A FIFO job queue that behaves exactly like boa's default `SimpleJobQueue`
/// — run jobs in order, bail out and drop the rest of the queue when one
/// throws — but logs the error instead of letting it vanish.
///
/// `Context::run_jobs` returns `()` in boa 0.19, so a job's failure is only
/// observable from inside the queue; this type is that inside. Installing it
/// on every context (see [`new_context_with_logging_queue`]) means the
/// `context.run_jobs()` call sites in this module, timers, xhr, websocket and
/// friends all get the logging for free.
#[derive(Default)]
pub struct LoggingJobQueue(RefCell<VecDeque<NativeJob>>);

impl LoggingJobQueue {
    /// Run queued jobs in order, stopping at the first failing one and
    /// dropping the rest (the `SimpleJobQueue` behaviour). Returns that
    /// job's error so [`JobQueue::run_jobs`] can log it; keeping the drain
    /// separate is what lets its tests assert on the outcome directly
    /// instead of installing a process-global logger.
    fn drain(&self, context: &mut Context) -> Result<(), JsError> {
        // The borrow must not span `job.call`: running a job can enqueue more.
        let mut next_job = self.0.borrow_mut().pop_front();
        while let Some(job) = next_job {
            if let Err(err) = job.call(context) {
                self.0.borrow_mut().clear();
                return Err(err);
            }
            next_job = self.0.borrow_mut().pop_front();
        }
        Ok(())
    }
}

impl JobQueue for LoggingJobQueue {
    fn enqueue_promise_job(&self, job: NativeJob, _: &mut Context) {
        self.0.borrow_mut().push_back(job);
    }

    fn run_jobs(&self, context: &mut Context) {
        if let Err(err) = self.drain(context) {
            error!("a queued microtask job failed, dropping the rest of the queue: {err}");
        }
    }

    fn enqueue_future_job(&self, future: FutureJob, context: &mut Context) {
        // The continuation must run to completion on this thread, and this
        // code runs in two different places: inside the app, where the event
        // loop — and so page script — is nested in a tokio runtime (a nested
        // `tokio::runtime::Runtime::block_on` panics there, and
        // `Handle::current()` is only available inside a runtime), and in
        // tests, where no runtime exists at all. `futures::executor::block_on`
        // works in both and needs no runtime of its own; the `futures` facade
        // is already a dependency, which is why it replaces `pollster` here.
        let job = futures::executor::block_on(future);
        self.enqueue_promise_job(job, context);
    }
}

/// Build a context with [`LoggingJobQueue`] installed as its job queue.
fn new_context_with_logging_queue() -> Context {
    match ContextBuilder::new()
        .job_queue(Rc::new(LoggingJobQueue::default()))
        .build()
    {
        Ok(context) => context,
        Err(e) => {
            error!("Failed to install the logging job queue, using the default: {e}");
            Context::default()
        }
    }
}

/// Initialize a new JavaScript engine context.
pub fn init_js_engine() -> Context {
    let mut context = new_context_with_logging_queue();
    if let Err(e) = dom::init_dom_bindings(&mut context) {
        error!("Failed to initialize DOM bindings: {}", e);
    }
    if let Err(e) = microtask::install(&mut context) {
        error!("Failed to install queueMicrotask bindings: {}", e);
    }
    info!("Initialized Boa JavaScript engine.");
    context
}

/// Initialize a JavaScript engine context connected to a real DOM arena.
pub fn init_js_engine_with_arena(arena: dom::SharedArena) -> Context {
    let mut context = new_context_with_logging_queue();
    if let Err(e) = dom::init_dom_bindings_with_arena(&mut context, arena) {
        error!("Failed to initialize DOM bindings with arena: {}", e);
    }
    dom::init_event_support(&mut context);
    if let Err(e) = storage::install(&mut context) {
        error!("Failed to install Web Storage bindings: {}", e);
    }
    if let Err(e) = navigator::install(&mut context) {
        error!("Failed to install navigator bindings: {}", e);
    }
    if let Err(e) = dragdrop::install(&mut context) {
        error!("Failed to install drag and drop bindings: {}", e);
    }
    if let Err(e) = websocket::install(&mut context) {
        error!("Failed to install WebSocket bindings: {}", e);
    }
    if let Err(e) = timers::install(&mut context) {
        error!("Failed to install timer bindings: {}", e);
    }
    if let Err(e) = microtask::install(&mut context) {
        error!("Failed to install queueMicrotask bindings: {}", e);
    }
    if let Err(e) = xhr::install(&mut context) {
        error!("Failed to install XMLHttpRequest bindings: {}", e);
    }
    if let Err(e) = fetch::install(&mut context) {
        error!("Failed to install fetch bindings: {}", e);
    }
    if let Err(e) = observers::install(&mut context) {
        error!("Failed to install observer bindings: {}", e);
    }
    info!("Initialized Boa JavaScript engine with DOM arena.");
    context
}

/// What happened when an event was dispatched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchOutcome {
    /// How many listeners ran.
    pub fired: usize,
    /// Whether a listener called `preventDefault()`.
    pub default_prevented: bool,
}

impl DispatchOutcome {
    /// Whether anything ran, and so whether the DOM may have changed.
    pub fn ran(&self) -> bool {
        self.fired > 0
    }
}

/// Fire `event_type` at one DOM node and report what ran.
pub fn dispatch_event(context: &mut Context, node_id: u32, event_type: &str) -> DispatchOutcome {
    dispatch_event_with_detail(context, node_id, event_type, "null")
}

/// [`dispatch_event`], with extra properties merged onto the event object.
///
/// `detail` is a JavaScript object literal — `{clientX: 12, clientY: 30}` —
/// built by the caller, which is the only party that knows what this
/// particular event was.
pub fn dispatch_event_with_detail(
    context: &mut Context,
    node_id: u32,
    event_type: &str,
    detail: &str,
) -> DispatchOutcome {
    // The flag is reset here rather than in the dispatcher so a caller walking
    // an ancestor chain can read it once at the end.
    let script = format!("__dispatchEvent({node_id}, {event_type:?}, {detail})");
    let fired = match context.eval(Source::from_bytes(script.as_bytes())) {
        Ok(value) => value.as_number().unwrap_or(0.0) as usize,
        Err(err) => {
            log::debug!("event dispatch failed: {err}");
            0
        }
    };

    // A listener that is `async` (or calls an API answering with a promise)
    // suspends at its first `await`, leaving the continuation as a job. The
    // job must run before the dispatch returns, or the page never sees the
    // rest of its own handler.
    //
    // One limit to know about: `__lastDefaultPrevented` is written inside
    // `__dispatchEvent` itself, at the end of the synchronous handler loop.
    // A `preventDefault()` reached from an `async` listener's continuation
    // after an `await` only mutates that closure's local flag — the global
    // flag has already been left alone — so it is NOT reflected here.
    context.run_jobs();

    let default_prevented = context
        .eval(Source::from_bytes(b"globalThis.__lastDefaultPrevented"))
        .ok()
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);

    DispatchOutcome {
        fired,
        default_prevented,
    }
}

/// Clear the "a listener prevented the default" flag before a dispatch round.
pub fn reset_default_prevented(context: &mut Context) {
    let _ = context.eval(Source::from_bytes(
        b"globalThis.__lastDefaultPrevented = false",
    ));
}

/// Execute a script in the given context.
pub fn execute_script(context: &mut Context, script_content: &str) {
    let source = Source::from_bytes(script_content.as_bytes());
    match context.eval(source) {
        Ok(res) => {
            log::debug!("Script executed successfully. Result: {}", res.display());
        }

        Err(err) => {
            log::debug!("Script execution notice (non-fatal): {}", err);
        }
    }

    // A resolved promise does not call `.then` until the job queue is drained,
    // and every API that answers with a promise — permissions, the clipboard —
    // would otherwise look to the page as though it had never replied.
    context.run_jobs();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// boa's async/await works end to end once the job queue is drained:
    /// `for await...of` over mixed promises and raw values, an async arrow
    /// function, awaiting a rejected promise inside try/catch, a `.catch`
    /// chain, and awaiting a non-promise value all behave as the language
    /// says they should.
    #[test]
    fn async_and_await_edges_behave_as_the_language_says() {
        let mut ctx = init_js_engine();
        execute_script(
            &mut ctx,
            r#"
            globalThis.probe = {};
            async function forAwait() {
                try {
                    const seen = [];
                    for await (const x of [Promise.resolve(1), 2, Promise.resolve(3)]) {
                        seen.push(x);
                    }
                    globalThis.probe.forAwait = seen.join(',');
                } catch (e) { globalThis.probe.forAwait = 'THREW ' + e; }
            }
            forAwait();
            (async (a, b) => a + b)(1, 2).then(v => { globalThis.probe.arrow = v; });
            async function rejects() {
                try { await Promise.reject(new Error('nope')); }
                catch (e) { globalThis.probe.tryCatch = 'caught ' + e.message; }
                await Promise.reject(new Error('plain')).catch(e => {
                    globalThis.probe.catchChain = 'caught ' + e.message;
                });
                return 'done';
            }
            rejects().then(v => { globalThis.probe.rejectsDone = v; });
            async function nonPromise() {
                const v = await 42;
                globalThis.probe.nonPromise = 'await ' + typeof v + ':' + v;
            }
            nonPromise();
            "#,
        );
        let out = ctx
            .eval(Source::from_bytes("JSON.stringify(globalThis.probe)"))
            .unwrap()
            .to_string(&mut ctx)
            .unwrap()
            .to_std_string_escaped();
        assert!(out.contains("\"forAwait\":\"1,2,3\""), "{out}");
        assert!(out.contains("\"arrow\":3"), "{out}");
        assert!(out.contains("\"tryCatch\":\"caught nope\""), "{out}");
        assert!(out.contains("\"catchChain\":\"caught plain\""), "{out}");
        assert!(out.contains("\"rejectsDone\":\"done\""), "{out}");
        assert!(out.contains("\"nonPromise\":\"await number:42\""), "{out}");
    }

    /// A listener that is `async` returns at its first `await`, leaving the
    /// continuation as a job. The dispatch must drain the queue before it
    /// returns, or the page never sees the rest of its own handler.
    #[test]
    fn an_async_listener_continues_within_the_dispatch() {
        let html = "<html><body><div id='btn'>b</div><div id='out'>x</div><script>\
                    document.getElementById('btn').addEventListener('click', async function() {\
                      await Promise.resolve();\
                      document.getElementById('out').textContent = 'continued';\
                    });\
                    </script></body></html>";
        let mut page = crate::page::Page::new(html, "", 800.0, 600.0);
        let btn = page.arena.find_by_id("btn").unwrap();
        let out = page.arena.find_by_id("out").unwrap();

        let outcome = page.dispatch_event_along(&[btn], "click");

        assert_eq!(outcome.fired, 1);
        assert_eq!(
            page.arena.get_text_content(out),
            "continued",
            "the await continuation must run before the dispatch returns"
        );
    }

    #[test]
    fn test_js_evaluation() {
        let mut ctx = init_js_engine();
        execute_script(&mut ctx, "console.log('Hello from test!');");

        let source = Source::from_bytes("1 + 1".as_bytes());
        let res = ctx.eval(source).unwrap();
        assert_eq!(res.as_number(), Some(2.0));
    }

    /// `navigator.userAgent` and the HTTP `User-Agent` header are one string,
    /// served from one constant; a site comparing the two must not see a
    /// mismatch.
    #[test]
    fn navigator_user_agent_matches_the_http_header() {
        let mut ctx = init_js_engine();
        let ua = ctx
            .eval(Source::from_bytes("navigator.userAgent"))
            .expect("navigator.userAgent evaluates")
            .as_string()
            .expect("a string")
            .to_std_string_escaped();
        assert_eq!(ua, crate::network::USER_AGENT);
    }

    #[test]
    fn test_js_dom_manipulation() {
        let arena = crate::html::parse_html("<div id='target'>Original</div>");
        let shared = std::rc::Rc::new(arena);
        let mut ctx = init_js_engine_with_arena(shared.clone());

        execute_script(
            &mut ctx,
            "let el = document.getElementById('target'); el.textContent = 'Modified by JS';",
        );

        let target_id = shared.find_by_id("target").unwrap();
        let text = shared.get_text_content(target_id);
        assert_eq!(text, "Modified by JS");
    }

    /// A page whose script registers a click handler on `#btn`.
    fn page_with_click_handler(body: &str, handler: &str) -> crate::page::Page {
        let html = format!(
            "<html><body>{body}<script>\
             document.getElementById('btn').addEventListener('click', function(e) {{ {handler} }});\
             </script></body></html>"
        );
        crate::page::Page::new(&html, "", 800.0, 600.0)
    }

    #[test]
    fn a_click_handler_runs_and_its_dom_change_is_laid_out() {
        // The whole point: addEventListener used to be a no-op, so nothing here
        // happened at all.
        let mut page = page_with_click_handler(
            "<div id='btn'>Click me</div><div id='out'>before</div>",
            "document.getElementById('out').textContent = 'after';",
        );
        let btn = page.arena.find_by_id("btn").unwrap();
        let out = page.arena.find_by_id("out").unwrap();

        let outcome = page.dispatch_event_along(&[btn], "click");

        assert_eq!(outcome.fired, 1);
        assert_eq!(page.arena.get_text_content(out), "after");
        // The relayout must have picked the new text up.
        let texts: Vec<String> = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert!(texts.iter().any(|t| t == "after"), "laid out: {texts:?}");
    }

    #[test]
    fn a_handler_sees_the_event_and_its_target() {
        let mut page = page_with_click_handler(
            "<div id='btn'>b</div><div id='out'>x</div>",
            "document.getElementById('out').textContent = e.type + ':' + e.target.id;",
        );
        let btn = page.arena.find_by_id("btn").unwrap();
        let out = page.arena.find_by_id("out").unwrap();

        page.dispatch_event_along(&[btn], "click");
        assert_eq!(page.arena.get_text_content(out), "click:btn");
    }

    #[test]
    fn nothing_fires_for_an_unregistered_event_type() {
        let mut page = page_with_click_handler(
            "<div id='btn'>b</div><div id='out'>x</div>",
            "document.getElementById('out').textContent = 'ran';",
        );
        let btn = page.arena.find_by_id("btn").unwrap();

        let outcome = page.dispatch_event_along(&[btn], "mouseover");
        assert_eq!(outcome.fired, 0);
        assert_eq!(
            page.arena
                .get_text_content(page.arena.find_by_id("out").unwrap()),
            "x"
        );
    }

    #[test]
    fn prevent_default_is_reported_to_the_caller() {
        let mut page = page_with_click_handler("<div id='btn'>b</div>", "e.preventDefault();");
        let btn = page.arena.find_by_id("btn").unwrap();

        let outcome = page.dispatch_event_along(&[btn], "click");
        assert!(outcome.default_prevented);

        // The flag must not leak into the next dispatch round.
        let again = page.dispatch_event_along(&[], "click");
        assert!(!again.default_prevented);
    }

    #[test]
    fn events_bubble_from_the_target_out_to_its_ancestors() {
        let html = "<html><body><div id='outer'><span id='inner'>hi</span></div>\
                    <div id='log'></div><script>\
                    document.getElementById('inner').addEventListener('click', function() {\
                      var l = document.getElementById('log'); l.textContent = l.textContent + 'inner,';\
                    });\
                    document.getElementById('outer').addEventListener('click', function() {\
                      var l = document.getElementById('log'); l.textContent = l.textContent + 'outer,';\
                    });\
                    </script></body></html>";
        let mut page = crate::page::Page::new(html, "", 800.0, 600.0);
        let outer = page.arena.find_by_id("outer").unwrap();
        let inner = page.arena.find_by_id("inner").unwrap();
        let log = page.arena.find_by_id("log").unwrap();

        // The hit test yields the path outermost-first.
        let outcome = page.dispatch_event_along(&[outer, inner], "click");

        assert_eq!(outcome.fired, 2);
        assert_eq!(
            page.arena.get_text_content(log),
            "inner,outer,",
            "the target runs before its ancestor"
        );
    }

    #[test]
    fn a_throwing_handler_does_not_stop_the_others() {
        let html = "<html><body><div id='btn'>b</div><div id='out'>x</div><script>\
                    var el = document.getElementById('btn');\
                    el.addEventListener('click', function() { throw new Error('boom'); });\
                    el.addEventListener('click', function() {\
                      document.getElementById('out').textContent = 'second ran';\
                    });\
                    </script></body></html>";
        let mut page = crate::page::Page::new(html, "", 800.0, 600.0);
        let btn = page.arena.find_by_id("btn").unwrap();
        let out = page.arena.find_by_id("out").unwrap();

        let outcome = page.dispatch_event_along(&[btn], "click");
        assert_eq!(outcome.fired, 2);
        assert_eq!(page.arena.get_text_content(out), "second ran");
    }

    #[test]
    fn load_handlers_run_once_the_document_exists() {
        // A script registering for DOMContentLoaded runs while the document is
        // still being built, so nothing could fire it until the page was ready.
        for (registration, label) in [
            (
                "document.addEventListener('DOMContentLoaded', function() {",
                "domcontentloaded",
            ),
            (
                "window.addEventListener('load', function() {",
                "window load",
            ),
            ("addEventListener('load', function() {", "bare load"),
        ] {
            let html = format!(
                "<html><body><div id='out'>before</div><script>{registration}\
                 document.getElementById('out').textContent = 'ready'; }});</script></body></html>"
            );
            let page = crate::page::Page::new(&html, "", 800.0, 600.0);
            let out = page.arena.find_by_id("out").unwrap();
            assert_eq!(
                page.arena.get_text_content(out),
                "ready",
                "{label} handler did not run"
            );
        }
    }

    #[test]
    fn a_removed_listener_stops_firing() {
        let html = "<html><body><div id='btn'>b</div><div id='out'>0</div><script>\
                    var el = document.getElementById('btn');\
                    var h = function() { document.getElementById('out').textContent = 'ran'; };\
                    el.addEventListener('click', h);\
                    el.removeEventListener('click', h);\
                    </script></body></html>";
        let mut page = crate::page::Page::new(html, "", 800.0, 600.0);
        let btn = page.arena.find_by_id("btn").unwrap();

        assert_eq!(page.dispatch_event_along(&[btn], "click").fired, 0);
    }

    #[test]
    fn test_page_script_execution() {
        let html = r#"
            <html>
                <body>
                    <div id="greeting">Hello</div>
                    <script>
                        let el = document.getElementById('greeting');
                        el.textContent = 'Hello World from Boa JS!';
                    </script>
                </body>
            </html>
        "#;

        let page = crate::page::Page::new(html, "", 800.0, 600.0);
        let target_id = page.arena.find_by_id("greeting").unwrap();
        let text = page.arena.get_text_content(target_id);
        assert_eq!(text, "Hello World from Boa JS!");
    }

    /// Errors raised while draining the job queue must not vanish: the
    /// `LoggingJobQueue` installed on every context stops at the first
    /// failing job, drops the rest of the queue (the `SimpleJobQueue`
    /// behaviour, so a broken job cannot spin forever), and hands that job's
    /// error back to [`JobQueue::run_jobs`], which logs it. The drain's
    /// outcome is what is asserted here; checking the `error!` line itself
    /// would mean installing a process-global logger for the whole test
    /// binary, which the queue's design deliberately avoids.
    #[test]
    fn a_failing_job_stops_the_drain_and_yields_its_error() {
        use boa_engine::{JsNativeError, JsValue};
        use std::cell::Cell;

        let mut ctx = init_js_engine();
        let queue = LoggingJobQueue::default();

        let first_ran = Rc::new(Cell::new(false));
        let third_ran = Rc::new(Cell::new(false));
        {
            let flag = Rc::clone(&first_ran);
            queue.enqueue_promise_job(
                NativeJob::new(move |_| {
                    flag.set(true);
                    Ok(JsValue::undefined())
                }),
                &mut ctx,
            );
        }
        queue.enqueue_promise_job(
            NativeJob::new(|_| {
                Err(JsError::from(
                    JsNativeError::typ().with_message("boom-job-failed"),
                ))
            }),
            &mut ctx,
        );
        {
            let flag = Rc::clone(&third_ran);
            queue.enqueue_promise_job(
                NativeJob::new(move |_| {
                    flag.set(true);
                    Ok(JsValue::undefined())
                }),
                &mut ctx,
            );
        }

        let outcome = queue.drain(&mut ctx);

        assert!(
            first_ran.get(),
            "the job before the failing one must still run"
        );
        assert!(
            !third_ran.get(),
            "the rest of the queue must be dropped after a failing job"
        );
        let err = outcome.expect_err("a failing job's error must surface from the drain");
        assert!(
            err.to_string().contains("boom-job-failed"),
            "the drain must return the failing job's error for run_jobs to log: {err}"
        );
    }

    /// A native future job must run to completion even when the page's
    /// script is nested in a tokio runtime — the app's real shape, where
    /// the event loop (and so every page script) runs inside a tokio
    /// runtime's `block_on`. Neither tokio option fits both that context
    /// and the test context: `tokio::runtime::Runtime::block_on` panics
    /// when nested in a runtime, and `Handle::current()` only exists
    /// inside one, while tests have no runtime at all.
    /// `futures::executor::block_on` (see [`JobQueue::enqueue_future_job`])
    /// works in both, and this test pins that choice: a tokio-based
    /// block would panic right here.
    #[test]
    fn a_native_future_job_completes_inside_a_tokio_runtime() {
        use boa_engine::{
            JsValue,
            builtins::promise::PromiseState,
            object::builtins::JsPromise,
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime must build");
        runtime.block_on(async {
            let mut context = init_js_engine();
            // The engine path that produces a future job: turning a
            // native future into a promise enqueues it on the context's
            // job queue.
            let promise = JsPromise::from_future(
                async { Ok::<_, JsError>(JsValue::from(42)) },
                &mut context,
            );
            assert_eq!(
                promise.state(),
                PromiseState::Pending,
                "the future must not be polled before the queue is drained"
            );

            context.run_jobs();

            // The future job was polled to completion by the queue's
            // block_on inside the tokio runtime, and its continuation
            // resolved the promise through the drained queue.
            assert_eq!(
                promise.state(),
                PromiseState::Fulfilled(JsValue::from(42)),
                "the promise must carry the native future's value"
            );
        });
    }
}
