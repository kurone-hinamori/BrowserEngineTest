//! The timer functions, as a page sees them.
//!
//! `setTimeout`, `clearTimeout`, `setInterval` and `clearInterval` are the
//! same division of labour [`super::websocket`] makes: a script schedules a
//! callback here, and the window thread — which owns the clock and the frame
//! loop — decides when it has come due and delivers it. A callback therefore
//! never runs in the middle of the script that scheduled it.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use boa_engine::{Context, JsResult, JsValue, NativeFunction, js_string, object::JsObject};

pub type TimerId = u32;

/// A callback the window thread has found due and is about to run.
pub struct TimerEvent {
    pub id: TimerId,
    /// Which document scheduled this callback. Delivery drops an event
    /// whose generation is no longer current, so a callback taken out of
    /// one document's table is never run on the next one.
    pub generation: u64,
    pub callback: JsObject,
    pub args: Vec<JsValue>,
}

/// One scheduled callback.
struct Timer {
    callback: JsObject,
    due: Instant,
    /// `Some` for `setInterval`: the callback runs again every interval.
    interval: Option<Duration>,
    args: Vec<JsValue>,
    /// Which document scheduled this timer. Carried onto the [`TimerEvent`]
    /// at take time, so an embedded document's timer — scheduled while the
    /// window thread had moved the generation aside for the frame's own
    /// document — is told apart from the parent's and dropped on delivery.
    generation: u64,
}

thread_local! {
    /// Every timer this page has scheduled and not yet cancelled.
    static TIMERS: RefCell<Vec<(TimerId, Timer)>> = const { RefCell::new(Vec::new()) };
    /// The id the next timer will get. Never reset: ids stay
    /// monotonically increasing across documents, so a stale id from a
    /// previous page can never collide with a new page's first timer.
    static NEXT_ID: RefCell<TimerId> = const { RefCell::new(1) };
    /// Which document the timers in this thread belong to. [`reset`]
    /// bumps it, so work taken out of the previous document's tables —
    /// a [`TimerEvent`] already handed to the frame loop — can be told
    /// apart from the new document's.
    static GENERATION: RefCell<u64> = const { RefCell::new(0) };
}

/// Which document the scheduled timers belong to.
pub fn current_generation() -> u64 {
    GENERATION.with(|generation| *generation.borrow())
}

/// Move the generation aside for another document's construction and return
/// the value it had, so the caller can restore it afterwards with
/// [`set_generation`].
///
/// Embedded documents are built while the window thread is still running the
/// parent's frame loop: timers their inline scripts schedule must belong to
/// the frame's own generation, not the parent's, or the parent's frame loop
/// would deliver them in the parent's context.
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

/// Forget every timer, as leaving a page does.
///
/// The generation goes up, so events taken out before the page was left
/// are dropped on delivery instead of running on the next document. The
/// id counter is deliberately not reset: ids keep climbing, so a stale
/// `clearTimeout(1)` from the old document cannot cancel the new
/// document's first timer.
pub fn reset() {
    TIMERS.with(|timers| timers.borrow_mut().clear());
    GENERATION.with(|generation| *generation.borrow_mut() += 1);
}

fn next_id() -> TimerId {
    NEXT_ID.with(|next| {
        let mut next = next.borrow_mut();
        let id = *next;
        *next += 1;
        id
    })
}

/// The delay a script asked for: a non-negative number, in milliseconds.
fn delay_ms(value: Option<&JsValue>) -> f64 {
    let ms = value
        .and_then(|value| value.as_number())
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .unwrap_or(0.0);
    ms
}

