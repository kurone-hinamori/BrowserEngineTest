//! DOM MutationObserver, IntersectionObserver and ResizeObserver.
//!
//! The three observer kinds share one shape, and it is the division of
//! labour [`super::timers`] makes: a script registers interest here, and the
//! window thread — which owns the frame loop — decides when the thing being
//! watched has changed and delivers it. A callback therefore never runs in the
//! middle of the script that registered it, and a delivery is always part of
//! a pump step.
//!
//! * MutationObserver: the arena's mutation methods
//!   (`DomArena::set_text_content`, `set_attribute`, `remove_attribute`) push
//!   a raw record here; at pump time each observer's records are merged into
//!   one delivery: every observation of the observer claims the records its
//!   own options ask for (without consuming what another observation claims),
//!   and the observer's callback runs once per pump with the merged list in
//!   queue order, as `callback(records, observer)`.
//! * IntersectionObserver / ResizeObserver: at pump time each observer
//!   measures its targets (layout rect or content rect) and compares against
//!   its last delivered state; a change runs the callback as
//!   `callback(entries, observer)`, one entry per target. ResizeObserver's
//!   change detection watches both the content box and the border box, so a
//!   change of either fires the observer.
//!
//! # What a record carries
//!
//! Every DOM mutation in this engine funnels through the three arena methods
//! above, so those are the only mutations recorded. Each record stores the
//! document generation it belongs to; a pump drops records whose generation is
//! no longer current, so a queued mutation is never delivered on a later
//! document.
//!
//! # Known limits
//!
//! This is a working subset of the three observers, not their full
//! specifications. What is left out is left out on purpose:
//!
//! * **MutationObserver** — `characterData` observations are accepted but
//!   never fire: text changes replace the whole child list, which the
//!   `childList` path already reports. `previousSibling` and `nextSibling` on
//!   a record are always `null` — the arena does not track sibling order at
//!   mutation time. Records report `type`, `target`, `addedNodes` /
//!   `removedNodes` and, for attribute records, `attributeName`,
//!   `attributeNamespace` (always `null`) and `oldValue`.
//! * **IntersectionObserver** — only `root: null` (the viewport) is
//!   supported; any other root throws a `TypeError`. `rootMargin` is accepted
//!   and ignored. `intersectionRatio` is the overlap area divided by the
//!   target's layout area (1.0 for a zero-area target strictly inside the
//!   viewport), and `time` is always 0: the engine has no `performance` clock
//!   to read. The reported rects are viewport-relative: layout rects are in
//!   document coordinates, and the pump shifts them by the scroll offset
//!   before reporting, so `boundingClientRect` and `intersectionRect` read as
//!   `getBoundingClientRect()` does, with the top-left of the viewport at
//!   (0, 0).
//! * **ResizeObserver** — change detection is on the content box; entries
//!   report `target`, `contentRect`, `contentBoxSize`, `borderBoxSize` and
//!   `devicePixelContentBoxSize`, the three size attributes as one-element
//!   arrays of `{ inlineSize, blockSize }`. `devicePixelContentBoxSize`
//!   would be the content box scaled by the device pixel ratio; the engine
//!   has no device pixel ratio to read, so it reports the content box at
//!   1.0.
//! * `takeRecords()` on the two measurement observers returns an empty
//!   array: their entries are derived from the current state, not queued, so
//!   there is never anything to take.

use std::cell::RefCell;

use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction,
    js_string, native_function::NativeFunctionPointer,
    object::{FunctionObjectBuilder, ObjectInitializer},
    object::builtins::JsArray,
    property::Attribute,
};
use rustc_hash::FxHashMap;

use crate::html::{DomArena, DomHandle, NodeId};
use crate::layout::{LayoutNode, Rect, find_layout_box_by_dom_id, find_layout_rect_by_dom_id};

pub type ObserverId = u32;

/// Which kind of observer an observation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObserverKind {
    Mutation,
    Intersection,
    Resize,
}

/// One `(observer, target)` pair an `observe()` call registered.
///
/// All three kinds share this one struct: they differ in what is watched and
/// what a "change" means, but the bookkeeping — who asked, for what, and what
/// was last delivered — is the same.
#[derive(Clone)]
struct Observation {
    kind: ObserverKind,
    observer_id: ObserverId,
    node_id: u32,
    /// The document generation the observation was made under. A pump skips
    /// (and never delivers) observations from an earlier generation.
    generation: u64,
    /// The registration stamp the observation was made under: the value of
    /// its observer's generation (kept in [`PARKED`]) when it was created.
    /// The observer's own `disconnect()` bumps that generation, so a pump
    /// that claimed records before a callback disconnected and re-observed
    /// sees a mismatch and drops the pre-disconnect records instead of
    /// delivering them to the fresh registration. A `disconnect()` on
    /// *another* observer bumps only that observer's generation, leaving
    /// this stamp — and any delivery pending on it — intact.
    registration: u64,
    // --- MutationObserver options ---
    /// Watch the target's child list.
    child_list: bool,
    /// Watch the target's attributes.
    attributes: bool,
    /// Record the old value of changed attributes.
    attribute_old_value: bool,
    /// `attributeFilter`: the attribute names to watch. `None` means the
    /// option was absent, which matches every attribute; `Some(names)` means
    /// the option was present — per the DOM spec an empty list then matches
    /// no attribute at all.
    attribute_filter: Option<Vec<String>>,
    /// Watch descendants too.
    subtree: bool,
    // --- IntersectionObserver options ---
    /// The thresholds, ascending. Default `[0.0]`.
    thresholds: Vec<f64>,
    // --- Last delivered state ---
    /// The last delivered `isIntersecting` value (IntersectionObserver), so a
    /// flip is what delivers.
    last_isect: Option<bool>,
    /// The last delivered number of satisfied thresholds
    /// (IntersectionObserver), so a threshold crossing delivers.
    last_count: Option<u32>,
    /// The last delivered content-rect size (ResizeObserver), so a size
    /// change delivers.
    last_size: Option<(f32, f32)>,
    /// The last delivered border-box size (width, height in px), so a change
    /// of only the border or padding — content box unchanged — still
    /// delivers, matching the spec's "content or border box changed" rule.
    last_border_size: Option<(f32, f32)>,
    // --- The callback side ---
    callback: JsObject,
    observer_obj: JsObject,
}

impl Observation {
    fn new(
        kind: ObserverKind,
        observer_id: ObserverId,
        node_id: u32,
        generation: u64,
        registration: u64,
        callback: JsObject,
        observer_obj: JsObject,
    ) -> Self {
        Self {
            kind,
            observer_id,
            node_id,
            generation,
            registration,
            child_list: false,
            attributes: false,
            attribute_old_value: false,
            attribute_filter: None,
            subtree: false,
            thresholds: vec![0.0],
            last_isect: None,
            last_count: None,
            last_size: None,
            last_border_size: None,
            callback,
            observer_obj,
        }
    }

    /// Does this observation watch a change on `node_id` at all?
    ///
    /// The mutation path uses this to drop records nobody asked for; the
    /// measurement observers answer it themselves from the options.
    fn matches(&self, node_id: u32) -> bool {
        self.node_id == node_id || (self.subtree && arena_descendant_of(self.node_id, node_id))
    }
}

/// Is `node_id` a descendant of `ancestor_id` in the current arena?
fn arena_descendant_of(ancestor_id: u32, node_id: u32) -> bool {
    crate::js::dom::with_active_arena(|arena| {
        let mut current = match arena.get(DomHandle(NodeId::from_raw(node_id))) {
            Some(node) => node.parent_id(),
            None => return false,
        };
        while let Some(parent) = current {
            if parent == ancestor_id {
                return true;
            }
            current = arena
                .get(DomHandle(NodeId::from_raw(parent)))
                .and_then(|node| node.parent_id());
        }
        false
    })
    .unwrap_or(false)
}

/// A raw mutation, recorded the moment it happens.
///
/// This is what the arena's mutation methods push and what the pump filters:
/// plain data, no JS values, tagged with the generation it belongs to.
struct RawRecord {
    generation: u64,
    target: u32,
    kind: RecordKind,
}

/// What changed on a record's target.
#[derive(Clone)]
enum RecordKind {
    /// The child list changed: which children were added, which removed.
    ChildList {
        added: Vec<u32>,
        removed: Vec<u32>,
    },
    /// An attribute was set or removed.
    Attribute {
        name: String,
        old_value: Option<String>,
    },
}

/// Can this record be delivered to the observation, given its options?
///
/// Mirrors `build_mutation_records`: a ChildList record needs `childList`,
/// an Attribute record needs `attributes` plus an `attributeFilter` match.
/// Shared by the pump and `takeRecords()` so both agree on what an
/// observation can receive.
fn record_wanted_by(observation: &Observation, record: &RawRecord) -> bool {
    match &record.kind {
        RecordKind::ChildList { .. } => observation.child_list,
        RecordKind::Attribute { name, .. } => {
            observation.attributes
                && match &observation.attribute_filter {
                    // No `attributeFilter` option: every attribute matches.
                    None => true,
                    // A present filter matches only its listed names; an
                    // empty list matches nothing.
                    Some(names) => names.iter().any(|f| f == name),
                }
        }
    }
}

/// A constructed observer whose callback waits for its first `observe()`.
///
/// `new MutationObserver(callback)` parks the callback and the instance here,
/// keyed by the observer id, so `observe()` can build real observations and
/// the kind stays readable before any target is observed. The entry lives
/// until [`reset`]: an observer stays usable after `disconnect()`, as the
/// spec allows.
#[derive(Clone)]
struct Parked {
    callback: JsObject,
    observer_obj: JsObject,
    kind: ObserverKind,
    /// Thresholds the IntersectionObserver constructor was given, held until
    /// the first `observe()`; per-`observe()` options override them. Empty
    /// for the other kinds and for a constructor without usable options.
    thresholds: Vec<f64>,
    /// The registration generation this observer is on: its own counter,
    /// bumped by this observer's `disconnect()` alone. Every `observe()`
    /// stamps the generation it runs under, so a pump that claimed records
    /// before a callback disconnected and re-observed sees a mismatch and
    /// drops the pre-disconnect records — while a `disconnect()` on
    /// *another* observer leaves this generation (and any delivery pending
    /// on it) untouched.
    registration: std::cell::Cell<u64>,
}

thread_local! {
    /// Every observation ever registered, by id.
    static OBSERVATIONS: RefCell<FxHashMap<ObserverId, Observation>> =
        RefCell::new(FxHashMap::default());
    /// Constructed observers, by observer id, until reset.
    static PARKED: RefCell<FxHashMap<ObserverId, Parked>> =
        RefCell::new(FxHashMap::default());
    /// Raw mutation records, keyed by observer-instance id: each observer's
    /// records live in their own queue, in the order they happened, so
    /// `takeRecords()` on one observer never drains another's. Within one
    /// observer the queue is shared between its observations, and each picks
    /// what its own options ask for without consuming another's.
    static QUEUES: RefCell<FxHashMap<ObserverId, Vec<RawRecord>>> =
        RefCell::new(FxHashMap::default());
    /// The next observer id to hand out.
    static NEXT_OBSERVER_ID: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
    /// The document generation observations belong to.
    static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The generation observations registered under belong to.
pub fn current_generation() -> u64 {
    GENERATION.with(|generation| generation.get())
}

/// Start a new document generation.
///
/// Returns the generation this document replaced. Mirrors
/// [`super::xhr::advance_generation`]: the caller loads the new document, then
/// restores the new generation with [`set_generation`].
pub fn advance_generation() -> u64 {
    GENERATION.with(|generation| {
        let previous = generation.get();
        generation.set(previous.wrapping_add(1));
        previous
    })
}

/// Put observations back on a given generation.
///
/// Paired with [`advance_generation`] around a framed-document build.
pub fn set_generation(generation: u64) {
    GENERATION.with(|slot| slot.set(generation));
}

/// Clear the observer tables.
///
/// Called when a page is replaced or torn down, alongside the timer and XHR
/// resets. The generation is bumped so records queued under the old document
/// are dropped even if they outlive the reset. The parked observers — and
/// with them every registration generation — are cleared too, and the
/// observation table is empty, so nothing registered before the reset can
/// match a later delivery.
pub fn reset() {
    OBSERVATIONS.with(|observations| observations.borrow_mut().clear());
    PARKED.with(|parked| parked.borrow_mut().clear());
    QUEUES.with(|queues| queues.borrow_mut().clear());
    GENERATION.with(|generation| {
        generation.set(generation.get().wrapping_add(1));
    });
}

/// Start a fresh registration generation for one observer, invalidating
/// every observation it registered before the call.
///
/// Called by `disconnect()`: a pump that claimed records under an older
/// stamp drops them even if the same observer instance re-registers before
/// the pump's callbacks run. Only this observer's generation moves, so
/// other observers' pending deliveries are unaffected.
fn bump_registration(id: ObserverId) {
    PARKED.with(|parked| {
        if let Some(entry) = parked.borrow_mut().get_mut(&id) {
            entry.registration.set(entry.registration.get().wrapping_add(1));
        }
    });
}

// ---------------------------------------------------------------------------
// Mutation recording (called from the arena's mutation methods)
// ---------------------------------------------------------------------------

/// Record a child-list change on `target`.
pub(crate) fn note_children_changed(target: u32, added: Vec<u32>, removed: Vec<u32>) {
    if added.is_empty() && removed.is_empty() {
        return;
    }
    note_record(
        target,
        RecordKind::ChildList { added, removed },
    );
}

/// Record an attribute change on `target`.
pub(crate) fn note_attribute_changed(target: u32, name: &str, old_value: Option<String>) {
    note_record(
        target,
        RecordKind::Attribute {
            name: name.to_string(),
            old_value,
        },
    );
}

/// Push a raw record into every MutationObserver's own queue.
///
/// Measurement observers never queue records, so their instances are skipped.
/// Records pushed before an observer's first `observe()` land in its queue
/// but are not delivered: the pump only claims records for observations that
/// exist at pump time.
fn note_record(target: u32, kind: RecordKind) {
    let generation = current_generation();
    // Collect the instance ids first, so the OBSERVATIONS borrow ends before
    // the queues are touched.
    let mutation_ids: Vec<ObserverId> = OBSERVATIONS.with(|observations| {
        let mut ids: Vec<ObserverId> = observations
            .borrow()
            .values()
            .filter(|observation| matches!(observation.kind, ObserverKind::Mutation))
            .map(|observation| observation.observer_id)
            .collect();
        // One observer can hold several observations (one per `observe()`
        // call); the record must still be queued exactly once for it, so the
        // instance ids are deduplicated before the queues are pushed.
        ids.sort_unstable();
        ids.dedup();
        ids
    });
    if mutation_ids.is_empty() {
        return;
    }
    QUEUES.with(|queues| {
        let mut queues = queues.borrow_mut();
        for observer_id in mutation_ids {
            queues
                .entry(observer_id)
                .or_default()
                .push(RawRecord {
                    generation,
                    target,
                    kind: kind.clone(),
                });
        }
    });
}

/// Whether any observation is registered at all.
///
/// The arena's mutation methods call this first: with no observers there is
/// nothing to record, and the common case (a page with no observers) pays
/// nothing.
pub fn any_registered() -> bool {
    OBSERVATIONS.with(|observations| !observations.borrow().is_empty())
}

/// Whether there is nothing for the pump to do at all.
///
/// No observations and no queued records: [`crate::page::Page::pump_observers`]
/// returns early on this, so pages without observers skip the activation and
/// bookkeeping the pump would otherwise do.
pub fn nothing_to_pump() -> bool {
    let observations_empty =
        OBSERVATIONS.with(|observations| observations.borrow().is_empty());
    let queues_empty = QUEUES.with(|queues| queues.borrow().is_empty());
    observations_empty && queues_empty
}

// ---------------------------------------------------------------------------
// The pump
// ---------------------------------------------------------------------------

/// The layout rect of a target, in document coordinates.
///
/// The pump subtracts the scroll offset to turn this into the viewport rect
/// the observers report. A target with no box measures as an empty rect at
/// the origin.
fn target_rect(layout_root: &LayoutNode, node_id: u32) -> Rect {
    find_layout_rect_by_dom_id(layout_root, node_id).unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0))
}

/// Run every observer whose target changed.
///
/// Called from the redraw cycle (through
/// [`crate::page::Page::pump_observers`]), after timers and XHR have been
/// delivered. `scroll` is the window's scroll offset; `view_width` and
/// `view_height` are the viewport size. Returns whether any callback ran, so
/// the caller can recompose.
///
/// The order is fixed: mutation records are filtered and delivered first (in
/// observation order), then the measurement observers measure and deliver.
/// Records queued *during* a mutation callback stay in the queue for the next
/// pump, so a callback that mutates the DOM does not re-enter itself.
pub fn pump(
    context: &mut Context,
    arena: &DomArena,
    layout_root: &LayoutNode,
    scroll: Option<(f32, f32)>,
    view_width: f32,
    view_height: f32,
) -> bool {
    let generation = current_generation();

    // ---- MutationObserver: each observer's own queue ----
    //
    // Each observer instance's queue is taken once, then merged into a single
    // delivery: every observation of the observer claims the records its own
    // options ask for, without consuming what another observation claims, and
    // the observer's callback runs once per pump with the merged list. Two
    // observers on the same element each get the records they asked for.
    // Records from an earlier generation are dropped with the queue.
    let taken: Vec<(ObserverId, Vec<RawRecord>)> = QUEUES.with(|queues| {
        let mut queues = queues.borrow_mut();
        // Empty queues carry nothing; drop them so `nothing_to_pump` stays
        // accurate for the next call.
        queues.retain(|_, queue| !queue.is_empty());
        let mut taken = Vec::new();
        for (observer_id, queue) in queues.iter_mut() {
            taken.push((*observer_id, std::mem::take(queue)));
        }
        // The hash map iterates in a random order; the delivery order follows
        // the order the script registered things (observer ids are handed out
        // monotonically), so callbacks run in the same order pump after pump.
        taken.sort_by_key(|(observer_id, _)| *observer_id);
        taken
    });
    // One entry per observer with records to deliver: the callback side
    // (shared by all of the observer's observations) and the merged record
    // array, already built. The delivery loop below runs script, and a
    // callback that mutates the DOM pushes fresh records into a fresh queue;
    // those survive for the next pump.
    let mut deliveries: Vec<(JsObject, JsObject, JsArray, ObserverId, u64)> = Vec::new();
    {
        let observations = OBSERVATIONS.with(|observations| observations.borrow().clone());
        for (observer_id, mut queue) in taken {
            // Records from an earlier document generation are never
            // delivered; drop them here so they cannot be offered again.
            queue.retain(|record| record.generation == generation);
            // This observer's observations, in the order the script made them
            // (observation keys are handed out monotonically). The first
            // observation whose options want a record claims it, so each
            // record reaches the observer once, built under the claiming
            // observation's options.
            let mut mine: Vec<(ObserverId, &Observation)> = observations
                .iter()
                .filter(|(_, observation)| {
                    observation.observer_id == observer_id
                        && observation.kind == ObserverKind::Mutation
                        && observation.generation == generation
                })
                .map(|(obs_key, observation)| (*obs_key, observation))
                .collect();
            mine.sort_by_key(|(obs_key, _)| *obs_key);
            let mut claimed = vec![false; queue.len()];
            let mut records: Vec<JsObject> = Vec::new();
            let mut callback_side: Option<(JsObject, JsObject, u64)> = None;
            for (_, observation) in &mine {
                if !observation.child_list && !observation.attributes {
                    // Nothing this observation asked for can match a record.
                    continue;
                }
                // Two passes, not one iterator chain: the filter reads
                // `claimed` while the map writes it, and one chain would
                // hold both borrows at once.
                let matched_indices: Vec<usize> = queue
                    .iter()
                    .enumerate()
                    .filter(|(index, record)| {
                        !claimed[*index]
                            && observation.matches(record.target)
                            && record_wanted_by(observation, record)
                    })
                    .map(|(index, _)| index)
                    .collect();
                let matched: Vec<RawRecord> = matched_indices
                    .iter()
                    .map(|index| {
                        claimed[*index] = true;
                        let record = &queue[*index];
                        RawRecord {
                            generation: record.generation,
                            target: record.target,
                            kind: record.kind.clone(),
                        }
                    })
                    .collect();
                if matched.is_empty() {
                    continue;
                }
                callback_side = Some((
                    observation.callback.clone(),
                    observation.observer_obj.clone(),
                    observation.registration,
                ));
                records.extend(build_mutation_records(context, arena, observation, matched));
            }
            if records.is_empty() {
                continue;
            }
            let Some((callback, observer_obj, registration)) = callback_side else {
                continue;
            };
            // Build the argument array before calling the callback: the
            // callback takes `context` mutably, and the array build needs it
            // too.
            let array = JsArray::from_iter(
                records.into_iter().map(JsValue::from).collect::<Vec<JsValue>>(),
                context,
            );
            deliveries.push((callback, observer_obj, array, observer_id, registration));
        }
    }
    // The taken queues are not put back: every record has now been offered to
    // every observation of its observer, so unclaimed records (the observers
    // were removed, or nothing matched them) are dropped here, and ignored
    // mutations cannot pile up for the life of the document.

    let mut delivered = false;

    // Deliver the mutation callbacks: one per observer per pump, with the
    // merged record array.
    for (callback, observer_obj, array, observer_id, registration) in deliveries {
        // A callback earlier in this same pump may have called
        // `disconnect()` on *this* observer (or its document was replaced),
        // which removes its observations from OBSERVATIONS. The spec
        // delivers nothing to a disconnected observer, so skip it: its
        // records were already dropped with the taken queues above. The
        // stamp check goes one step further: a callback that disconnected
        // *and* re-observed the same instance leaves fresh observations
        // behind, but those carry the observer's newer registration
        // generation, so the records claimed before the disconnect are not
        // the new registration's to receive. The generation belongs to this
        // observer alone, so a `disconnect()` on a different observer leaves
        // this delivery's stamp — and the delivery — untouched.
        let still_connected = OBSERVATIONS.with(|observations| {
            observations
                .borrow()
                .values()
                .any(|observation| {
                    observation.observer_id == observer_id
                        && observation.registration == registration
                })
        });
        if !still_connected {
            continue;
        }
        // The standard signature is `callback(records, observer)`.
        let observer_value = JsValue::from(observer_obj.clone());
        delivered |= deliver_callback(
            context,
            &callback,
            &observer_obj,
            &[JsValue::from(array), observer_value],
        );
    }

    // ---- IntersectionObserver / ResizeObserver: measure and deliver ----
    //
    // These read the layout and compare against the last delivered state, so
    // no queue is involved: the state lives on the observation.
    let mut measurement_ids: Vec<ObserverId> = OBSERVATIONS.with(|observations| {
        observations
            .borrow()
            .iter()
            .filter(|(_, observation)| {
                observation.generation == generation
                    && matches!(observation.kind, ObserverKind::Intersection | ObserverKind::Resize)
            })
            .map(|(id, _)| *id)
            .collect()
    });
    // The hash map iterates in a random order; observation keys are handed out
    // monotonically, so sorting them makes the delivery order follow the order
    // the script registered the observations — the same order pump after pump.
    measurement_ids.sort_unstable();

    // The rects the measurement observers see and report are in viewport
    // coordinates, the way `getBoundingClientRect()` reports them: layout
    // rects are in document coordinates (the painter applies the scroll at
    // paint time), so the scroll offset is subtracted below. No scroll
    // offset yet (tests, or a page that never scrolled) means the viewport
    // at the origin. Intersection geometry (overlap, area, ratio) is
    // translation-invariant, so the measurement itself is unaffected.
    let (scroll_x, scroll_y) = scroll.unwrap_or((0.0, 0.0));
    let root_rect = Rect::new(0.0, 0.0, view_width, view_height);

    for observer_id in measurement_ids {
        let observation =
            OBSERVATIONS.with(|observations| observations.borrow().get(&observer_id).cloned());
        let Some(observation) = observation else {
            continue;
        };
        let target_rect = target_rect(layout_root, observation.node_id).to_viewport(scroll_x, scroll_y);
        match observation.kind {
            ObserverKind::Intersection => {
                let Some(entry) = intersection_entry(&observation, observer_id, target_rect, root_rect) else {
                    continue;
                };
                let value =
                    JsValue::from(build_intersection_entry_object(context, &observation, entry));
                // The standard signature is `callback(entries, observer)`.
                let entries = JsArray::from_iter(vec![value], context);
                let observer_value = JsValue::from(observation.observer_obj.clone());
                delivered |= deliver_callback(
                    context,
                    &observation.callback,
                    &observation.observer_obj,
                    &[JsValue::from(entries), observer_value],
                );
                // The observation's state was updated inside the entry
                // builder; nothing else to do here.
            }
            ObserverKind::Resize => {
                let Some(entry) = resize_entry(&observation, observer_id, layout_root, observation.node_id) else {
                    continue;
                };
                let value =
                    JsValue::from(build_resize_entry_object(context, &observation, entry));
                // The standard signature is `callback(entries, observer)`.
                let entries = JsArray::from_iter(vec![value], context);
                let observer_value = JsValue::from(observation.observer_obj.clone());
                delivered |= deliver_callback(
                    context,
                    &observation.callback,
                    &observation.observer_obj,
                    &[JsValue::from(entries), observer_value],
                );
            }
            ObserverKind::Mutation => {}
        }
    }

    delivered
}