/// Schedule `callback` after `delay` milliseconds, once — or, when
/// `repeating`, again after every delay.
fn schedule(args: &[JsValue], repeating: bool) -> Result<JsValue, boa_engine::JsError> {
    let callback = args
        .first()
        .and_then(|value| value.as_callable())
        .ok_or_else(|| {
            boa_engine::JsError::from_opaque(JsValue::from(js_string!(
                "TypeError: the callback is not a function"
            )))
        })?;
    let delay = Duration::from_secs_f64(delay_ms(args.get(1)) / 1000.0);
    let id = next_id();
    let generation = current_generation();
    TIMERS.with(|timers| {
        timers.borrow_mut().push((
            id,
            Timer {
                callback: callback.clone(),
                due: Instant::now() + delay,
                interval: repeating.then_some(delay),
                args: args.iter().skip(2).cloned().collect(),
                generation,
            },
        ))
    });
    Ok(JsValue::new(id as f64))
}

fn set_timeout(_this: &JsValue, args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    schedule(args, false)
}

fn set_interval(_this: &JsValue, args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    schedule(args, true)
}

fn clear(_this: &JsValue, args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    if let Some(id) = args.first().and_then(|value| value.as_number()) {
        let id = id as TimerId;
        TIMERS.with(|timers| timers.borrow_mut().retain(|(known, _)| *known != id));
    }
    Ok(JsValue::undefined())
}

/// Take every timer whose time has come, and update the table for the next
/// frame: an interval is re-armed before its callback is delivered, a timeout
/// is dropped.
///
/// The window thread calls this on its frame clock; a script never does.
pub fn take_due(now: Instant) -> Vec<TimerEvent> {
    TIMERS.with(|timers| {
        let mut timers = timers.borrow_mut();
        let mut due = Vec::new();
        let mut kept = Vec::new();
        for (id, timer) in timers.drain(..) {
            if timer.due > now {
                kept.push((id, timer));
                continue;
            }
            let event = TimerEvent {
                id,
                // The generation the timer was scheduled under, not the one
                // current at take time: an embedded document's timers carry
                // the frame's generation, so the parent's frame loop drops
                // them on delivery instead of running them in the parent.
                generation: timer.generation,
                callback: timer.callback.clone(),
                args: timer.args.clone(),
            };
            match timer.interval {
                Some(interval) => {
                    let mut timer = timer;
                    timer.due = now + interval.max(Duration::from_millis(4));
                    kept.push((id, timer));
                }
                None => {}
            }
            due.push(event);
        }
        *timers = kept;
        due
    })
}

/// Run one due callback on the page's context.
///
/// The window thread calls this through the page, on the frame clock, never
/// while a script is already running. An event taken out of a table that has
/// since been reset — the page was left between the take and the delivery —
/// belongs to a document that is gone, and is dropped here.
pub fn deliver(context: &mut Context, event: &TimerEvent) {
    if event.generation != current_generation() {
        log::debug!("dropped a timer callback from a document already left");
        return;
    }
    if let Err(error) = event
        .callback
        .call(&JsValue::undefined(), &event.args, context)
    {
        log::warn!("a timer callback threw: {error}");
    }
    // An `async` callback suspends at its first `await`, leaving the
    // continuation as a job; it must run while this delivery is still on the
    // frame clock, not linger until some other script happens to drain.
    context.run_jobs();
}