/// One IntersectionObserver entry's measured state, before it is turned into
/// a JS object. The measured rects travel with the state so the entry builder
/// does not need to measure again (or reach for the arena).
struct IntersectionState {
    isect: bool,
    ratio: f64,
    intersection_rect: Rect,
    /// The target's layout rect (`boundingClientRect`).
    target_rect: Rect,
    /// The root's rect (`rootBounds`): the viewport, in viewport coordinates
    /// (its top-left is the origin).
    root_rect: Rect,
}

/// Measure a target against the root and decide whether to deliver.
///
/// Returns `None` when nothing changed since the last delivery. The first
/// delivery always happens (the state starts as `None`), matching the spec:
/// an observer reports its target's state once it starts watching.
fn intersection_entry(
    observation: &Observation,
    obs_key: ObserverId,
    target: Rect,
    root: Rect,
) -> Option<IntersectionState> {
    // `Rect::intersect` is strict: rects that merely touch (or a zero-area
    // target) have no intersection, so the fallback computes the *clamped
    // overlap* instead: the target's box clipped to the root on every axis,
    // each extent never below zero. A line segment crossing the viewport
    // reports the segment's slice of the viewport, and a target sitting
    // exactly on an edge reports a zero-area rect at that edge — the spec
    // reports the intersection rect at the overlap's position, never at the
    // origin. (Clamping changes the area only where the old fallback would
    // have reported the *unclamped* target rect; the strict-overlap answers
    // below are unaffected.)
    //
    // A target whose box lies entirely to the right of, or below, the
    // root's box has no overlap in that axis either (the clamps would
    // cross: left past root.right(), or top past root.bottom()), so it is
    // fully detached: report the empty rect at the origin, the same answer
    // the clamps give when the target is detached to the left of or above
    // the root, rather than a zero-area rect parked at the target's own
    // off-root position.
    let intersection = target.intersect(&root).unwrap_or_else(|| {
        let left = target.x.max(root.x);
        let right = target.right().min(root.right());
        let top = target.y.max(root.y);
        let bottom = target.bottom().min(root.bottom());
        if right < left || bottom < top {
            return Rect::new(0.0, 0.0, 0.0, 0.0);
        }
        Rect::new(
            left,
            top,
            (right - left).max(0.0),
            (bottom - top).max(0.0),
        )
    });
    // A target with area intersects when the overlap has area. A zero-area
    // target (a line or a point) has a zero-area overlap even when it lies
    // inside the root, so the spec's "the target rect intersects the root
    // rect" is answered here with a strict rect-overlap test instead: the
    // rects must genuinely cross; edge-touching does not count.
    let isect = if target.area() > 0.0 {
        intersection.area() > 0.0
    } else {
        target.x < root.right()
            && target.right() > root.x
            && target.y < root.bottom()
            && target.bottom() > root.y
    };
    let ratio = if target.area() > 0.0 {
        (intersection.area() as f64 / target.area() as f64).clamp(0.0, 1.0)
    } else {
        if isect { 1.0 } else { 0.0 }
    };
    let count = observation
        .thresholds
        .iter()
        .filter(|threshold| ratio >= **threshold)
        .count() as u32;

    let changed = observation.last_isect != Some(isect) || observation.last_count != Some(count);
    if !changed {
        return None;
    }
    // Record the new state before the callback runs: a callback that reads
    // the observation sees what was just delivered. The table is keyed by the
    // observation's own key, not by the shared observer-instance id.
    OBSERVATIONS.with(|observations| {
        if let Some(stored) = observations.borrow_mut().get_mut(&obs_key) {
            stored.last_isect = Some(isect);
            stored.last_count = Some(count);
        }
    });
    Some(IntersectionState {
        isect,
        ratio,
        intersection_rect: intersection,
        target_rect: target,
        root_rect: root,
    })
}

/// One ResizeObserver entry's measured state, before it is turned into a JS
/// object.
struct ResizeState {
    content: Rect,
    border: Rect,
}

/// Measure a target's content box and decide whether to deliver.
///
/// Returns `None` when neither the content box nor the border box changed
/// size since the last delivery. The first delivery always happens. The spec
/// delivers on "content or border box changed", so a change of only the
/// padding or border — content box untouched — still delivers. The border box
/// travels with the state so the entry can report `borderBoxSize` without
/// measuring again.
fn resize_entry(
    observation: &Observation,
    obs_key: ObserverId,
    layout_root: &LayoutNode,
    node_id: u32,
) -> Option<ResizeState> {
    let (content, border) = match find_layout_box_by_dom_id(layout_root, node_id) {
        Some(found) => (found.content_box(), found.border_box()),
        None => (Rect::new(0.0, 0.0, 0.0, 0.0), Rect::new(0.0, 0.0, 0.0, 0.0)),
    };
    let content_changed = observation.last_size != Some((content.width, content.height));
    let border_changed = observation.last_border_size != Some((border.width, border.height));
    if !content_changed && !border_changed {
        return None;
    }
    // Keyed by the observation's own key, not the shared observer-instance id.
    OBSERVATIONS.with(|observations| {
        if let Some(stored) = observations.borrow_mut().get_mut(&obs_key) {
            stored.last_size = Some((content.width, content.height));
            stored.last_border_size = Some((border.width, border.height));
        }
    });
    Some(ResizeState { content, border })
}

/// Turn a raw record into the JS object a MutationObserver callback sees.
///
/// The record's `target` is a fresh element object; `addedNodes` and
/// `removedNodes` are arrays of fresh element objects. Records the observer's
/// options exclude (a `childList` record when `childList` is false, an
/// attribute record when `attributes` is false or the name is filtered out)
/// are skipped, so the array holds only what was asked for.
fn build_mutation_records(
    context: &mut Context,
    arena: &DomArena,
    observation: &Observation,
    matched: Vec<RawRecord>,
) -> Vec<JsObject> {
    let mut records = Vec::new();
    for record in matched {
        match record.kind {
            RecordKind::ChildList { added, removed } => {
                if !observation.child_list {
                    continue;
                }
                let Ok(target) = crate::js::dom::create_element_object(context, record.target)
                else {
                    continue;
                };
                let Ok(added_nodes) = build_node_array(context, arena, &added) else {
                    continue;
                };
                let Ok(removed_nodes) = build_node_array(context, arena, &removed) else {
                    continue;
                };
                let record_object = ObjectInitializer::new(context).build();
                set_record_property(
                    context,
                    &record_object,
                    "type",
                    JsValue::from(js_string!("childList")),
                );
                set_record_property(context, &record_object, "target", target.into());
                set_record_property(context, &record_object, "addedNodes", added_nodes.into());
                set_record_property(context, &record_object, "removedNodes", removed_nodes.into());
                set_record_property(context, &record_object, "attributeName", JsValue::null());
                set_record_property(
                    context,
                    &record_object,
                    "attributeNamespace",
                    JsValue::null(),
                );
                set_record_property(context, &record_object, "oldValue", JsValue::null());
                set_record_property(context, &record_object, "previousSibling", JsValue::null());
                set_record_property(context, &record_object, "nextSibling", JsValue::null());
                records.push(record_object);
            }
            RecordKind::Attribute { name, old_value } => {
                if !observation.attributes {
                    continue;
                }
                if let Some(names) = &observation.attribute_filter {
                    if !names.iter().any(|f| f == &name) {
                        continue;
                    }
                }
                let Ok(target) = crate::js::dom::create_element_object(context, record.target)
                else {
                    continue;
                };
                let record_object = ObjectInitializer::new(context).build();
                set_record_property(
                    context,
                    &record_object,
                    "type",
                    JsValue::from(js_string!("attributes")),
                );
                set_record_property(context, &record_object, "target", target.into());
                // Build the empty arrays before the property calls: each call
                // borrows `context` mutably, and the array build needs it too.
                let empty_added = JsValue::from(JsArray::new(context));
                let empty_removed = JsValue::from(JsArray::new(context));
                set_record_property(context, &record_object, "addedNodes", empty_added);
                set_record_property(context, &record_object, "removedNodes", empty_removed);
                set_record_property(
                    context,
                    &record_object,
                    "attributeName",
                    JsValue::from(js_string!(name)),
                );
                set_record_property(
                    context,
                    &record_object,
                    "attributeNamespace",
                    JsValue::null(),
                );
                let old = match old_value {
                    Some(value) if observation.attribute_old_value => {
                        JsValue::from(js_string!(value))
                    }
                    _ => JsValue::null(),
                };
                set_record_property(context, &record_object, "oldValue", old);
                set_record_property(context, &record_object, "previousSibling", JsValue::null());
                set_record_property(context, &record_object, "nextSibling", JsValue::null());
                records.push(record_object);
            }
        }
    }
    records
}

/// A JS array of element objects for a list of node ids.
///
/// Node ids that no longer exist in the arena (removed before the pump ran)
/// are skipped rather than failing the whole record.
fn build_node_array(
    context: &mut Context,
    arena: &DomArena,
    ids: &[u32],
) -> Result<JsArray, JsError> {
    let mut array = JsArray::new(context);
    for id in ids {
        if arena.get(DomHandle(NodeId::from_raw(*id))).is_none() {
            continue;
        }
        let element = crate::js::dom::create_element_object(context, *id)?;
        array.push(JsValue::from(element), context)?;
    }
    Ok(array)
}

/// Set a property on a record object, ignoring failures.
///
/// Record objects are plain data the callback reads; a property that cannot
/// be set (a frozen object, say) is not worth failing the whole record for.
fn set_record_property(context: &mut Context, object: &JsObject, name: &str, value: JsValue) {
    let _ = object.set(js_string!(name.to_string()), value, false, context);
}

/// Build the JS object for one IntersectionObserver entry.
fn build_intersection_entry_object(
    context: &mut Context,
    observation: &Observation,
    state: IntersectionState,
) -> JsObject {
    let target = crate::js::dom::create_element_object(context, observation.node_id)
        .unwrap_or_else(|_| empty_element(context));
    let object = ObjectInitializer::new(context).build();
    set_record_property(context, &object, "target", target.into());
    // Build the rects before the property calls: each call borrows `context`
    // mutably, and the rect builds need it too.
    let bounding = rect_value(context, &state.target_rect);
    let root_bounds = rect_value(context, &state.root_rect);
    let intersection = rect_value(context, &state.intersection_rect);
    set_record_property(context, &object, "boundingClientRect", bounding);
    set_record_property(context, &object, "rootBounds", root_bounds);
    set_record_property(context, &object, "intersectionRect", intersection);
    set_record_property(context, &object, "intersectionRatio", JsValue::from(state.ratio));
    set_record_property(
        context,
        &object,
        "isIntersecting",
        JsValue::from(state.isect),
    );
    // `time` is always 0: the engine has no `performance` clock to read.
    set_record_property(context, &object, "time", JsValue::from(0.0_f64));
    object
}

/// Build the JS object for one ResizeObserver entry.
fn build_resize_entry_object(
    context: &mut Context,
    observation: &Observation,
    state: ResizeState,
) -> JsObject {
    let target = crate::js::dom::create_element_object(context, observation.node_id)
        .unwrap_or_else(|_| empty_element(context));
    let object = ObjectInitializer::new(context).build();
    set_record_property(context, &object, "target", target.into());
    // Build the rects before the property calls: both borrow `context`.
    let content = rect_value(context, &state.content);
    set_record_property(context, &object, "contentRect", content);
    // The three size arrays. Each holds one `{ inlineSize, blockSize }`
    // object per observed box (one here). The two box arrays report the
    // content and border boxes as laid out; `devicePixelContentBoxSize`
    // would be the content box scaled by the device pixel ratio, but the
    // engine has no device pixel ratio to read, so it reports the content
    // box at 1.0.
    let content_size = size_array(context, state.content.width, state.content.height);
    set_record_property(context, &object, "contentBoxSize", content_size);
    let border_size = size_array(context, state.border.width, state.border.height);
    set_record_property(context, &object, "borderBoxSize", border_size);
    let device_size = size_array(context, state.content.width, state.content.height);
    set_record_property(context, &object, "devicePixelContentBoxSize", device_size);
    object
}

/// One entry's `{ inlineSize, blockSize }` object, as a one-element array —
/// the shape the spec's `*BoxSize` attributes have.
fn size_array(context: &mut Context, inline_size: f32, block_size: f32) -> JsValue {
    let size = ObjectInitializer::new(context)
        .property(js_string!("inlineSize"), inline_size as f64, Attribute::all())
        .property(js_string!("blockSize"), block_size as f64, Attribute::all())
        .build();
    let array = JsArray::from_iter([JsValue::from(size)], context);
    JsValue::from(array)
}

/// A rect as a JS object with the eight rect properties.
fn rect_value(context: &mut Context, rect: &Rect) -> JsValue {
    let object = ObjectInitializer::new(context)
        .property(js_string!("x"), rect.x as f64, Attribute::all())
        .property(js_string!("y"), rect.y as f64, Attribute::all())
        .property(js_string!("width"), rect.width as f64, Attribute::all())
        .property(js_string!("height"), rect.height as f64, Attribute::all())
        .property(js_string!("top"), rect.y as f64, Attribute::all())
        .property(js_string!("right"), rect.right() as f64, Attribute::all())
        .property(js_string!("bottom"), rect.bottom() as f64, Attribute::all())
        .property(js_string!("left"), rect.x as f64, Attribute::all())
        .build();
    JsValue::from(object)
}

/// An empty element object, for when the arena cannot build one.
fn empty_element(context: &mut Context) -> JsObject {
    ObjectInitializer::new(context).build()
}

/// Run one observer callback, logging (not propagating) a throw.
///
/// Mirrors [`super::xhr::fire`]: a callback that throws is logged and the
/// pump moves on. One bad observer must not stop the others.
fn deliver_callback(
    context: &mut Context,
    callback: &JsObject,
    this: &JsObject,
    args: &[JsValue],
) -> bool {
    // `JsObject::call` takes the receiver as a `JsValue`; the clone is a
    // handle copy, not an object copy.
    let this = JsValue::from(this.clone());
    let outcome = callback.call(&this, args, context);
    // A callback may have settled a promise (a fetch answer, a queueMicrotask
    // chain); run the jobs its reactions queued now so the script sees them
    // on this pump rather than the next. Mirrors fetch's delivery.
    context.run_jobs();
    match outcome {
        Err(error) => {
            log::warn!("observer callback threw: {error}");
            // Still counts as delivered: the callback ran, and it may have
            // changed the DOM before it threw. Returning `false` here would
            // let a throwing callback suppress the pump's re-render and hide
            // those changes.
            true
        }
        Ok(_) => true,
    }
}

// ---------------------------------------------------------------------------
// Registration API
// ---------------------------------------------------------------------------

/// Register an observation.
///
/// Shared by the three `observe()` implementations: the options are read from
/// the JS option object, and the observation replaces any earlier one for the
/// same `(observer, target)` pair.
fn observe_node(
    context: &mut Context,
    observer_id: ObserverId,
    node_id: u32,
    kind: ObserverKind,
    options: Option<&JsValue>,
) -> JsResult<()> {
    // The constructor parked the callback and the instance under the observer
    // id; `observe()` reads them back to build the real observation. A missing
    // entry means `observe()` ran on something that was never constructed.
    let parked = PARKED.with(|parked| parked.borrow().get(&observer_id).cloned());
    let Some(parked) = parked else {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "observer is not registered"
        ))));
    };
    let callback = parked.callback;
    let observer_obj = parked.observer_obj;

    let mut observation = Observation::new(
        kind,
        observer_id,
        node_id,
        current_generation(),
        // The observer's own registration generation: a re-`observe()` that
        // replaces an earlier observation keeps the generation, so a delivery
        // a pump already claimed for this observer still matches; only this
        // observer's `disconnect()` moves it on.
        parked.registration.get(),
        callback,
        observer_obj,
    );
    // Thresholds the IntersectionObserver constructor was given apply here,
    // as the default an `observe()` without its own `threshold` option keeps;
    // `apply_options` below overrides them when the call carries one.
    if !parked.thresholds.is_empty() {
        observation.thresholds = parked.thresholds.clone();
    }
    apply_options(context, kind, options, &mut observation)?;

    OBSERVATIONS.with(|observations| {
        let mut observations = observations.borrow_mut();
        // Re-observing the same target replaces the earlier observation, so
        // its options and state start fresh.
        observations.retain(|_, existing| {
            !(existing.observer_id == observer_id && existing.node_id == node_id)
        });
        observations.insert(next_id(), observation);
        Ok::<(), JsError>(())
    })
    .and(Ok(()))
}

/// The next observer id to hand out.
fn next_id() -> ObserverId {
    NEXT_OBSERVER_ID.with(|id| {
        let value = id.get();
        id.set(value.wrapping_add(1));
        value
    })
}

/// The TypeError `MutationObserver.observe()` throws when its options
/// argument is missing, `undefined`, or not an object. Shared by the early
/// returns in [`apply_options`].
fn mutation_options_type_error() -> JsError {
    JsError::from_native(JsNativeError::typ().with_message(
        "Failed to execute 'observe' on 'MutationObserver': parameter 2 is not of type 'Object'",
    ))
}

/// Read an observer's options into an observation.
fn apply_options(
    context: &mut Context,
    kind: ObserverKind,
    options: Option<&JsValue>,
    observation: &mut Observation,
) -> JsResult<()> {
    let Some(options) = options else {
        // MutationObserver.observe() requires an options object: without
        // one every kind stays false, which the spec rejects with a
        // TypeError. The measurement kinds treat a missing options object
        // as the defaults.
        if kind == ObserverKind::Mutation {
            return Err(mutation_options_type_error());
        }
        return Ok(());
    };
    let Some(object) = options.as_object() else {
        // `undefined`, `null` and primitives are not option objects; for
        // MutationObserver the spec rejects them the same way as a missing
        // argument (an empty options dictionary leaves every kind false).
        if kind == ObserverKind::Mutation {
            return Err(mutation_options_type_error());
        }
        return Ok(());
    };

    match kind {
        ObserverKind::Mutation => {
            observation.child_list =
                read_bool(context, &object, js_string!("childList"))?.unwrap_or(false);
            let mut attributes =
                read_bool(context, &object, js_string!("attributes"))?.unwrap_or(false);
            observation.attribute_old_value = read_bool(
                context,
                &object,
                js_string!("attributeOldValue"),
            )?
            .unwrap_or(false);
            observation.subtree =
                read_bool(context, &object, js_string!("subtree"))?.unwrap_or(false);
            // `characterData` is accepted and ignored: text changes replace
            // the child list, which the `childList` path already reports.
            let character_data =
                read_bool(context, &object, js_string!("characterData"))?.unwrap_or(false);
            let character_data_old_value = read_bool(
                context,
                &object,
                js_string!("characterDataOldValue"),
            )?
            .unwrap_or(false);
            let filter = object.get(js_string!("attributeFilter"), context)?;
            // The spec's promotion steps run before the all-false rejection:
            // `attributeOldValue` or `attributeFilter` present implies
            // `attributes`, `characterDataOldValue` present implies
            // `characterData` — so `{ attributeFilter: ['x'] }` alone is a
            // valid observation, while `observe(target, {})` is not.
            let filter_present = !filter.is_undefined() && !filter.is_null();
            if observation.attribute_old_value || filter_present {
                attributes = true;
            }
            let character_data = character_data || character_data_old_value;
            // An observation watching none of the three kinds could never be
            // delivered, so the spec rejects it at `observe()`. Thrown before
            // the observation is stored, so a rejected call leaves no
            // registration behind (and `any_registered()` stays false when
            // this was the only one).
            if !observation.child_list && !attributes && !character_data {
                return Err(JsError::from_native(
                    JsNativeError::typ().with_message(
                        "MutationObserver.observe requires childList, attributes or characterData",
                    ),
                ));
            }
            observation.attributes = attributes;
            if let Some(obj) = filter.as_object() {
                let array = JsArray::from_object(obj.clone())?;
                let length = array.length(context)?;
                let mut names = Vec::new();
                for index in 0..length {
                    let value = array.get(index, context)?;
                    if let Some(name) = value.as_string() {
                        names.push(name.to_std_string_escaped());
                    }
                }
                // Present means present even when empty: the spec's empty
                // filter matches no attribute, while an absent option
                // (`None`) matches all of them.
                observation.attribute_filter = Some(names);
            } else if filter_present {
                // A primitive `attributeFilter` (a string, a number, …)
                // is not a filter: only an object (an array of names)
                // reaches the branch above. Like the other option errors,
                // thrown before the observation is stored, so the rejected
                // call leaves no registration behind.
                return Err(JsError::from_native(
                    JsNativeError::typ().with_message(
                        "MutationObserver.observe requires attributeFilter to be an array",
                    ),
                ));
            }
        }
        ObserverKind::Intersection => {
            // Only `root: null` (the viewport) is supported.
            let root = object.get(js_string!("root"), context)?;
            if !root.is_null_or_undefined() {
                return Err(JsError::from_opaque(JsValue::from(js_string!(
                    "IntersectionObserver: only root: null (the viewport) is supported"
                ))));
            }
            // `rootMargin` is accepted and ignored (documented).
            // The threshold only replaces the constructor's when the option
            // is actually present: `observe(target, {})` must not reset it to
            // the default, so an options object without the key keeps the
            // seeded constructor thresholds (see `observe_node`). `null`
            // counts as absent too, keeping the constructor's values.
            let threshold = object.get(js_string!("threshold"), context)?;
            if !threshold.is_undefined() && !threshold.is_null() {
                observation.thresholds = read_thresholds(context, &object)?;
            }
        }
        ObserverKind::Resize => {}
    }
    Ok(())
}

/// Read a boolean option, tolerating a missing or non-boolean value.
fn read_bool(context: &mut Context, object: &JsObject, name: JsString) -> JsResult<Option<bool>> {
    let value = object.get(name, context)?;
    Ok(value.as_boolean())
}

/// Read the `threshold` option: a number or an array, default `[0.0]`.
///
/// A threshold outside `[0.0, 1.0]` — NaN included — throws a RangeError.
/// Both call sites (the constructor and `observe()`) share this function, so
/// they reject the same values.
fn read_thresholds(context: &mut Context, object: &JsObject) -> JsResult<Vec<f64>> {
    let value = object.get(js_string!("threshold"), context)?;
    if value.is_undefined() {
        return Ok(vec![0.0]);
    }
    let mut thresholds = Vec::new();
    if let Some(obj) = value.as_object() {
        let array = JsArray::from_object(obj.clone())?;
        let length = array.length(context)?;
        for index in 0..length {
            let entry = array.get(index, context)?;
            if let Some(number) = entry.as_number() {
                check_threshold(number)?;
                thresholds.push(number);
            }
        }
    } else if let Some(number) = value.as_number() {
        check_threshold(number)?;
        thresholds.push(number);
    }
    if thresholds.is_empty() {
        thresholds.push(0.0);
    }
    thresholds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(thresholds)
}