/// Install the four timer globals.
pub fn install(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    for (name, length, function) in [
        (
            "setTimeout",
            2usize,
            set_timeout as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
        (
            "clearTimeout",
            1,
            clear as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
        (
            "setInterval",
            2,
            set_interval as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
        (
            "clearInterval",
            1,
            clear as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>,
        ),
    ] {
        context.register_global_callable(
            js_string!(name.to_string()),
            length,
            NativeFunction::from_fn_ptr(function),
        )?;
        let value = JsValue::from(NativeFunction::from_fn_ptr(function).to_js_function(&realm));
        crate::js::dom::set_window_property(context, name, value);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;
    use std::time::Duration;

    /// A test page that clears the timer tables when it is dropped.
    ///
    /// Every scheduled callback is a `JsObject` handle into the page's boa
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

    /// A page with the script run.
    ///
    /// The returned [`TestPage`] clears the timer tables on drop, while its
    /// context is still alive, so no parked handle outlives the GC heap.
    fn page_at(script: &str) -> TestPage {
        reset();
        let mut page = Page::new(
            "<html><body><div id='out'></div></body></html>",
            "",
            800.0,
            600.0,
        );
        page.page_url = "https://example.test/".to_string();
        page.eval_script(script);
        TestPage { page }
    }

    fn attribute(page: &Page, name: &str) -> Option<String> {
        page.arena
            .find_by_id("out")
            .and_then(|node| page.arena.get_attribute(node, name))
    }

    #[test]
    fn the_four_functions_exist() {
        let page = page_at(
            "document.getElementById('out').setAttribute('data-t', \
             [typeof setTimeout, typeof clearTimeout, typeof setInterval, typeof clearInterval].join(' '));",
        );
        assert_eq!(
            attribute(&page, "data-t"),
            Some("function function function function".to_string())
        );
    }

    #[test]
    fn set_timeout_returns_an_id_and_does_not_run_at_once() {
        let page = page_at(
            "var t = setTimeout(function () {
                 document.getElementById('out').setAttribute('data-ran', 'yes');
             }, 50);
             document.getElementById('out').setAttribute('data-t', typeof t);",
        );
        assert_eq!(attribute(&page, "data-t"), Some("number".to_string()));
        assert_eq!(attribute(&page, "data-ran"), None);

        // Not yet due: nothing comes out.
        assert!(take_due(Instant::now()).is_empty());
    }

    #[test]
    fn a_due_timer_runs_on_delivery_and_is_dropped() {
        let mut page = page_at(
            "setTimeout(function () {
                 document.getElementById('out').setAttribute('data-ran', 'yes');
             }, 10);",
        );
        let due = take_due(Instant::now() + Duration::from_millis(20));
        assert_eq!(due.len(), 1);
        page.deliver_timer_callback(&due[0]);
        assert_eq!(attribute(&page, "data-ran"), Some("yes".to_string()));
        // A timeout fires once: the table is empty afterwards.
        assert!(TIMERS.with(|timers| timers.borrow().is_empty()));
    }

    #[test]
    fn extra_arguments_reach_the_callback() {
        let mut page = page_at(
            "setTimeout(function (a, b) {
                 document.getElementById('out').setAttribute('data-args', a + ' ' + b);
             }, 10, 'x', 'y');",
        );
        let due = take_due(Instant::now() + Duration::from_millis(20));
        assert_eq!(due.len(), 1);
        page.deliver_timer_callback(&due[0]);
        assert_eq!(attribute(&page, "data-args"), Some("x y".to_string()));
    }

    #[test]
    fn clear_timeout_removes_the_timer() {
        let page = page_at(
            "var t = setTimeout(function () {
                 document.getElementById('out').setAttribute('data-ran', 'yes');
             }, 10);
             clearTimeout(t);",
        );
        assert!(TIMERS.with(|timers| timers.borrow().is_empty()));
        assert!(take_due(Instant::now() + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn an_interval_fires_again_every_interval() {
        let mut page = page_at(
            "setInterval(function () {
                 var out = document.getElementById('out');
                 out.setAttribute('data-count', String(Number(out.getAttribute('data-count') || '0') + 1));
             }, 100);",
        );
        let start = Instant::now();
        let due = take_due(start + Duration::from_millis(120));
        assert_eq!(due.len(), 1);
        page.deliver_timer_callback(&due[0]);

        // Re-armed, so not due again immediately.
        assert!(take_due(start + Duration::from_millis(150)).is_empty());
        let due = take_due(start + Duration::from_millis(300));
        assert_eq!(due.len(), 1);
        page.deliver_timer_callback(&due[0]);

        assert_eq!(attribute(&page, "data-count"), Some("2".to_string()));
        // And it is still armed: `clearInterval` is the only way to stop it.
        assert_eq!(TIMERS.with(|timers| timers.borrow().len()), 1);
    }

    #[test]
    fn clear_interval_stops_an_interval() {
        let page = page_at(
            "var t = setInterval(function () {}, 100);
             clearInterval(t);",
        );
        assert!(TIMERS.with(|timers| timers.borrow().is_empty()));
    }

    #[test]
    fn a_non_function_callback_throws() {
        let page = page_at(
            "try { setTimeout('not a function', 10);
                 document.getElementById('out').setAttribute('data-r', 'no throw'); }
             catch (e) { document.getElementById('out').setAttribute('data-r', 'threw'); }",
        );
        assert_eq!(attribute(&page, "data-r"), Some("threw".to_string()));
    }

    #[test]
    fn a_callback_that_throws_does_not_break_the_frame() {
        let mut page = page_at(
            "setTimeout(function () { throw new Error('boom'); }, 10);
             setTimeout(function () {
                 document.getElementById('out').setAttribute('data-next', 'ran');
             }, 10);",
        );
        let due = take_due(Instant::now() + Duration::from_millis(20));
        assert_eq!(due.len(), 2);
        page.deliver_timer_callback(&due[0]);
        page.deliver_timer_callback(&due[1]);
        assert_eq!(attribute(&page, "data-next"), Some("ran".to_string()));
    }

    #[test]
    fn reset_forgets_every_timer() {
        let _page = page_at(
            "setTimeout(function () {}, 10);
             setInterval(function () {}, 100);",
        );
        assert_eq!(TIMERS.with(|timers| timers.borrow().len()), 2);
        reset();
        assert!(TIMERS.with(|timers| timers.borrow().is_empty()));
    }

    #[test]
    fn a_callback_taken_out_before_the_page_was_left_is_not_delivered() {
        let mut page = page_at(
            "setTimeout(function () {
                 document.getElementById('out').setAttribute('data-ran', 'yes');
             }, 10);",
        );
        // The frame loop takes the callback out, then the page is left
        // before delivery: the callback belongs to the document that is
        // gone and must not run on the next one.
        let due = take_due(Instant::now() + Duration::from_millis(20));
        assert_eq!(due.len(), 1);
        reset();
        page.deliver_timer_callback(&due[0]);
        assert_eq!(attribute(&page, "data-ran"), None);
    }

    #[test]
    fn ids_keep_climbing_across_pages() {
        let first = page_at(
            "document.getElementById('out').setAttribute('data-id', setTimeout(function () {}, 10));",
        );
        let first_id = attribute(&first, "data-id").unwrap();
        let second = page_at(
            "document.getElementById('out').setAttribute('data-id', setTimeout(function () {}, 10));",
        );
        let second_id = attribute(&second, "data-id").unwrap();
        let second_id: f64 = second_id.parse().unwrap();
        let first_id: f64 = first_id.parse().unwrap();
        assert!(
            second_id > first_id,
            "the new page's first timer id ({second_id}) must not restart below the old page's ({first_id})"
        );
    }

    #[test]
    fn a_frames_timer_does_not_fire_in_the_parents_generation() {
        // The parent document schedules its timer in its own generation.
        let mut page = page_at(
            "setTimeout(function () {
                 document.getElementById('out').setAttribute('data-parent', 'yes');
             }, 10);",
        );

        // The frame loop moves both generations aside while a frame is
        // built, so whatever the frame's scripts schedule belongs to the
        // frame's generation, not the parent's. The parent's generation
        // goes back in place afterwards — the same bump-and-restore app.rs
        // performs around `load_framed_document`.
        let parent_generation = advance_generation();
        page.eval_script(
            "setTimeout(function () {
                 document.getElementById('out').setAttribute('data-frame', 'yes');
             }, 10);",
        );
        set_generation(parent_generation);

        let due = take_due(Instant::now() + Duration::from_millis(20));
        assert_eq!(due.len(), 2);
        for event in due {
            page.deliver_timer_callback(&event);
        }

        // The parent's own timer runs. The frame's — stamped with the
        // generation the parent has already left — is dropped on delivery
        // instead of running as if the parent had asked for it.
        assert_eq!(attribute(&page, "data-parent"), Some("yes".to_string()));
        assert_eq!(attribute(&page, "data-frame"), None);
    }
}