/// One threshold value: must be a number within `[0.0, 1.0]`.
///
/// `!(0.0..=1.0).contains(&number)` is false for NaN, so NaN throws here too.
fn check_threshold(number: f64) -> JsResult<()> {
    if !(0.0..=1.0).contains(&number) {
        return Err(JsError::from_native(
            JsNativeError::range().with_message("threshold must be between 0 and 1"),
        ));
    }
    Ok(())
}

/// Build one observer type's prototype object and hang it on its constructor.
///
/// The methods listed for the type are installed on the prototype (not on
/// each instance, so `instanceof` still holds: under `new`, the instance's
/// prototype is this object — the constructor sets it, see
/// `observer_constructor`). A `constructor` property pointing back at the
/// type's constructor function is installed too, as the spec's prototypes
/// carry. Each type gets exactly the methods the spec gives it: the caller
/// lists them, so MutationObserver's prototype has no `unobserve` and
/// ResizeObserver's has no `takeRecords`.
fn install_prototype(
    context: &mut Context,
    constructor: &JsValue,
    methods: &[(&str, usize, NativeFunctionPointer)],
) {
    let Some(object) = constructor.as_object() else {
        return;
    };
    let prototype = {
        let mut initializer = ObjectInitializer::new(context);
        for (name, length, function) in methods {
            initializer.function(
                NativeFunction::from_fn_ptr(*function),
                js_string!(*name),
                *length,
            );
        }
        // The spec's prototypes carry `constructor` as writable and
        // configurable but NOT enumerable: a `for..in` over the prototype
        // must list the methods only, and `Object.keys` must not show it.
        initializer.property(
            js_string!("constructor"),
            constructor.clone(),
            Attribute::WRITABLE | Attribute::CONFIGURABLE,
        );
        initializer.build()
    };
    let _ = object.set(
        js_string!("prototype"),
        JsValue::from(prototype),
        false,
        context,
    );
}

// ---------------------------------------------------------------------------
// Install: the three constructors
// ---------------------------------------------------------------------------

/// Install the three observer constructors on the context and `window`.
///
/// Mirrors [`super::xhr::install`]: the constructors are registered as global
/// properties and through `set_window_property`, so a script reaches them both
/// bare and through `window`.
pub fn install(context: &mut Context) -> Result<(), JsError> {
    let realm = context.realm().clone();

    let mutation_constructor = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(mutation_observer_constructor),
    )
    .name(js_string!("MutationObserver"))
    .length(0)
    .constructor(true)
    .build();
    let mutation_constructor = JsValue::from(mutation_constructor);

    let intersection_constructor = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(intersection_observer_constructor),
    )
    .name(js_string!("IntersectionObserver"))
    .length(0)
    .constructor(true)
    .build();
    let intersection_constructor = JsValue::from(intersection_constructor);

    let resize_constructor = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(resize_observer_constructor),
    )
    .name(js_string!("ResizeObserver"))
    .length(0)
    .constructor(true)
    .build();
    let resize_constructor = JsValue::from(resize_constructor);

    // Each type's prototype carries exactly the methods the spec gives that
    // type — not one shared set of four: MutationObserver has no
    // `unobserve`, ResizeObserver has no `takeRecords`. The prototypes also
    // carry `constructor`, so `observer.constructor === MutationObserver`
    // (and friends) holds alongside `instanceof`.
    install_prototype(
        context,
        &mutation_constructor,
        &[
            ("observe", 2, observe_method),
            ("disconnect", 0, disconnect_method),
            ("takeRecords", 0, take_records_method),
        ],
    );
    install_prototype(
        context,
        &intersection_constructor,
        &[
            ("observe", 2, observe_method),
            ("unobserve", 1, unobserve_method),
            ("disconnect", 0, disconnect_method),
            ("takeRecords", 0, take_records_method),
        ],
    );
    install_prototype(
        context,
        &resize_constructor,
        &[
            ("observe", 2, observe_method),
            ("unobserve", 1, unobserve_method),
            ("disconnect", 0, disconnect_method),
        ],
    );

    context.register_global_property(
        js_string!("MutationObserver"),
        mutation_constructor.clone(),
        Attribute::all(),
    )?;
    crate::js::dom::set_window_property(context, "MutationObserver", mutation_constructor);

    context.register_global_property(
        js_string!("IntersectionObserver"),
        intersection_constructor.clone(),
        Attribute::all(),
    )?;
    crate::js::dom::set_window_property(
        context,
        "IntersectionObserver",
        intersection_constructor,
    );

    context.register_global_property(
        js_string!("ResizeObserver"),
        resize_constructor.clone(),
        Attribute::all(),
    )?;
    crate::js::dom::set_window_property(context, "ResizeObserver", resize_constructor);

    Ok(())
}

/// `new MutationObserver(callback)`.
///
/// Creates the observer instance and stores its callback; `observe()` then
/// registers the `(observer, target)` pairs. The instance carries `__obs_id`,
/// the id every method reads back.
fn mutation_observer_constructor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    observer_constructor(this, args, ObserverKind::Mutation, context)
}

/// `new IntersectionObserver(callback[, options])`.
fn intersection_observer_constructor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    observer_constructor(this, args, ObserverKind::Intersection, context)
}

/// `new ResizeObserver(callback)`.
fn resize_observer_constructor(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    observer_constructor(this, args, ObserverKind::Resize, context)
}

/// The shared constructor body: read the callback, build the instance.
///
/// The instance is a plain object carrying only `__obs_id` (READONLY, like
/// the XHR handle); the four methods live on the constructor's `prototype`
/// object (see [`install`]), so `instanceof` holds. The callback is parked
/// under the observer id (see [`store_callback`]), not on the instance, so
/// the instance stays a plain data object.
fn observer_constructor(
    this: &JsValue,
    args: &[JsValue],
    kind: ObserverKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    if this.as_object().is_none() {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "observer constructor called without new"
        ))));
    }

    // The callback is the first argument; it must be callable. It is parked
    // under the observer id so `observe()` can build real observations from
    // it; the instance itself needs no property for it.
    let callback = match args.first().and_then(JsValue::as_object) {
        Some(object) if object.is_callable() => object.clone(),
        _ => {
            return Err(JsError::from_opaque(JsValue::from(js_string!(
                "observer constructor needs a callback function"
            ))));
        }
    };

    // The second argument is the options object. IntersectionObserver reads
    // it here: an unsupported `root` throws a TypeError at construction (the
    // spec throws then, not at the first `observe()`), and the `threshold` is
    // held until the first `observe()`, so `observe(target)` without options
    // still gets the constructor's thresholds. Non-object options are
    // tolerated and ignored, like [`apply_options`].
    let mut held_thresholds = Vec::new();
    if kind == ObserverKind::Intersection {
        if let Some(object) = args.get(1).and_then(JsValue::as_object) {
            let root = object.get(js_string!("root"), context)?;
            if !root.is_null_or_undefined() {
                return Err(JsError::from_opaque(JsValue::from(js_string!(
                    "IntersectionObserver: only root: null (the viewport) is supported"
                ))));
            }
            held_thresholds = read_thresholds(context, &object)?;
        }
    }

    let id = next_id();

    let instance = ObjectInitializer::new(context)
        .property(
            js_string!("__obs_id"),
            JsValue::new(id as f64),
            boa_engine::property::Attribute::READONLY,
        )
        .build();

    // The instance's prototype is the constructor's `prototype` object — the
    // one `install()` put the four methods on — so
    // `observer instanceof MutationObserver` (and friends) holds. Under
    // `new`, boa passes the constructor function itself as `this` (it is the
    // `new.target`), and the object this function returns becomes the `new`
    // result as-is, so the prototype link has to be set here, by hand.
    if let Some(constructor) = this.as_object() {
        let prototype = constructor.get(js_string!("prototype"), context)?;
        if let Some(proto) = prototype.as_object() {
            instance.set_prototype(Some(proto.clone()));
        }
    }

    // Park the callback (and the instance, for `this`) under the observer id,
    // so `observe()` can build the real observations from them.
    store_callback(id, kind, callback, instance.clone(), held_thresholds);

    Ok(JsValue::from(instance))
}

/// Park a constructed observer's callback and instance under its id.
///
/// The observation table needs the callback before any target is observed, so
/// the constructor parks it here; `observe()` reads it back when it builds the
/// real observations. The entry lives until [`reset`], so an observer stays
/// usable after `disconnect()`.
fn store_callback(
    id: ObserverId,
    kind: ObserverKind,
    callback: JsObject,
    observer_obj: JsObject,
    thresholds: Vec<f64>,
) {
    PARKED.with(|parked| {
        parked.borrow_mut().insert(
            id,
            Parked {
                callback,
                observer_obj,
                kind,
                thresholds,
                registration: std::cell::Cell::new(0),
            },
        );
    });
}

/// `observer.observe(target[, options])`.
fn observe_method(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(id) = observer_id(this, context)? else {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "observer.observe called on a non-observer"
        ))));
    };
    let Some(target) = args.first() else {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "observe() needs a target"
        ))));
    };
    let Some(node_id) = node_id_of(target, context) else {
        return Err(JsError::from_opaque(JsValue::from(js_string!(
            "observe() target is not an element"
        ))));
    };
    let kind = observer_kind(id);
    observe_node(context, id, node_id, kind, args.get(1))?;
    Ok(JsValue::undefined())
}

/// `observer.unobserve(target)`.
fn unobserve_method(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(id) = observer_id(this, context)? else {
        return Ok(JsValue::undefined());
    };
    let Some(target) = args.first() else {
        return Ok(JsValue::undefined());
    };
    let Some(node_id) = node_id_of(target, context) else {
        return Ok(JsValue::undefined());
    };
    OBSERVATIONS.with(|observations| {
        observations.borrow_mut().retain(|_, observation| {
            !(observation.observer_id == id && observation.node_id == node_id)
        });
    });
    Ok(JsValue::undefined())
}

/// `observer.disconnect()`.
fn disconnect_method(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(id) = observer_id(this, context)? else {
        return Ok(JsValue::undefined());
    };
    OBSERVATIONS.with(|observations| {
        observations
            .borrow_mut()
            .retain(|_, observation| observation.observer_id != id);
    });
    // The spec empties the queue on disconnect: records queued before it are
    // gone, and a later `observe()` on the same observer does not see them
    // again (the pump would otherwise hand pre-disconnect records to the new
    // observations).
    QUEUES.with(|queues| {
        queues.borrow_mut().remove(&id);
    });
    // Bump this observer's registration generation: records a pump claimed
    // *before* this call carry the old stamp, and a callback that
    // disconnected and then re-observed the same instance must not receive
    // them (its fresh observations stamp with the new value, so the pump's
    // stamp check drops the stale records). Other observers keep their own
    // generations, so deliveries they already claimed survive this call.
    bump_registration(id);
    Ok(JsValue::undefined())
}

/// `observer.takeRecords()`.
///
/// MutationObserver returns its queued records; the measurement observers
/// return an empty array (their entries are derived from the current state,
/// not queued).
fn take_records_method(this: &JsValue, _args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(id) = observer_id(this, context)? else {
        return Ok(JsArray::new(context).into());
    };
    let kind = observer_kind(id);
    if kind != ObserverKind::Mutation {
        return Ok(JsArray::new(context).into());
    }
    // MutationObserver: this observer's own queue, emptied. Queues are per
    // observer instance, so records another observer still wants are untouched
    // here. Records this observer's own options exclude (e.g. an
    // `attributeFilter` miss) stay in its queue, as the spec keeps them.
    let generation = current_generation();
    let mut matched = Vec::new();
    QUEUES.with(|queues| {
        let mut queues = queues.borrow_mut();
        let Some(queue) = queues.get_mut(&id) else {
            return;
        };
        queue.retain(|record| {
            if record.generation != generation {
                return false;
            }
            let takes = OBSERVATIONS.with(|observations| {
                observations.borrow().values().any(|observation| {
                    observation.observer_id == id
                        && observation.matches(record.target)
                        && record_wanted_by(observation, record)
                })
            });
            if takes {
                matched.push(RawRecord {
                    generation: record.generation,
                    target: record.target,
                    kind: record.kind.clone(),
                });
            }
            !takes
        });
    });
    // The records may span several observations of this one observer (each
    // `observe()` call adds one); each record is returned once, built by the
    // first observation of this instance that matches it. The observations
    // are in the order the script made them (observation keys are handed out
    // monotonically), so the returned records follow that order pump after
    // pump instead of the hash map's random iteration order.
    let observations: Vec<Observation> = OBSERVATIONS.with(|observations| {
        let mut mine: Vec<(ObserverId, Observation)> = observations
            .borrow()
            .iter()
            .filter(|(_, observation)| observation.observer_id == id)
            .map(|(obs_key, observation)| (*obs_key, observation.clone()))
            .collect();
        mine.sort_by_key(|(obs_key, _)| *obs_key);
        mine.into_iter().map(|(_, observation)| observation).collect()
    });
    let built = crate::js::dom::with_active_arena(|arena| {
        let mut claimed = vec![false; matched.len()];
        let mut records = Vec::new();
        for observation in &observations {
            let mut mine = Vec::new();
            for (index, record) in matched.iter().enumerate() {
                if claimed[index]
                    || !observation.matches(record.target)
                    || !record_wanted_by(observation, record)
                {
                    continue;
                }
                claimed[index] = true;
                mine.push(RawRecord {
                    generation: record.generation,
                    target: record.target,
                    kind: record.kind.clone(),
                });
            }
            if mine.is_empty() {
                continue;
            }
            records.extend(build_mutation_records(context, arena, observation, mine));
        }
        records
    });
    let Some(records) = built else {
        // No arena is active: nothing to build element objects from.
        return Ok(JsArray::new(context).into());
    };
    let array = JsArray::from_iter(
        records
            .into_iter()
            .map(|record| JsValue::from(record))
            .collect::<Vec<JsValue>>(),
        context,
    );
    Ok(array.into())
}

/// The observer id an instance carries, if any.
fn observer_id(this: &JsValue, context: &mut Context) -> JsResult<Option<ObserverId>> {
    let Some(object) = this.as_object() else {
        return Ok(None);
    };
    let value = object.get(js_string!("__obs_id"), context)?;
    Ok(value.as_number().map(|n| n as ObserverId))
}

/// The kind of observer an id belongs to.
///
/// The kind was fixed at construction and lives in `PARKED`; observations
/// carry a copy of it, but before the first `observe()` there are none.
fn observer_kind(id: ObserverId) -> ObserverKind {
    PARKED.with(|parked| parked.borrow().get(&id).map(|parked| parked.kind))
        .unwrap_or(ObserverKind::Mutation)
}

/// The DOM node id an element object carries, if any.
fn node_id_of(value: &JsValue, context: &mut Context) -> Option<u32> {
    let object = value.as_object()?;
    let node_id = object.get(js_string!("__node_id"), context).ok()?;
    node_id.as_number().map(|n| n as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;

    /// A test page that clears the observer registry when it is dropped.
    ///
    /// Every parked callback and observer instance is a `JsObject` handle
    /// into the page's boa context, and the context owns the GC heap those
    /// handles point at. Dropping the page frees that heap, so the handles
    /// must be released while the context is still alive. `Drop::drop` runs
    /// before the `page` field is dropped — exactly that point — so the
    /// registry is cleared on live GC boxes instead of on freed memory.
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

    /// A page with the observer bindings installed and the script run.
    ///
    /// The returned [`TestPage`] clears the observer registry on drop, while
    /// its context is still alive, so no parked handle outlives the GC heap.
    fn page_at(script: &str) -> TestPage {
        reset();
        let mut page = Page::new(
            "<html><body><div id='out'></div><div id='log'></div></body></html>",
            "",
            800.0,
            600.0,
        );
        page.page_url = "https://example.test/".to_string();
        page.eval_script(script);
        TestPage { page }
    }

    /// An attribute on the `#out` element.
    fn attribute(page: &Page, name: &str) -> Option<String> {
        attribute_of(page, "out", name)
    }

    /// An attribute on any element, by id.
    ///
    /// Callbacks report through `setAttribute` so the test reads the result
    /// straight from the arena; `get_attribute` is a pure read and does not
    /// queue mutation records of its own.
    fn attribute_of(page: &Page, id: &str, name: &str) -> Option<String> {
        page.arena
            .find_by_id(id)
            .and_then(|node| page.arena.get_attribute(node, name))
    }

    /// A page with an extra element spliced into the body.
    ///
    /// Mirrors [`page_at`], but the test supplies the extra markup, so
    /// geometry-sensitive tests can place a box with `position: absolute` and
    /// inline offsets. The `#out` and `#log` divs stay available for
    /// reporting.
    fn page_with_extra(extra: &str, script: &str) -> TestPage {
        let html = format!(
            "<html><body>{extra}<div id='out'></div><div id='log'></div></body></html>"
        );
        reset();
        let mut page = Page::new(&html, "", 800.0, 600.0);
        page.page_url = "https://example.test/".to_string();
        page.eval_script(script);
        TestPage { page }
    }

    #[test]
    fn mutation_observer_fires_on_attribute_change() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var observer = new MutationObserver(function (records, observed) {
                out.setAttribute('data-type', records[0].type);
                out.setAttribute('data-name', records[0].attributeName);
                out.setAttribute('data-same', String(observed === observer));
            });
            observer.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
        "#,
        );
        // The mutation is queued; the pump delivers it.
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute(&page, "data-type"),
            Some("attributes".to_string())
        );
        assert_eq!(
            attribute(&page, "data-name"),
            Some("data-x".to_string())
        );
        // The second argument is the observer instance itself.
        assert_eq!(attribute(&page, "data-same"), Some("true".to_string()));
    }

    #[test]
    fn mutation_observer_respects_attribute_filter() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'yes');
            });
            observer.observe(out, { attributes: true, attributeFilter: ['data-x'] });
            out.setAttribute('data-y', '1');
        "#,
        );
        // `data-y` is outside the filter: nothing is delivered.
        page.pump_observers(None);
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
        page.eval_script("document.getElementById('out').setAttribute('data-x', '1')");
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-fired"),
            Some("yes".to_string())
        );
    }

    #[test]
    fn mutation_observer_reports_child_list_changes() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function (records) {
                log.setAttribute('data-added', String(records[0].addedNodes.length));
            });
            observer.observe(out, { childList: true });
            out.textContent = 'hello';
        "#,
        );
        assert!(page.pump_observers(None));
        // textContent replaces the child list; the added child is a text node,
        // which the record reports as a node object.
        assert_eq!(
            attribute_of(&page, "log", "data-added"),
            Some("1".to_string())
        );
    }

    #[test]
    fn intersection_observer_fires_on_first_pump() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new IntersectionObserver(function (entries, observed) {
                log.setAttribute('data-fired', 'yes');
                log.setAttribute('data-len', String(entries.length));
                log.setAttribute('data-same', String(observed === observer));
            });
            observer.observe(out);
        "#,
        );
        // The first pump always delivers an entry for every observed target.
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-fired"),
            Some("yes".to_string())
        );
        assert_eq!(attribute_of(&page, "log", "data-len"), Some("1".to_string()));
        assert_eq!(
            attribute_of(&page, "log", "data-same"),
            Some("true".to_string())
        );
    }

    #[test]
    fn resize_observer_fires_on_first_pump() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new ResizeObserver(function (entries, observed) {
                log.setAttribute('data-fired', 'yes');
                log.setAttribute('data-len', String(entries.length));
                log.setAttribute('data-same', String(observed === observer));
            });
            observer.observe(out);
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-fired"),
            Some("yes".to_string())
        );
        assert_eq!(attribute_of(&page, "log", "data-len"), Some("1".to_string()));
        assert_eq!(
            attribute_of(&page, "log", "data-same"),
            Some("true".to_string())
        );
    }

    #[test]
    fn resize_observer_prototype_has_no_take_records() {
        // Per the spec, ResizeObserver has no `takeRecords()`: the method is
        // absent from its prototype, so calling it throws a TypeError.
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new ResizeObserver(function () {});
            try {
                observer.takeRecords();
                log.setAttribute('data-caught', 'no');
            } catch (e) {
                log.setAttribute('data-caught', String(e instanceof TypeError));
            }
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-caught"),
            Some("true".to_string())
        );
    }

    #[test]
    fn take_records_drains_the_queue() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'yes');
            });
            observer.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            log.setAttribute('data-taken', String(observer.takeRecords().length));
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-taken"),
            Some("1".to_string())
        );
        // The record was claimed by takeRecords: the pump has nothing left.
        // (The `data-taken` write itself targets `#log`, which nothing
        // observes, so it can never be delivered.)
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
    }

    #[test]
    fn disconnect_stops_delivery_and_empties_take_records() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'yes');
            });
            observer.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            observer.disconnect();
            log.setAttribute('data-taken', String(observer.takeRecords().length));
        "#,
        );
        // The observation is gone: the queued record is never delivered.
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
        // After disconnect the instance has no observations to report.
        assert_eq!(
            attribute_of(&page, "log", "data-taken"),
            Some("0".to_string())
        );
    }

    #[test]
    fn two_observers_each_get_the_same_record() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var first = new MutationObserver(function (records) {
                log.setAttribute('data-first', String(records.length));
            });
            var second = new MutationObserver(function (records) {
                log.setAttribute('data-second', String(records.length));
            });
            first.observe(out, { attributes: true });
            second.observe(out, { attributes: true, attributeFilter: ['data-x'] });
            out.setAttribute('data-x', '1');
        "#,
        );
        assert!(page.pump_observers(None));
        // One mutation, two observers: the first observer takes the record
        // without consuming it, so the second observer's matching options
        // still find it and its callback runs with the same record.
        assert_eq!(
            attribute_of(&page, "log", "data-first"),
            Some("1".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-second"),
            Some("1".to_string())
        );
    }

    #[test]
    fn take_records_only_removes_records_matching_its_own_options() {
        let page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var first = new MutationObserver(function () {});
            var second = new MutationObserver(function () {});
            first.observe(out, { attributes: true });
            second.observe(out, { attributes: true, attributeFilter: ['data-y'] });
            out.setAttribute('data-x', '1');
            log.setAttribute('data-second-taken', String(second.takeRecords().length));
            log.setAttribute('data-first-taken', String(first.takeRecords().length));
        "#,
        );
        // The filtered observer's options do not match the `data-x` record,
        // so its takeRecords reports nothing and leaves the record queued;
        // the unfiltered observer then claims it.
        assert_eq!(
            attribute_of(&page, "log", "data-second-taken"),
            Some("0".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-first-taken"),
            Some("1".to_string())
        );
    }

    #[test]
    fn intersection_observer_rejects_an_unsupported_root() {
        let page = page_at(
            r#"
            var log = document.getElementById('log');
            try {
                new IntersectionObserver(function () {}, { root: document.body });
                log.setAttribute('data-err', 'none');
            } catch (e) {
                log.setAttribute('data-err', String(e));
            }
        "#,
        );
        // The spec throws at construction for an unsupported root; the
        // constructor validates before the observer is parked.
        assert_eq!(
            attribute_of(&page, "log", "data-err"),
            Some(
                "IntersectionObserver: only root: null (the viewport) is supported"
                    .to_string()
            )
        );
    }

    #[test]
    fn observer_constructor_needs_a_callback() {
        let page = page_at(
            r#"
            var log = document.getElementById('log');
            try {
                new MutationObserver('not a function');
                log.setAttribute('data-err', 'none');
            } catch (e) {
                log.setAttribute('data-err', String(e));
            }
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-err"),
            Some("observer constructor needs a callback function".to_string())
        );
    }

    #[test]
    fn reset_clears_observations() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'yes');
            });
            observer.observe(out, { attributes: true });
        "#,
        );
        reset();
        page.eval_script("document.getElementById('out').setAttribute('data-x', '1')");
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
    }

    /// A constructor `threshold` must survive an `observe()` call whose
    /// options object leaves it out: `{}` carries no `threshold` key, so it
    /// must not reset the observation to the default `[0]`.
    ///
    /// The box starts fully covering the 800x600 viewport (ratio 1), shrinks
    /// to a quarter (ratio 0.25) and grows back. With the threshold kept at
    /// 0.5 the crossing count goes 1 → 0 → 1 and every pump delivers; with a
    /// reset to `[0]` the count would stay 1 and only the first pump would.
    #[test]
    fn intersection_threshold_from_constructor_survives_empty_observe_options() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:0;top:0;width:800px;height:600px'></div>",
            r#"
            var box = document.getElementById('box');
            var log = document.getElementById('log');
            var observer = new IntersectionObserver(function (entries) {
                var e = entries[0];
                var seen = log.getAttribute('data-seen');
                log.setAttribute('data-seen',
                    (seen ? seen + ' ' : '')
                    + String(e.isIntersecting) + ':' + String(e.intersectionRatio));
            }, { threshold: 0.5 });
            observer.observe(box, {});
        "#,
        );
        // First pump: always delivered. Ratio 1, count 1 (1 >= 0.5).
        assert!(page.pump_observers(None));
        // Shrink to a quarter of the viewport: ratio 0.25 drops the count
        // below the threshold, a change that must deliver.
        page.eval_script(
            "document.getElementById('box').setAttribute('style', 'position:absolute;left:700px;top:0;width:400px;height:100px')",
        );
        page.recompute_with_hover(&[]);
        assert!(page.pump_observers(None));
        // Grow back: the count crosses the threshold again, a second change.
        page.eval_script(
            "document.getElementById('box').setAttribute('style', 'position:absolute;left:0;top:0;width:800px;height:600px')",
        );
        page.recompute_with_hover(&[]);
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-seen"),
            Some("true:1 true:0.25 true:1".to_string())
        );
    }

    /// A zero-area target strictly inside the viewport intersects per spec:
    /// the strict rect crossing holds on every side, and a zero-area
    /// intersection still counts as a full one (ratio 1).
    #[test]
    fn zero_area_element_inside_viewport_is_intersecting() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:100px;top:100px;width:0;height:0'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var e = entries[0];
                log.setAttribute('data-state',
                    String(e.isIntersecting) + ':' + String(e.intersectionRatio));
            }).observe(document.getElementById('box'));
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-state"),
            Some("true:1".to_string())
        );
    }

    /// A zero-area target exactly on the viewport edge does not intersect:
    /// the crossing is strict, so a rect whose left edge is the viewport's
    /// right edge shares no area with it.
    #[test]
    fn zero_area_element_at_viewport_edge_is_not_intersecting() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:800px;top:100px;width:0;height:0'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var e = entries[0];
                log.setAttribute('data-state',
                    String(e.isIntersecting) + ':' + String(e.intersectionRatio));
            }).observe(document.getElementById('box'));
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-state"),
            Some("false:0".to_string())
        );
    }

    /// Instances built by the constructors must pass `instanceof` against
    /// the same constructors: the instance's prototype has to be the
    /// constructor's `prototype` object, which carries the methods.
    #[test]
    fn observer_instances_pass_instanceof() {
        let mut page = page_at(
            r#"
            var log = document.getElementById('log');
            var io = new IntersectionObserver(function () {});
            var mo = new MutationObserver(function () {});
            var ro = new ResizeObserver(function () {});
            log.setAttribute('data-instanceof',
                String(io instanceof IntersectionObserver) + ','
                + String(mo instanceof MutationObserver) + ','
                + String(ro instanceof ResizeObserver));
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-instanceof"),
            Some("true,true,true".to_string())
        );
    }

    /// Entries report viewport coordinates: the target rect has the scroll
    /// offset subtracted, while `rootBounds` stays the viewport at the
    /// origin whatever the scroll.
    #[test]
    fn intersection_entries_use_viewport_coordinates() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:100px;top:500px;width:50px;height:50px'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var e = entries[0];
                var r = e.boundingClientRect;
                var rb = e.rootBounds;
                log.setAttribute('data-rect',
                    String(r.x) + ',' + String(r.y)
                    + ' root ' + String(rb.x) + ',' + String(rb.y)
                    + ',' + String(rb.width) + ',' + String(rb.height));
            }).observe(document.getElementById('box'));
        "#,
        );
        // Scrolled down 200px: the box's layout y of 500 shows as 300.
        assert!(page.pump_observers(Some((0.0, 200.0))));
        assert_eq!(
            attribute_of(&page, "log", "data-rect"),
            Some("100,300 root 0,0,800,600".to_string())
        );
    }

    /// ResizeObserver entries carry the size arrays: `borderBoxSize` reports
    /// the border box (200x100 content plus a 10px border on each side is
    /// 220x120) and `devicePixelContentBoxSize` the content box at 1.0.
    #[test]
    fn resize_observer_reports_border_box_and_device_pixel_arrays() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:0;top:0;width:200px;height:100px;border:10px solid black'></div>",
            r#"
            var log = document.getElementById('log');
            new ResizeObserver(function (entries) {
                var e = entries[0];
                var b = e.borderBoxSize[0];
                var d = e.devicePixelContentBoxSize[0];
                var c = e.contentBoxSize[0];
                log.setAttribute('data-border', String(b.inlineSize) + 'x' + String(b.blockSize));
                log.setAttribute('data-device', String(d.inlineSize) + 'x' + String(d.blockSize));
                log.setAttribute('data-content', String(c.inlineSize) + 'x' + String(c.blockSize));
            }).observe(document.getElementById('box'));
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-border"),
            Some("220x120".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-device"),
            Some("200x100".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-content"),
            Some("200x100".to_string())
        );
    }

    /// Records queued before a `disconnect()` belong to that observation
    /// only: re-observing must not redeliver them. A change made after the
    /// re-observe is still delivered, so the observation really is live.
    #[test]
    fn records_from_before_disconnect_are_not_redelivered_after_reobserve() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'yes');
            });
            observer.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            observer.disconnect();
            observer.observe(out, { attributes: true });
        "#,
        );
        // The pre-disconnect record was dropped with the queue.
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
        // A fresh change after the re-observe is delivered as usual.
        page.eval_script("document.getElementById('out').setAttribute('data-y', '2')");
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-fired"),
            Some("yes".to_string())
        );
    }

    /// A callback that throws must not suppress later deliveries: the throw
    /// is logged and the pump moves on, so the next change still fires.
    #[test]
    fn throwing_callback_does_not_stop_later_deliveries() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var count = 0;
            var observer = new MutationObserver(function () {
                count = count + 1;
                if (count === 1) {
                    throw new Error('the first call throws');
                }
                log.setAttribute('data-count', String(count));
            });
            observer.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
        "#,
        );
        // The delivery happens (the pump returns true) but the callback
        // throws, so nothing is reported.
        assert!(page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-count"), None);
        // The second delivery runs the callback again, unharmed.
        page.eval_script("document.getElementById('out').setAttribute('data-y', '2')");
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-count"),
            Some("2".to_string())
        );
    }

    /// One observer watching two targets still queues each record exactly
    /// once.
    ///
    /// `note_record` fans a record out to every mutation observation, and an
    /// observer that called `observe()` twice holds two observations under
    /// the same instance id; deduplicating the ids keeps `takeRecords()` from
    /// reporting the same change twice.
    #[test]
    fn one_observer_with_two_targets_queues_each_record_once() {
        let mut page = page_with_extra(
            "<div id='a'></div><div id='b'></div>",
            r#"
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {});
            observer.observe(document.getElementById('a'), { attributes: true });
            observer.observe(document.getElementById('b'), { attributes: true });
            document.getElementById('a').setAttribute('data-x', '1');
            var records = observer.takeRecords();
            log.setAttribute('data-len', String(records.length));
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-len"),
            Some("1".to_string())
        );
        // The record was taken; nothing is left for the pump.
        assert!(!page.pump_observers(None));
    }

    /// Two changes before one pump reach the callback in a single call with
    /// both records merged, not one call per record.
    #[test]
    fn one_pump_delivers_all_records_in_a_single_callback_call() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var calls = 0;
            var observer = new MutationObserver(function (entries) {
                calls = calls + 1;
                log.setAttribute('data-calls', String(calls));
                log.setAttribute('data-entries', String(entries.length));
            });
            observer.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            out.setAttribute('data-y', '2');
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-calls"),
            Some("1".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-entries"),
            Some("2".to_string())
        );
    }

    /// A zero-area target's `intersectionRect` sits at the target's own
    /// position — `(x, y, 0, 0)` — not collapsed to the origin.
    #[test]
    fn zero_area_intersection_rect_sits_at_the_target_position() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:100px;top:100px;width:0;height:0'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var r = entries[0].intersectionRect;
                log.setAttribute('data-rect',
                    String(r.x) + ':' + String(r.y)
                    + ':' + String(r.width) + ':' + String(r.height));
            }).observe(document.getElementById('box'));
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-rect"),
            Some("100:100:0:0".to_string())
        );
    }

    /// Every observer instance reports its own constructor through
    /// `.constructor`, alongside `instanceof`.
    #[test]
    fn observer_constructor_property_names_its_class() {
        let mut page = page_at(
            r#"
            var log = document.getElementById('log');
            var m = new MutationObserver(function () {});
            var i = new IntersectionObserver(function () {});
            var r = new ResizeObserver(function () {});
            log.setAttribute('data-ctor',
                String(m.constructor === MutationObserver) + ' '
                + String(i.constructor === IntersectionObserver) + ' '
                + String(r.constructor === ResizeObserver));
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-ctor"),
            Some("true true true".to_string())
        );
    }

    /// Each prototype carries exactly the spec's methods for its type:
    /// MutationObserver has `observe`/`disconnect`/`takeRecords` but no
    /// `unobserve`.
    #[test]
    fn mutation_observer_prototype_lacks_unobserve() {
        let mut page = page_at(
            r#"
            var log = document.getElementById('log');
            log.setAttribute('data-types',
                typeof MutationObserver.prototype.unobserve + ' '
                + typeof MutationObserver.prototype.takeRecords + ' '
                + typeof MutationObserver.prototype.observe + ' '
                + typeof MutationObserver.prototype.disconnect);
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-types"),
            Some("undefined function function function".to_string())
        );
    }

    /// An explicit `threshold: null` in the `observe()` options counts as
    /// absent: the constructor's thresholds survive, exactly as with `{}`.
    #[test]
    fn intersection_observe_threshold_null_keeps_constructor_thresholds() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:0;top:0;width:800px;height:600px'></div>",
            r#"
            var box = document.getElementById('box');
            var log = document.getElementById('log');
            var observer = new IntersectionObserver(function (entries) {
                var e = entries[0];
                var seen = log.getAttribute('data-seen');
                log.setAttribute('data-seen',
                    (seen ? seen + ' ' : '')
                    + String(e.isIntersecting) + ':'
                    + String(e.intersectionRatio));
            }, { threshold: 0.5 });
            observer.observe(box, { threshold: null });
        "#,
        );
        // First pump: always delivered, ratio 1.
        assert!(page.pump_observers(None));
        // Shrinking to a quarter of the viewport drops the crossing count
        // below 0.5: delivered only because the constructor threshold (not a
        // reset to `[0]`) is in effect.
        page.eval_script(
            "document.getElementById('box').setAttribute('style', 'position:absolute;left:700px;top:0;width:400px;height:100px')",
        );
        page.recompute_with_hover(&[]);
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-seen"),
            Some("true:1 true:0.25".to_string())
        );
    }

    /// Thresholds outside `[0, 1]` — NaN included — throw a RangeError, both
    /// in the constructor's options and in `observe()`'s.
    #[test]
    fn intersection_threshold_out_of_range_throws_range_error() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var results = [];
            function attempt(fn) {
                try {
                    fn();
                    results.push('no-throw');
                } catch (e) {
                    results.push(String(e instanceof RangeError));
                }
            }
            attempt(function () { new IntersectionObserver(function () {}, { threshold: 1.5 }); });
            attempt(function () { new IntersectionObserver(function () {}, { threshold: -0.5 }); });
            attempt(function () { new IntersectionObserver(function () {}, { threshold: NaN }); });
            var observer = new IntersectionObserver(function () {});
            attempt(function () { observer.observe(out, { threshold: 1.5 }); });
            attempt(function () { observer.observe(out, { threshold: NaN }); });
            log.setAttribute('data-results', results.join(' '));
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-results"),
            Some("true true true true true".to_string())
        );
    }

    /// `observe()` with all three kinds false throws a TypeError and leaves
    /// nothing registered: no observation, no delivery on a later pump.
    #[test]
    fn observe_with_all_kinds_false_throws_type_error() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'yes');
            });
            try {
                observer.observe(out, {
                    attributes: false,
                    characterData: false,
                    childList: false
                });
                log.setAttribute('data-caught', 'no');
            } catch (e) {
                log.setAttribute('data-caught', String(e instanceof TypeError));
            }
            out.setAttribute('data-x', '1');
        "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-caught"),
            Some("true".to_string())
        );
        // Nothing was registered, so there is nothing to pump and the later
        // attribute change fires no callback.
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
    }

    /// Observers deliver in registration order: the observer whose
    /// `observe()` ran first is called before the second's in the same pump.
    #[test]
    fn observers_deliver_in_registration_order() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var first = new MutationObserver(function () {
                log.setAttribute('data-order', 'first');
            });
            var second = new MutationObserver(function () {
                var seen = log.getAttribute('data-order');
                log.setAttribute('data-order', seen ? seen + ' second' : 'second');
            });
            first.observe(out, { attributes: true });
            second.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-order"),
            Some("first second".to_string())
        );
    }

    /// A ResizeObserver fires on a border-box change even when the content
    /// box did not move: a border grows around the fixed 100x100 content,
    /// only the border box changes, and that alone must be reported.
    #[test]
    fn resize_observer_fires_on_border_box_change_alone() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:0;top:0;width:100px;height:100px;border:0'></div>",
            r#"
            var log = document.getElementById('log');
            var fires = 0;
            new ResizeObserver(function () {
                fires = fires + 1;
                log.setAttribute('data-fires', String(fires));
            }).observe(document.getElementById('box'));
        "#,
        );
        // The first pump delivers the initial measurement.
        assert!(page.pump_observers(None));
        // A 10px border appears around the unchanged content box: the border
        // box grows 100 → 120 while the content box stays 100x100.
        page.eval_script(
            "document.getElementById('box').setAttribute('style', 'position:absolute;left:0;top:0;width:100px;height:100px;border:10px solid black')",
        );
        page.recompute_with_hover(&[]);
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-fires"),
            Some("2".to_string())
        );
    }

    /// A callback that disconnects a later observer during the same pump
    /// must stop that observer's delivery: the delivery loop re-checks
    /// OBSERVATIONS per entry instead of trusting the pre-built batch.
    #[test]
    fn disconnect_during_a_pump_stops_the_rest_of_the_batch() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var second;
            var first = new MutationObserver(function () {
                log.setAttribute('data-first', 'called');
                second.disconnect();
            });
            second = new MutationObserver(function () {
                log.setAttribute('data-second', 'called');
            });
            first.observe(out, { attributes: true });
            second.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-first"),
            Some("called".to_string())
        );
        assert_eq!(attribute_of(&page, "log", "data-second"), None);
    }

    /// MutationObserver.observe() without an options object — missing,
    /// undefined, null or a primitive — throws a real TypeError, the same
    /// way a fully-false options dictionary does.
    #[test]
    fn mutation_observe_without_options_throws_type_error() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var results = [];
            function attempt(fn) {
                try {
                    fn();
                    results.push('no-throw');
                } catch (e) {
                    results.push(String(e instanceof TypeError));
                }
            }
            var observer = new MutationObserver(function () {});
            attempt(function () { observer.observe(out); });
            attempt(function () { observer.observe(out, undefined); });
            attempt(function () { observer.observe(out, null); });
            attempt(function () { observer.observe(out, 5); });
            attempt(function () { observer.observe(out, 'attributes'); });
            log.setAttribute('data-results', results.join(' '));
            "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-results"),
            Some("true true true true true".to_string())
        );
    }

    /// An explicit empty `attributeFilter` array matches no attribute at
    /// all (the spec's "matches nothing"), distinct from an absent filter.
    #[test]
    fn mutation_observer_empty_attribute_filter_matches_nothing() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'called');
            });
            observer.observe(out, { attributes: true, attributeFilter: [] });
            out.setAttribute('data-x', '1');
            "#,
        );
        // The record is queued but the empty filter claims nothing, so no
        // callback runs at all.
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
    }

    /// The zero-area fallback in `intersection_entry` clamps to the root:
    /// a vertical line segment inside an 800x600 viewport reports the
    /// clamped rect, not the raw target position.
    #[test]
    fn zero_area_fallback_clamps_the_rect_to_the_root() {
        // A 0x100 segment at left:100 top:-10: clamped to y 0..90.
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:100px;top:-10px;width:0;height:100px'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var r = entries[0].intersectionRect;
                log.setAttribute('data-rect',
                    String(r.x) + ':' + String(r.y)
                    + ':' + String(r.width) + ':' + String(r.height));
                log.setAttribute('data-isect', String(entries[0].isIntersecting));
                log.setAttribute('data-ratio', String(entries[0].intersectionRatio));
            }).observe(document.getElementById('box'));
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-rect"),
            Some("100:0:0:90".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-isect"),
            Some("true".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-ratio"),
            Some("1".to_string())
        );
    }

    /// A zero-area point exactly on the root's right edge (x == root.right)
    /// is not intersecting, and the fallback rect still sits at the target's
    /// own position rather than collapsing to the origin.
    #[test]
    fn zero_area_point_on_the_root_edge_is_not_intersecting() {
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:800px;top:100px;width:0;height:0'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var r = entries[0].intersectionRect;
                log.setAttribute('data-rect',
                    String(r.x) + ':' + String(r.y)
                    + ':' + String(r.width) + ':' + String(r.height));
                log.setAttribute('data-isect', String(entries[0].isIntersecting));
            }).observe(document.getElementById('box'));
        "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-rect"),
            Some("800:100:0:0".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-isect"),
            Some("false".to_string())
        );
    }

    /// The installed `constructor` property is writable and configurable
    /// but not enumerable, matching the platform's prototype shape.
    #[test]
    fn observer_constructor_property_is_not_enumerable() {
        let mut page = page_at(
            r#"
            var log = document.getElementById('log');
            var d = Object.getOwnPropertyDescriptor(MutationObserver.prototype, 'constructor');
            log.setAttribute('data-writable', String(d.writable));
            log.setAttribute('data-enumerable', String(d.enumerable));
            log.setAttribute('data-configurable', String(d.configurable));
            "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-writable"),
            Some("true".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-enumerable"),
            Some("false".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-configurable"),
            Some("true".to_string())
        );
    }

    /// A target lying entirely to the right of (or below) the root is fully
    /// detached on that axis: the fallback reports the empty rect at the
    /// origin — the same answer a left/above-detached target gets — instead
    /// of a zero-area rect parked at the target's off-root position.
    #[test]
    fn target_fully_off_the_root_reports_an_origin_zero_rect() {
        // 800x600 viewport; a 50x50 box at left:900 top:100 has no edge
        // contact with the root (its left is past the root's right).
        let mut page = page_with_extra(
            "<div id='box' style='position:absolute;left:900px;top:100px;width:50px;height:50px'></div>",
            r#"
            var log = document.getElementById('log');
            new IntersectionObserver(function (entries) {
                var r = entries[0].intersectionRect;
                log.setAttribute('data-rect',
                    String(r.x) + ':' + String(r.y)
                    + ':' + String(r.width) + ':' + String(r.height));
                log.setAttribute('data-isect', String(entries[0].isIntersecting));
            }).observe(document.getElementById('box'));
            "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-rect"),
            Some("0:0:0:0".to_string())
        );
        assert_eq!(
            attribute_of(&page, "log", "data-isect"),
            Some("false".to_string())
        );
    }

    /// A primitive `attributeFilter` — a string, a number — is not a filter:
    /// `observe()` throws a real TypeError before the observation is stored,
    /// instead of promoting `attributes` and silently watching everything.
    #[test]
    fn primitive_attribute_filter_throws_type_error() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var results = [];
            function attempt(fn) {
                try {
                    fn();
                    results.push('no-throw');
                } catch (e) {
                    results.push(String(e instanceof TypeError));
                }
            }
            var observer = new MutationObserver(function () {
                log.setAttribute('data-fired', 'called');
            });
            attempt(function () { observer.observe(out, { attributeFilter: 'id' }); });
            attempt(function () { observer.observe(out, { attributeFilter: 5 }); });
            log.setAttribute('data-results', results.join(' '));
            out.setAttribute('data-x', '1');
            "#,
        );
        assert_eq!(
            attribute_of(&page, "log", "data-results"),
            Some("true true".to_string())
        );
        // The throws left no observation behind: the attribute change queues
        // nothing and no callback runs.
        assert!(!page.pump_observers(None));
        assert_eq!(attribute_of(&page, "log", "data-fired"), None);
    }

    /// A callback that disconnects another observer *and* re-observes it in
    /// the same pump must not receive the pre-disconnect records: the fresh
    /// registration carries a newer stamp, so the batch claimed before the
    /// disconnect is dropped instead of delivered to the new observation.
    #[test]
    fn reobserve_after_disconnect_in_a_callback_gets_no_old_records() {
        let mut page = page_with_extra(
            "<div id='other' style='width:10px;height:10px'></div>",
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var other = document.getElementById('other');
            var second;
            var first = new MutationObserver(function () {
                log.setAttribute('data-first', 'called');
                second.disconnect();
                second.observe(other, { attributes: true });
            });
            second = new MutationObserver(function () {
                log.setAttribute('data-second', 'called');
            });
            first.observe(out, { attributes: true });
            second.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-first"),
            Some("called".to_string())
        );
        // The record for `out` was claimed before `second.disconnect()` ran,
        // but that delivery belongs to the old registration: `second`'s
        // callback does not run in this pump.
        assert_eq!(attribute_of(&page, "log", "data-second"), None);
        // The observer stays usable: a change on the freshly observed element
        // fires in the next pump.
        page.eval_script(
            "document.getElementById('other').setAttribute('data-y', '1')",
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-second"),
            Some("called".to_string())
        );
    }

    /// An earlier callback's `disconnect()` on *another* observer must not
    /// disturb a later observer that only re-observes: the registration
    /// generation is per observer, so the re-observed observer keeps its own
    /// stamp and still receives the batch claimed before the callbacks ran.
    #[test]
    fn a_reobserve_without_disconnect_survives_another_observers_disconnect() {
        let mut page = page_at(
            r#"
            var out = document.getElementById('out');
            var log = document.getElementById('log');
            var second;
            var first = new MutationObserver(function (records) {
                log.setAttribute('data-first', 'called ' + records.length);
                first.disconnect();
                // Re-observe without disconnecting: `second` stays connected,
                // so its delivery in this pump must survive `first`'s
                // disconnect above.
                second.observe(out, { attributes: true });
            });
            second = new MutationObserver(function (records) {
                log.setAttribute('data-second', 'called ' + records.length);
            });
            first.observe(out, { attributes: true });
            second.observe(out, { attributes: true });
            out.setAttribute('data-x', '1');
            "#,
        );
        assert!(page.pump_observers(None));
        assert_eq!(
            attribute_of(&page, "log", "data-first"),
            Some("called 1".to_string())
        );
        // `second` never disconnected and only re-observed the same target
        // inside `first`'s callback: the replacement observation keeps
        // `second`'s own registration generation, so the record claimed
        // before the callbacks ran is still its to receive.
        assert_eq!(
            attribute_of(&page, "log", "data-second"),
            Some("called 1".to_string())
        );
    }
}
