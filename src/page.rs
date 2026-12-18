/// Page orchestration module.
///
/// Connects HTML parsing, CSS computation, layout building, and rendering
/// into a single pipeline: HTML → CSS → Layout → Render.
use rustc_hash::FxHashMap;

use crate::css;
use crate::html::{self, DomArena, DomHandle, NodeId};
use crate::js::DispatchOutcome;
use crate::layout::Rect;

/// Cached decoded image data.
#[derive(Clone)]
pub struct CachedImage {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// A fully parsed and laid-out page ready for rendering.
pub struct Page {
    /// The document.
    ///
    /// Shared with this page's JavaScript context rather than owned outright,
    /// so a handler's DOM mutation is visible here without copying anything
    /// back. `DomArena` has interior mutability, so `Rc` derefs to `&DomArena`
    /// and every `page.arena.foo()` call reads through unchanged.
    pub arena: std::rc::Rc<DomArena>,
    pub title: String,
    #[allow(dead_code)]
    pub styles: FxHashMap<u32, css::ComputedValues>,
    pub layout_root: crate::layout::LayoutNode,
    pub view_width: f32,
    pub view_height: f32,
    pub page_url: String,
    /// Page zoom. Every absolute CSS length is multiplied by it, so the page
    /// reflows into the window rather than being scaled as a picture.
    pub zoom: f32,
    pub image_cache: FxHashMap<String, CachedImage>,
    /// Every image URL already asked for, whether or not one arrived.
    ///
    /// A `loading="lazy"` image is fetched when the reader scrolls near it,
    /// which is a check that runs every frame the page moves; without this, a
    /// picture that 404s would be requested again on each of them.
    pub requested_images: rustc_hash::FxHashSet<String>,
    /// URLs that failed once and were allowed a second try. See
    /// [`Page::note_image_failed`].
    pub retried_images: rustc_hash::FxHashSet<String>,
    /// Where the page was scrolled to when the lazy-image walk last ran, so
    /// the walk is not repeated for a scroll that cannot have changed its
    /// answer. Starts far away, so the first check always runs.
    pub lazy_scan_y: f32,
    /// The policy this document was loaded under, kept so subresources fetched
    /// later — a lazy image, say — are held to the same rules as the ones
    /// fetched during load.
    pub csp: crate::network::security::Csp,
    /// Merged (UA + author) stylesheet for style recomputation (e.g., :hover).
    pub stylesheet: crate::css::parser::Stylesheet,
    /// The author's stylesheets, kept apart so one of them can change its mind.
    ///
    /// A `<link>` may be loaded under one `media` and switched to another by
    /// script — Google fetches the account bar's styles as `media="print"` so
    /// they do not hold up the first paint, then sets `media = 'all'`. Only a
    /// page that still has the sheets can answer that; the merged text cannot
    /// be unpicked. Empty when a page was handed CSS directly, which is what
    /// the tests do, and then the sheet never changes.
    style_sources: Vec<crate::network::StyleSheetSource>,
    /// The page's JavaScript context, kept alive past the initial script run so
    /// registered event listeners can still be called.
    js_context: boa_engine::Context,
    /// The transitions and `@keyframes` animations this page has running.
    pub animator: crate::animator::Animator,
    /// What each `<canvas>` on this page has had drawn on it.
    ///
    /// Shared with the JavaScript context: a script draws into these, and the
    /// compositor paints them. Nothing in the cascade or the layout tree knows
    /// what is on a canvas, which is why the surfaces live beside them.
    canvases: crate::js::canvas::SharedCanvases,
    /// The documents embedded in this one, by the DOM id of the `<iframe>`,
    /// `<object>` or `<embed>` that holds each.
    ///
    /// A nested browsing context is a whole page — its own DOM, cascade, layout
    /// tree and scripts — laid out at the size of the box it sits in and
    /// painted inside it.
    frames: rustc_hash::FxHashMap<u32, Box<Page>>,
    /// The `localStorage` and `sessionStorage` areas of this page's origin.
    ///
    /// Handed in rather than created here: two tabs on one site share their
    /// local area, and what a page saves has to outlive it.
    storage: crate::browser::storage::PageStorage,
    /// The hover path the styles were last computed with, so a frame driven by
    /// an animation does not silently drop `:hover`.
    last_hover: Vec<u32>,
    /// The element holding keyboard focus, for `:focus`.
    ///
    /// Kept on the page rather than passed in with the hover path: focus
    /// survives everything that redraws the page, so every one of those callers
    /// would otherwise have to carry it, and any one of them forgetting would
    /// make the focus ring blink out for a frame.
    focused_id: Option<u32>,
}

/// How far outside the viewport a `loading="lazy"` image is still worth
/// fetching.
///
/// A reader scrolling steadily should not have to watch a picture arrive after
/// it is already on screen, so the fetch starts while it is still below the
/// fold.
pub const LAZY_LOAD_MARGIN: f32 = 600.0;

impl Page {
    /// The subresources this page wants but has not asked for yet.
    ///
    /// `viewport` is the part of the document the reader can see, in layout
    /// coordinates. A `loading="lazy"` image outside it — and outside
    /// [`LAZY_LOAD_MARGIN`] around it — is left for a later call, which is what
    /// makes the attribute mean anything: on a long page it is the difference
    /// between a few requests and a few hundred.
    ///
    /// Each entry is (url, requested width, requested height); the size matters
    /// to an SVG, which has no pixels of its own to be rasterised at.
    pub fn pending_image_requests(&self, viewport: Rect) -> Vec<(String, f32, f32)> {
        use crate::network::security::{ResourceKind, SubresourceDecision, check_subresource};

        let base = self.base_url();
        let resolve = |src: &str| -> String {
            if base.is_empty() {
                src.to_string()
            } else {
                crate::network::resolve_url(&base, src)
            }
        };

        let mut requests: Vec<(String, f32, f32)> = Vec::new();
        let want = |src: &str, width: f32, height: f32, requests: &mut Vec<_>| {
            let url = resolve(src);
            if self.image_cache.contains_key(&url) || self.requested_images.contains(&url) {
                return;
            }
            match check_subresource(&self.page_url, &self.csp, &url, ResourceKind::Image) {
                SubresourceDecision::Load(url) => {
                    if !requests.iter().any(|(existing, _, _)| existing == &url) {
                        requests.push((url, width, height));
                    }
                }
                SubresourceDecision::Block(reason) => log::warn!("image blocked: {reason}"),
            }
        };

        for image in crate::layout::collect_image_nodes(&self.layout_root) {
            if image.lazy && !within_reach(viewport, image.y, image.height) {
                continue;
            }
            want(&image.src, image.width, image.height, &mut requests);
        }

        // A CSS background goes through the same fetch and cache as an `<img>`.
        // There is no `loading` attribute to defer one, so they are all wanted
        // straight away.
        for decoration in crate::layout::collect_decorations(&self.layout_root) {
            if let Some(ref src) = decoration.background_image {
                want(src, decoration.width, decoration.height, &mut requests);
            }
            // A mask is a picture too, and an icon drawn as one does not appear
            // at all until it arrives.
            if let Some(ref src) = decoration.mask_image {
                want(src, decoration.width, decoration.height, &mut requests);
            }
        }

        requests
    }

    /// Note that these URLs have been asked for, so they are not asked for again.
    pub fn mark_images_requested(&mut self, urls: impl IntoIterator<Item = String>) {
        self.requested_images.extend(urls);
    }

    /// A picture did not arrive. Say whether it is worth asking again.
    ///
    /// A URL is marked as asked-for *before* the fetch, so that two boxes
    /// sharing a picture do not both request it. Nothing cleared that mark when
    /// the request failed, so one bad response lost the picture for the life of
    /// the page — and a page that wants fourteen of them from one host does see
    /// the occasional bad response.
    ///
    /// The mark is dropped once, which lets the next pass over the document ask
    /// again. A second failure keeps it, so a picture that is simply not there
    /// is not chased on every scroll.
    pub fn note_image_failed(&mut self, url: &str) -> bool {
        if self.retried_images.contains(url) {
            return false;
        }
        self.retried_images.insert(url.to_string());
        self.requested_images.remove(url);
        true
    }
}

/// Whether a box spanning `y..y + height` is close enough to `viewport` that a
/// lazy image inside it should be fetched now.
fn within_reach(viewport: Rect, y: f32, height: f32) -> bool {
    y < viewport.bottom() + LAZY_LOAD_MARGIN && y + height.max(1.0) > viewport.y - LAZY_LOAD_MARGIN
}

impl Page {
    /// Set the page zoom and lay the document out again at that scale.
    ///
    /// Zoom is a style-time factor rather than a paint-time one, so changing it
    /// means recomputing the cascade: lengths, and therefore line breaking and
    /// every box that depends on them, all change.
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
        self.recompute_with_hover(&[]);
    }

    /// The URL that relative references in this document resolve against.
    ///
    /// A `<base href>` overrides the document's own URL, and is itself resolved
    /// against that URL so a relative `<base href="/assets/">` works.
    pub fn base_url(&self) -> String {
        match self.arena.base_href() {
            Some(href) if !self.page_url.is_empty() => {
                crate::network::resolve_url(&self.page_url, &href)
            }
            Some(href) => href,
            None => self.page_url.clone(),
        }
    }
}

impl Page {
    /// Run the full pipeline: parse HTML + CSS, compute styles, build and measure layout tree.
    pub fn new(html_source: &str, css_source: &str, view_width: f32, view_height: f32) -> Self {
        Self::new_with_csp(
            html_source,
            css_source,
            "",
            view_width,
            view_height,
            &crate::network::security::Csp::default(),
        )
    }

    /// Build a page under the given Content-Security-Policy and document URL.
    ///
    /// The policy has to be known here rather than applied afterwards: this is
    /// where the document's inline scripts run, and refusing to run them is the
    /// most common thing a CSP is set up to do.
    ///
    /// The URL has to arrive here too. The pipeline ends by firing the
    /// `DOMContentLoaded` and `load` events, and dispatching an event points
    /// the engine's thread-locals at *this* page — so a handler registered by
    /// an inline script would otherwise run under an empty URL, with no
    /// cookies and no base to resolve a relative request against.
    pub fn new_with_csp(
        html_source: &str,
        css_source: &str,
        page_url: &str,
        view_width: f32,
        view_height: f32,
        csp: &crate::network::security::Csp,
    ) -> Self {
        Self::new_with_storage(
            html_source,
            css_source,
            page_url,
            view_width,
            view_height,
            csp,
            crate::browser::storage::PageStorage::default(),
        )
    }

    /// [`Self::new_with_csp`], with the storage areas of the page's origin.
    ///
    /// The areas have to arrive before the pipeline runs: this document's
    /// inline scripts execute during parsing, and one of the first things a
    /// page does is read what it saved last time.
    pub fn new_with_storage(
        html_source: &str,
        css_source: &str,
        page_url: &str,
        view_width: f32,
        view_height: f32,
        csp: &crate::network::security::Csp,
        storage: crate::browser::storage::PageStorage,
    ) -> Self {
        use crate::network::security::ResourceKind;

        // Stage 1: Parse HTML into DOM arena
        let arena = html::parse_html(html_source);
        let title = arena
            .extract_title()
            .unwrap_or_else(|| "New Tab".to_string());
        let arena = std::rc::Rc::new(arena);

        // Stage 1.5: Execute inline JS scripts with DOM bindings connected to
        // the arena. The context is kept afterwards: scripts register event
        // listeners that have to survive to be called later.
        let mut js_context = crate::js::init_js_engine_with_arena(arena.clone());
        let canvases: crate::js::canvas::SharedCanvases = Default::default();
        crate::js::canvas::set_active_canvases(Some(canvases.clone()));
        crate::js::storage::set_active_storage(Some(storage.clone()));
        let mut blocked = 0usize;
        for (script, nonce) in arena.extract_scripts_with_nonce() {
            if csp.allows_inline_with_nonce(ResourceKind::Script, nonce.as_deref()) {
                crate::js::execute_script(&mut js_context, &script);
            } else {
                blocked += 1;
            }
        }
        if blocked > 0 {
            log::warn!("{blocked} inline script(s) blocked by this page's Content-Security-Policy");
        }

        // Stage 2: Parse CSS into author stylesheet
        let author_stylesheet = crate::css::parser::parse_stylesheet(css_source);

        // Stage 2.5: Merge UA stylesheet (lowest priority) with author stylesheet
        let ua_stylesheet = css::user_agent_stylesheet();
        let stylesheet = css::merge_stylesheets_with_author(&ua_stylesheet, &author_stylesheet);

        // Stage 3: Compute styles for every element node
        let mut styles =
            css::compute_styles_for_tree(&arena, &stylesheet, (view_width, view_height));

        // Stage 3.5: Let the clock have its say. An animation with no delay is
        // already showing its first frame by the time the page is laid out, so
        // the values it sets have to be in place before anything is measured.
        let mut animator = crate::animator::Animator::new();
        animator.apply(
            &mut styles,
            &stylesheet.keyframes,
            css::LengthContext {
                viewport_width: view_width,
                viewport_height: view_height,
                ..Default::default()
            },
        );

        // Stage 4: Build layout tree starting from document root (node 0)
        let mut layout_root = crate::layout::build_layout_tree(
            0,
            &styles,
            |id: u32| arena.get(DomHandle(NodeId::from_raw(id))),
            view_width,
        );

        // Stage 4.5: Extract absolutely positioned children from normal flow
        crate::layout::extract_absolute_children(&mut layout_root);

        // Stage 4.6: The viewport is the initial containing block, and the one
        // definite height layout cannot work out for itself. `html { height:
        // 100% }` is measured against it here; every level below inherits its
        // definiteness from the level above as the layout walks down.
        crate::layout::resolve_root_percentage_heights(&mut layout_root, view_height);

        // Stage 5: Compute layout positions for normal-flow children
        let mut text_renderer = crate::render::text::TextRenderer::new();
        crate::layout::compute_layout(&mut layout_root, view_width, &mut text_renderer);

        // Stage 6: Apply relative positioning offsets to shifted elements
        crate::layout::apply_relative_positioning(&mut layout_root);

        // Stage 6.5: Move list markers out of the text and into the margin.
        // After the lines are built, because that is when a marker's width is
        // known.
        crate::layout::place_list_markers(&mut layout_root);
        crate::layout::place_inline_fragments(&mut layout_root);

        // Stage 7: Compute positions for absolutely positioned children
        let containing_block = Rect::new(
            layout_root.padding[3] + layout_root.border[3],
            layout_root.padding[0] + layout_root.border[0],
            (layout_root.rect.width
                - layout_root.padding[1]
                - layout_root.padding[3]
                - layout_root.border[1]
                - layout_root.border[3])
                .max(0.0),
            (layout_root.rect.height
                - layout_root.padding[0]
                - layout_root.padding[2]
                - layout_root.border[0]
                - layout_root.border[2])
                .max(0.0),
        );
        // The window onto the page, in the page's own coordinates. `fixed`
        // boxes are measured against this rather than against any ancestor.
        let viewport = Rect::new(0.0, 0.0, view_width, view_height);
        crate::layout::compute_absolute_positions(
            &mut layout_root,
            containing_block,
            viewport,
            &mut text_renderer,
        );

        log::info!(
            "Page pipeline complete — view: {}x{}, styles: {}, root children: {}",
            view_width,
            view_height,
            styles.len(),
            layout_root.children.len()
        );

        let mut page = Self {
            arena,
            title,
            styles,
            layout_root,
            view_width,
            view_height,
            page_url: page_url.to_string(),
            zoom: 1.0,
            image_cache: FxHashMap::default(),
            requested_images: rustc_hash::FxHashSet::default(),
            retried_images: rustc_hash::FxHashSet::default(),
            lazy_scan_y: f32::NEG_INFINITY,
            csp: csp.clone(),
            stylesheet,
            style_sources: Vec::new(),
            js_context,
            animator,
            last_hover: Vec::new(),
            focused_id: None,
            canvases,
            frames: rustc_hash::FxHashMap::default(),
            storage,
        };

        // The document exists now, so anything waiting on it can run. This
        // relayouts only if a handler actually changed something.
        page.fire_load_events();
        page
    }

    /// Fire the page-ready events at `window` / `document`.
    ///
    /// Scripts run during parsing, so a handler registered for
    /// `DOMContentLoaded` or `load` has nothing to fire it until the document
    /// is built. Called once at the end of the pipeline.
    pub fn fire_load_events(&mut self) -> DispatchOutcome {
        let mut total = DispatchOutcome::default();

        // A stylesheet's own `load` comes first: the page's CSS is already in
        // hand by the time the document is built, so anything waiting on a
        // sheet has been waiting since before the window loaded. Google hangs
        // the account bar off exactly this — the sheet is fetched as
        // `media="print"` and its `onload` switches it to `all`.
        for node_id in self.stylesheet_link_ids() {
            let outcome = self.dispatch_event_along(&[node_id], "load");
            total.fired += outcome.fired;
            total.default_prevented |= outcome.default_prevented;
        }

        for event in ["domcontentloaded", "load"] {
            let outcome = self.dispatch_event_along(&[crate::js::dom::WINDOW_TARGET], event);
            total.fired += outcome.fired;
            total.default_prevented |= outcome.default_prevented;
        }
        total
    }

    /// Every `<link rel="stylesheet">` with an `href`, by DOM node id.
    ///
    /// These are the sheets the loader went out for. Whether each one arrived
    /// is not recorded per element, so `load` is fired for all of them: a page
    /// told that a sheet it asked for never resolved either way would wait
    /// forever, which is the worse failure.
    fn stylesheet_link_ids(&self) -> Vec<u32> {
        self.arena
            .nodes
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                node.tag_name().map(|t| t.to_string()).as_deref() == Some("link")
                    && node
                        .get_attr("rel")
                        .is_some_and(|rel| rel.eq_ignore_ascii_case("stylesheet"))
                    && node.get_attr("href").is_some()
            })
            .map(|(id, _)| id as u32)
            .collect()
    }

    /// Fire an event at `node_id` and at each of its ancestors, as bubbling does.
    ///
    /// `path` runs outermost-to-innermost, which is the order the hit test
    /// produces it; dispatch walks it in reverse so the innermost target is
    /// notified first. Layout is recomputed when any handler ran, because a
    /// handler is free to have changed the DOM.
    pub fn dispatch_event_along(&mut self, path: &[u32], event_type: &str) -> DispatchOutcome {
        self.dispatch_event_along_with_detail(path, event_type, "null")
    }

    /// [`Self::dispatch_event_along`], with extra properties on the event.
    ///
    /// `detail` is a JavaScript object literal the caller builds — the pointer
    /// position, say — since only the caller knows what this event was.
    pub fn dispatch_event_along_with_detail(
        &mut self,
        path: &[u32],
        event_type: &str,
        detail: &str,
    ) -> DispatchOutcome {
        self.make_active();
        crate::js::reset_default_prevented(&mut self.js_context);

        let mut total = DispatchOutcome::default();
        for &node_id in path.iter().rev() {
            let outcome = crate::js::dispatch_event_with_detail(
                &mut self.js_context,
                node_id,
                event_type,
                detail,
            );
            total.fired += outcome.fired;
            total.default_prevented |= outcome.default_prevented;
        }

        if total.ran() {
            self.recompute_with_hover(&[]);
        }
        total
    }

    /// Run a script in this page's context, relayouting if it changed the DOM.
    ///
    /// Used by tests and by anything that needs to evaluate script after load.
    pub fn eval_script(&mut self, script: &str) {
        self.make_active();
        crate::js::execute_script(&mut self.js_context, script);
        self.recompute_with_hover(&[]);
    }

    /// Hand the page the stylesheets it was built from, kept apart.
    ///
    /// The merged text is what [`Page::new`] parses; this is the same CSS with
    /// the seams still in it, so a `<link>` that changes its `media` later can
    /// have its sheet re-scoped and the cascade run again. Called by whoever
    /// fetched them — a page cannot fetch anything itself.
    pub fn set_style_sources(&mut self, sources: Vec<crate::network::StyleSheetSource>) {
        self.style_sources = sources;
        // The document's own scripts have already run — `Page::new` fires the
        // load events at the end of the pipeline — so a sheet may have been
        // switched on before this page was ever told the sheets apart. Check
        // once here, and lay the page out again if the answer changed.
        if self.refresh_stylesheet_for_media() {
            self.recompute_with_hover(&[]);
        }
    }

    /// Rebuild the stylesheet if any `<link>` now applies under a different
    /// `media` than the sheet was scoped under, and say whether it did.
    ///
    /// Sheets are matched to elements by href rather than by node id: the
    /// sources were gathered from a separate parse of the document, so the ids
    /// on either side are not the same ones.
    fn refresh_stylesheet_for_media(&mut self) -> bool {
        if self.style_sources.is_empty() {
            return false;
        }
        let base = self.base_url();
        // What each linked sheet's `media` says right now, by resolved href.
        let mut current: FxHashMap<String, Option<String>> = FxHashMap::default();
        for node in self.arena.nodes.borrow().iter() {
            let is_sheet = node
                .get_attr("rel")
                .is_some_and(|rel| rel.eq_ignore_ascii_case("stylesheet"));
            if !is_sheet {
                continue;
            }
            let Some(href) = node.get_attr("href") else {
                continue;
            };
            let resolved = if base.is_empty() {
                href.to_string()
            } else {
                crate::network::resolve_url(&base, &href)
            };
            current.insert(resolved, node.get_attr("media").map(|m| m.to_string()));
        }

        let mut changed = false;
        for source in &mut self.style_sources {
            let Some(href) = source.href.as_deref() else {
                continue;
            };
            let Some(now) = current.get(href) else {
                continue;
            };
            if *now != source.media {
                log::info!(
                    "stylesheet {} switched from media={:?} to {now:?}",
                    crate::diagnostics::mask_url(href),
                    source.media
                );
                source.media = now.clone();
                changed = true;
            }
        }
        if !changed {
            return false;
        }

        let author = crate::css::parser::parse_stylesheet(&crate::network::merge_style_sources(
            &self.style_sources,
        ));
        self.stylesheet =
            css::merge_stylesheets_with_author(&css::user_agent_stylesheet(), &author);
        true
    }

    /// Recompute styles and rebuild the layout tree with the given set of
    /// hovered DOM node IDs. If `hovered_ids` is empty, computes static styles
    /// (equivalent to initial load).
    pub fn recompute_with_hover(&mut self, hovered_ids: &[u32]) {
        // A sheet's `media` may have been rewritten by script since the last
        // pass, which changes which rules there are before it changes which
        // ones match.
        self.refresh_stylesheet_for_media();
        // Recompute styles with hover awareness
        self.styles = css::compute_styles_for_tree_with_state(
            &self.arena,
            &self.stylesheet,
            (self.view_width, self.view_height),
            &css::InteractionState {
                hovered: hovered_ids,
                focused: self.focused_id,
            },
            self.zoom,
        );
        if hovered_ids != self.last_hover.as_slice() {
            self.last_hover = hovered_ids.to_vec();
        }

        // The cascade says where each property is heading; this says how far it
        // has got. It runs before the layout tree is built, so an animated
        // width is measured at the width it currently has.
        self.animator.apply(
            &mut self.styles,
            &self.stylesheet.keyframes,
            css::LengthContext {
                viewport_width: self.view_width,
                viewport_height: self.view_height,
                zoom: self.zoom,
                ..Default::default()
            },
        );

        // Rebuild layout tree from new computed styles
        let get_node = |id: u32| self.arena.get(DomHandle(NodeId::from_raw(id)));
        self.layout_root =
            crate::layout::build_layout_tree(0, &self.styles, get_node, self.view_width);

        // An image knows how big it is only once it has been decoded, which is
        // after the first layout. Applying that here means the second layout —
        // the one that runs when the images arrive — places everything around
        // the space they actually take.
        let base_url = self.base_url();
        let cache = &self.image_cache;
        crate::layout::apply_intrinsic_image_sizes(&mut self.layout_root, &|src| {
            let resolved = if base_url.is_empty() {
                src.to_string()
            } else {
                crate::network::resolve_url(&base_url, src)
            };
            cache
                .get(&resolved)
                .or_else(|| cache.get(src))
                .map(|image| (image.width as f32, image.height as f32))
        });

        // Re-extract absolute children and recompute layout
        crate::layout::extract_absolute_children(&mut self.layout_root);
        crate::layout::resolve_root_percentage_heights(&mut self.layout_root, self.view_height);
        let mut text_renderer = crate::render::text::TextRenderer::new();
        crate::layout::compute_layout(&mut self.layout_root, self.view_width, &mut text_renderer);
        crate::layout::apply_relative_positioning(&mut self.layout_root);
        crate::layout::place_list_markers(&mut self.layout_root);
        crate::layout::place_inline_fragments(&mut self.layout_root);

        // Recompute absolute positions
        let containing_block = Rect::new(
            self.layout_root.padding[3] + self.layout_root.border[3],
            self.layout_root.padding[0] + self.layout_root.border[0],
            (self.layout_root.rect.width
                - self.layout_root.padding[1]
                - self.layout_root.padding[3]
                - self.layout_root.border[1]
                - self.layout_root.border[3])
                .max(0.0),
            (self.layout_root.rect.height
                - self.layout_root.padding[0]
                - self.layout_root.padding[2]
                - self.layout_root.border[0]
                - self.layout_root.border[2])
                .max(0.0),
        );
        let viewport = Rect::new(0.0, 0.0, self.view_width, self.view_height);
        crate::layout::compute_absolute_positions(
            &mut self.layout_root,
            containing_block,
            viewport,
            &mut text_renderer,
        );
    }

    /// Hand one WebSocket event to whichever handler the page registered.
    pub fn deliver_socket_event(
        &mut self,
        id: crate::network::websocket::SocketId,
        event: &crate::network::websocket::SocketEvent,
    ) {
        self.make_active();
        crate::js::websocket::deliver(&mut self.js_context, id, event);
        // A handler is script like any other and may have changed the DOM.
        self.recompute_with_hover(&[]);
    }

    /// Hand one XMLHttpRequest answer to the request's handlers.
    pub fn deliver_xhr_result(&mut self, result: &crate::js::xhr::XhrResult) {
        self.make_active();
        crate::js::xhr::deliver(&mut self.js_context, result);
        self.recompute_with_hover(&[]);
    }

    /// Hand one fetch() answer to the promise that is waiting for it.
    pub fn deliver_fetch_result(&mut self, result: &crate::js::fetch::FetchResult) {
        self.make_active();
        crate::js::fetch::deliver(&mut self.js_context, result);
        self.recompute_with_hover(&[]);
    }

    /// Run one due timer callback.
    pub fn deliver_timer_callback(&mut self, event: &crate::js::timers::TimerEvent) {
        self.make_active();
        crate::js::timers::deliver(&mut self.js_context, event);
        self.recompute_with_hover(&[]);
    }

    /// Run one observer pump: deliver queued mutation records and changed
    /// intersection / resize states to their callbacks.
    ///
    /// `scroll` is the document's current scroll offset, used to place the
    /// IntersectionObserver root (the viewport) in document coordinates;
    /// `None` means the viewport at the origin. Returns whether any callback
    /// ran, so the caller can relayout when the DOM may have changed.
    pub fn pump_observers(&mut self, scroll: Option<(f32, f32)>) -> bool {
        // No observations and no queued records: nothing can be delivered, so
        // skip the activation the pump would otherwise force.
        if crate::js::observers::nothing_to_pump() {
            return false;
        }
        self.make_active();
        let delivered = crate::js::observers::pump(
            &mut self.js_context,
            &self.arena,
            &self.layout_root,
            scroll,
            self.view_width,
            self.view_height,
        );
        // A callback is script like any other and may have changed the DOM.
        if delivered {
            self.recompute_with_hover(&[]);
        }
        delivered
    }

    /// The document embedded in a given element, if one has been loaded.
    pub fn frame(&self, dom_node_id: u32) -> Option<&Page> {
        self.frames.get(&dom_node_id).map(|page| page.as_ref())
    }

    /// Put a loaded document into the element that embeds it.
    pub fn set_frame(&mut self, dom_node_id: u32, page: Page) {
        self.frames.insert(dom_node_id, Box::new(page));
    }

    /// The elements of this page that embed a document, laid out.
    pub fn frame_boxes(&self) -> Vec<crate::layout::FrameBox> {
        crate::layout::collect_frame_boxes(&self.layout_root)
    }

    /// Point the JavaScript engine's thread-local state at this page.
    ///
    /// The engine's native functions reach the DOM and the canvases through
    /// thread-locals rather than through captured handles, so whichever page is
    /// about to run script has to claim them first.
    fn make_active(&self) {
        crate::js::dom::set_active_arena(Some(self.arena.clone()));
        // Permission decisions belong to an origin, so the store has to know
        // whose script is about to run.
        crate::browser::permissions::set_active_origin(&crate::browser::storage::storage_origin(
            &self.page_url,
        ));
        crate::js::canvas::set_active_canvases(Some(self.canvases.clone()));
        crate::js::storage::set_active_storage(Some(self.storage.clone()));
        crate::js::websocket::set_page_url(&self.page_url);
        crate::js::xhr::set_page_url(&self.page_url);
        // XHR scope checks need the document's policy, not just its URL.
        crate::js::xhr::set_page_csp(Some(&self.csp));
        crate::js::fetch::set_page_url(&self.page_url);
        crate::js::fetch::set_page_csp(Some(&self.csp));
        crate::js::dom::set_page_url(&self.page_url);
    }

    /// The surface of every canvas that has been drawn on, by DOM node id.
    pub fn canvas_surfaces(&self) -> Vec<(u32, crate::render::canvas::Surface)> {
        self.canvases
            .borrow()
            .iter()
            .map(|(id, state)| (*id, state.surface.clone()))
            .collect()
    }

    /// The surface of one canvas, if a script has drawn on it.
    pub fn canvas_surface(&self, node_id: u32) -> Option<crate::render::canvas::Surface> {
        self.canvases
            .borrow()
            .get(&node_id)
            .map(|state| state.surface.clone())
    }

    /// Whether this page has an animation or transition still moving.
    ///
    /// The frame loop asks every frame; while it is true the page is laid out
    /// again and repainted, which is what makes an animation run.
    pub fn animations_running(&self) -> bool {
        self.animator.is_active()
    }

    /// Give keyboard focus to an element, or take it away.
    ///
    /// Returns whether this changed anything, so the caller can skip the
    /// recompute when the reader clicks the field they were already in.
    pub fn set_focus(&mut self, node_id: Option<u32>) -> bool {
        let changed = self.focused_id != node_id;
        self.focused_id = node_id;
        changed
    }

    /// The element holding keyboard focus, if any.
    pub fn focused(&self) -> Option<u32> {
        self.focused_id
    }

    /// Recompute styles against the state the page is already in.
    ///
    /// The hover path is the one the last recompute used, so a redraw caused by
    /// something else — a running animation, focus moving to a field — does not
    /// silently drop `:hover` from whatever the pointer is resting on.
    pub fn refresh_styles(&mut self) {
        let hovered = std::mem::take(&mut self.last_hover);
        self.recompute_with_hover(&hovered);
        self.last_hover = hovered;
    }

    /// Advance every running animation to the current moment and relayout.
    pub fn advance_animations(&mut self) {
        self.refresh_styles();
    }

    /// Collect renderable rectangles with colors from the layout tree.
    pub fn collect_rects(&self) -> Vec<(Rect, Option<[u8; 4]>)> {
        crate::layout::collect_render_rects(&self.layout_root)
    }

    /// Update the `value` attribute of an input element and recompute layout.
    pub fn set_input_value_and_recompute(&mut self, node_id: u32, value: &str) {
        self.arena.set_attribute(node_id, "value", value);
        self.recompute_with_hover(&[]);
    }

    /// Turn a checkbox or radio button on or off, and relayout.
    ///
    /// Written back as the `checked` attribute rather than kept beside the DOM,
    /// so the change survives the layout rebuild the way a typed value does —
    /// and so `:checked` sees it, which is the whole point: a page's menus are
    /// often a hidden checkbox and a rule that reveals the panel next to it.
    ///
    /// Returns whether anything changed.
    pub fn toggle_control_and_recompute(&mut self, node_id: u32) -> bool {
        let Some(kind) = self.control_kind(node_id) else {
            return false;
        };
        let was_checked = self.arena.get_attribute(node_id, "checked").is_some();

        match kind {
            crate::layout::ToggleKind::Checkbox => {
                if was_checked {
                    self.arena.remove_attribute(node_id, "checked");
                } else {
                    self.arena.set_attribute(node_id, "checked", "");
                }
            }
            crate::layout::ToggleKind::Radio => {
                // A radio cannot be turned off by clicking it, and turning one
                // on turns off the others that answer the same question.
                if was_checked {
                    return false;
                }
                for other in self.radio_group(node_id) {
                    self.arena.remove_attribute(other, "checked");
                }
                self.arena.set_attribute(node_id, "checked", "");
            }
        }

        self.refresh_styles();
        true
    }

    /// Which kind of toggle this element is, if it is one.
    pub fn control_kind(&self, node_id: u32) -> Option<crate::layout::ToggleKind> {
        let node = self.arena.get(DomHandle(NodeId::from_raw(node_id)))?;
        if node.tag_name()? != "input" {
            return None;
        }
        match node.get_attr("type")?.trim().to_ascii_lowercase().as_str() {
            "checkbox" => Some(crate::layout::ToggleKind::Checkbox),
            "radio" => Some(crate::layout::ToggleKind::Radio),
            _ => None,
        }
    }

    /// The radio buttons that answer the same question as this one.
    ///
    /// Grouped by `name`, which is what the browser submits and what makes them
    /// exclusive. A radio with no name is a group of one.
    fn radio_group(&self, node_id: u32) -> Vec<u32> {
        let Some(name) = self
            .arena
            .get(DomHandle(NodeId::from_raw(node_id)))
            .and_then(|n| n.get_attr("name").map(|v| v.to_string()))
        else {
            return vec![node_id];
        };
        (0..self.arena.len() as u32)
            .filter(|&id| {
                self.control_kind(id) == Some(crate::layout::ToggleKind::Radio)
                    && self
                        .arena
                        .get(DomHandle(NodeId::from_raw(id)))
                        .and_then(|n| n.get_attr("name").map(|v| v.to_string()))
                        .as_deref()
                        == Some(name.as_str())
            })
            .collect()
    }

    /// The control a `<label>` stands for, if this element is one.
    ///
    /// Either the one it names with `for`, or the one inside it. Clicking a
    /// label is how most of a page's checkboxes are actually reached — the box
    /// itself is often hidden under it.
    pub fn label_target(&self, node_id: u32) -> Option<u32> {
        let node = self.arena.get(DomHandle(NodeId::from_raw(node_id)))?;
        if node.tag_name()? != "label" {
            return None;
        }
        if let Some(target) = node.get_attr("for") {
            let target = target.to_string();
            if let Some(id) = self.arena.find_by_id(&target) {
                return Some(id);
            }
        }
        self.first_control_within(node_id)
    }

    /// The first form control inside this element, in document order.
    fn first_control_within(&self, node_id: u32) -> Option<u32> {
        let node = self.arena.get(DomHandle(NodeId::from_raw(node_id)))?;
        let children: Vec<u32> = node.children.iter().map(|h| h.index() as u32).collect();
        for child in children {
            if self.control_kind(child).is_some() {
                return Some(child);
            }
            if let Some(found) = self.first_control_within(child) {
                return Some(found);
            }
        }
        None
    }

    /// The options of a `<select>`, as (dom id, label, selected).
    pub fn select_options(&self, select_id: u32) -> Vec<(u32, String, bool)> {
        let get_node = |id: u32| self.arena.get(DomHandle(NodeId::from_raw(id)));
        match get_node(select_id) {
            Some(node) => crate::layout::select_options(&node, get_node),
            None => Vec::new(),
        }
    }

    /// Choose an option of a `<select>` and relayout.
    ///
    /// `selected` is an attribute rather than a separate piece of state, so the
    /// change survives the layout rebuild the same way a typed input value does.
    pub fn select_option_and_recompute(&mut self, select_id: u32, option_id: u32) {
        for (id, _, _) in self.select_options(select_id) {
            if id == option_id {
                self.arena.set_attribute(id, "selected", "selected");
            } else {
                self.arena.remove_attribute(id, "selected");
            }
        }
        self.recompute_with_hover(&[]);
    }

    /// Estimate the memory footprint of this page's data structures.
    ///
    /// Pass the composite buffer size (in bytes) so the profiler can include it.
    /// Only available when the `memprof` feature is enabled.
    #[cfg(feature = "memprof")]
    pub fn profile(&self, composite_buffer_bytes: usize) -> crate::memprof::MemoryProfile {
        crate::memprof::profile_page(self, composite_buffer_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page with an eager image at the top and a lazy one far below it.
    fn lazily_loaded_page() -> Page {
        Page::new(
            "<html><body>
                <img src='top.png' width='100' height='100'>
                <div class='filler'></div>
                <img src='bottom.png' width='100' height='100' loading='lazy'>
              </body></html>",
            ".filler { display: block; height: 3000px; }",
            800.0,
            600.0,
        )
    }

    /// Every text run in the page, in the order it was laid out.
    fn laid_out_text(page: &Page) -> Vec<String> {
        fn walk(node: &crate::layout::LayoutNode, out: &mut Vec<String>) {
            if let Some(text) = &node.text {
                out.push(text.clone());
            }
            for child in &node.children {
                walk(child, out);
            }
        }
        let mut out = Vec::new();
        walk(&page.layout_root, &mut out);
        out
    }

    #[test]
    fn a_handler_that_dies_does_not_keep_its_prevent_default() {
        // The page asked the browser to stand aside so it could handle the
        // click itself, and then died before it did. Standing aside anyway
        // leaves a button that does nothing at all — which is what Amazon's
        // sign-in button was, because its handler reaches for `setTimeout`.
        let mut page = Page::new("<body><button id=go>go</button></body>", "", 400.0, 300.0);
        let go = page.arena.find_by_id("go").expect("the button");
        page.eval_script(&format!(
            "document.__elementById({go}).addEventListener('click', function (e) {{ \
               e.preventDefault(); \
               missingApi(); \
             }})"
        ));

        let outcome = page.dispatch_event_along(&[go], "click");
        assert_eq!(outcome.fired, 1, "the handler has to have run");
        assert!(
            !outcome.default_prevented,
            "a handler that threw does not get to suppress the click"
        );
    }

    #[test]
    fn a_handler_that_finishes_keeps_its_prevent_default() {
        // The other half of the rule: a page that handles the click and says
        // so is still obeyed. Only a handler that broke off loses its claim.
        let mut page = Page::new("<body><button id=go>go</button></body>", "", 400.0, 300.0);
        let go = page.arena.find_by_id("go").expect("the button");
        page.eval_script(&format!(
            "document.__elementById({go}).addEventListener('click', function (e) {{ \
               e.preventDefault(); \
             }})"
        ));

        let outcome = page.dispatch_event_along(&[go], "click");
        assert_eq!(outcome.fired, 1);
        assert!(outcome.default_prevented);
    }

    #[test]
    fn one_broken_handler_does_not_silence_a_working_one() {
        let mut page = Page::new("<body><button id=go>go</button></body>", "", 400.0, 300.0);
        let go = page.arena.find_by_id("go").expect("the button");
        page.eval_script(&format!(
            "var el = document.__elementById({go}); \
             el.addEventListener('click', function (e) {{ e.preventDefault(); missingApi(); }}); \
             el.addEventListener('click', function (e) {{ e.preventDefault(); }});"
        ));

        let outcome = page.dispatch_event_along(&[go], "click");
        assert_eq!(outcome.fired, 2);
        assert!(
            outcome.default_prevented,
            "the handler that finished still speaks for itself"
        );
    }

    #[test]
    fn a_password_is_never_drawn() {
        let mut page = Page::new(
            "<body><input id=pw type=password><input id=user type=text></body>",
            "",
            400.0,
            300.0,
        );
        let pw = page.arena.find_by_id("pw").expect("the password field");
        let user = page.arena.find_by_id("user").expect("the text field");
        page.set_input_value_and_recompute(pw, "hunter2");
        page.set_input_value_and_recompute(user, "haine");

        let drawn = laid_out_text(&page);
        assert!(
            !drawn.iter().any(|t| t.contains("hunter2")),
            "the password was painted onto the page: {drawn:?}"
        );
        assert!(
            drawn.iter().any(|t| t == "•••••••"),
            "it should be shown as one bullet per character: {drawn:?}"
        );
        assert!(
            drawn.iter().any(|t| t == "haine"),
            "an ordinary field is still shown: {drawn:?}"
        );
    }

    /// Vector prints an external link's target after it, built out of the
    /// element's own `href`. The generated box has to read the attribute off
    /// the element it hangs from, not off the box being generated.
    #[test]
    fn a_picture_that_failed_once_is_asked_for_again() {
        // A URL is marked as asked-for before the request, so two boxes sharing
        // a picture do not both fetch it. Nothing cleared that mark on failure,
        // so one bad response lost the picture for the life of the page.
        let mut page = Page::new("<body><img src='a.png'></body>", "", 400.0, 300.0);
        page.mark_images_requested(["a.png".to_string()]);
        assert!(page.requested_images.contains("a.png"));

        assert!(
            page.note_image_failed("a.png"),
            "the first failure earns a retry"
        );
        assert!(
            !page.requested_images.contains("a.png"),
            "and the mark is dropped so the next pass asks again"
        );

        page.mark_images_requested(["a.png".to_string()]);
        assert!(
            !page.note_image_failed("a.png"),
            "a second failure gives up, so a missing picture is not chased forever"
        );
        assert!(page.requested_images.contains("a.png"));
    }

    #[test]
    fn generated_content_can_quote_an_attribute_of_its_element() {
        let page = Page::new(
            r#"<html><body><a href="https://example.com/p">link</a></body></html>"#,
            r#"a::after { content: ' (' attr(href) ')' }"#,
            800.0,
            600.0,
        );
        assert_eq!(
            laid_out_text(&page),
            ["link", " (https://example.com/p)"],
            "the literal pieces and the attribute come out as one run of text"
        );
    }

    #[test]
    fn an_attribute_that_is_not_there_contributes_nothing() {
        let page = Page::new(
            r#"<html><body><a>no href</a></body></html>"#,
            r#"a::after { content: '[' attr(href) ']' }"#,
            800.0,
            600.0,
        );
        assert_eq!(
            laid_out_text(&page),
            ["no href", "[]"],
            "the brackets still print — only the attribute is empty"
        );
    }

    // -- List markers --

    /// Every run of painted text, as `(x, text)` rounded to the pixel.
    ///
    /// Markers are ordinary text once they are laid out, so a list reads out of
    /// here as the marker and the words beside it, at the places they will be
    /// drawn.
    fn painted_runs(page: &Page) -> Vec<(i32, String)> {
        crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|run| (run.x.round() as i32, run.text))
            .collect()
    }

    fn list_page(html: &str) -> Page {
        Page::new(html, "", 800.0, 600.0)
    }

    /// The content edge of a list: the body's 8px margin plus the 40px of
    /// padding the user-agent sheet gives `ul` and `ol` to hold the markers.
    const CONTENT_EDGE: i32 = 48;

    #[test]
    fn a_bulleted_item_is_marked_beside_its_text() {
        let page = list_page("<html><body><ul><li>Alpha</li><li>Beta</li></ul></body></html>");
        let runs = painted_runs(&page);

        assert_eq!(
            runs.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
            ["\u{2022}", "Alpha", "\u{2022}", "Beta"]
        );
        assert!(
            runs[0].0 < CONTENT_EDGE,
            "the bullet sits in the padding, left of the text: {runs:?}"
        );
        assert_eq!(
            (runs[1].0, runs[3].0),
            (CONTENT_EDGE, CONTENT_EDGE),
            "every item's text starts on the content edge, marker or not"
        );
    }

    #[test]
    fn an_ordered_list_counts_its_items() {
        let page = list_page("<html><body><ol><li>a</li><li>b</li><li>c</li></ol></body></html>");
        let markers: Vec<String> = painted_runs(&page)
            .into_iter()
            .map(|(_, text)| text)
            .filter(|text| text.ends_with('.'))
            .collect();
        assert_eq!(markers, ["1.", "2.", "3."]);
    }

    #[test]
    fn a_list_can_be_told_where_to_start_and_where_to_jump() {
        let page = list_page(
            "<html><body><ol start='3'><li>a</li><li value='7'>b</li><li>c</li></ol></body></html>",
        );
        let markers: Vec<String> = painted_runs(&page)
            .into_iter()
            .map(|(_, text)| text)
            .filter(|text| text.ends_with('.'))
            .collect();
        assert_eq!(
            markers,
            ["3.", "7.", "8."],
            "`value` moves the item it is on and everything after it"
        );
    }

    #[test]
    fn a_number_is_right_aligned_against_the_text_it_marks() {
        // Two digits reach further left than one; what stays put is the edge
        // the text starts on. Left-aligning the markers instead would stagger
        // the text of a list that runs past nine.
        let page = list_page("<html><body><ol start='9'><li>a</li><li>b</li></ol></body></html>");
        let runs = painted_runs(&page);
        let (nine, ten) = (runs[0].0, runs[2].0);
        assert!(ten < nine, "`10.` starts further left than `9.`: {runs:?}");
        assert_eq!((runs[1].0, runs[3].0), (CONTENT_EDGE, CONTENT_EDGE));
    }

    #[test]
    fn nested_lists_change_the_shape_of_their_bullets() {
        let page = list_page(
            "<html><body><ul><li>A<ul><li>B<ul><li>C</li></ul></li></ul></li></ul></body></html>",
        );
        let markers: Vec<String> = painted_runs(&page)
            .into_iter()
            .map(|(_, text)| text)
            .filter(|text| !text.chars().all(|c| c.is_ascii_alphabetic()))
            .collect();
        assert_eq!(
            markers,
            ["\u{2022}", "\u{25e6}", "\u{25aa}"],
            "disc, then circle, then square, so the levels are told apart"
        );
    }

    #[test]
    fn an_inside_marker_pushes_the_text_along_instead() {
        let page = list_page(
            "<html><body><ul style='list-style-position: inside'><li>Alpha</li></ul></body></html>",
        );
        let runs = painted_runs(&page);
        assert_eq!(runs[0].0, CONTENT_EDGE, "the marker is the text now");
        assert!(
            runs[1].0 > CONTENT_EDGE,
            "and the words start after it: {runs:?}"
        );
    }

    #[test]
    fn a_list_told_to_have_no_markers_has_none() {
        // Site navigation is written as a list and styled out of looking like
        // one. Marking it anyway would put a bullet beside every menu entry.
        let page =
            list_page("<html><body><ul style='list-style: none'><li>Alpha</li></ul></body></html>");
        assert_eq!(painted_runs(&page), [(CONTENT_EDGE, "Alpha".to_string())]);
    }

    #[test]
    fn only_the_first_line_of_an_item_makes_room_for_the_marker() {
        let page = Page::new(
            "<html><body><ul style='width:200px'><li>one two three four five six seven</li></ul></body></html>",
            "",
            800.0,
            600.0,
        );
        let runs = painted_runs(&page);
        let after_marker: Vec<i32> = runs
            .iter()
            .filter(|(_, text)| text == "one" || text == "five")
            .map(|(x, _)| *x)
            .collect();
        assert_eq!(
            after_marker,
            [CONTENT_EDGE, CONTENT_EDGE],
            "the wrapped line starts under the first, not under the bullet: {runs:?}"
        );
    }

    /// A `<li>` holding a `<p>` has no line of its own. Putting the marker
    /// there anyway made a line above the paragraph and pushed the item down by
    /// its height; it belongs on the paragraph's first line.
    #[test]
    fn an_item_built_out_of_blocks_is_marked_beside_its_first_line() {
        let page = list_page("<html><body><ul><li><p>Para</p></li></ul></body></html>");
        let runs = crate::layout::collect_text_nodes(&page.layout_root);
        assert_eq!(runs.len(), 2);
        assert_eq!(
            runs[0].y, runs[1].y,
            "the bullet is on the same line as the text it marks"
        );
        assert!(runs[0].x < runs[1].x);
    }

    // -- Flex item margins --

    /// The widths of the two pictures in a flex row, left to right.
    fn flex_row_widths(css: &str) -> Vec<(f32, f32)> {
        let page = Page::new(
            "<html><body><div class='wrap'>
                <div class='a'></div><div class='b'></div>
             </div></body></html>",
            css,
            800.0,
            600.0,
        );
        fn walk(node: &crate::layout::LayoutNode, out: &mut Vec<(f32, f32)>) {
            if node.rect.height > 0.0 && node.rect.width < 300.0 {
                out.push((node.rect.x, node.rect.width));
            }
            for child in &node.children {
                walk(child, out);
            }
        }
        let mut out = Vec::new();
        walk(&page.layout_root, &mut out);
        out
    }

    /// A margin on a flex item goes beside the item, not into it. It used to be
    /// taken off the item's own size, so the page logo — 50px wide with a 10px
    /// gap after it — was laid out 40px wide and squashed.
    #[test]
    fn a_flex_item_keeps_its_width_when_it_has_a_margin() {
        let plain = flex_row_widths(
            ".wrap { display: flex; width: 300px }
             .a { width: 50px; height: 50px }
             .b { width: 120px; height: 20px }",
        );
        let spaced = flex_row_widths(
            ".wrap { display: flex; width: 300px }
             .a { width: 50px; height: 50px; margin-right: 10px }
             .b { width: 120px; height: 20px }",
        );
        assert_eq!(plain[0].1, 50.0);
        assert_eq!(
            spaced[0].1, 50.0,
            "the margin is beside the picture, not inside it"
        );
        assert_eq!(
            spaced[1].0 - plain[1].0,
            10.0,
            "and what follows is pushed along by it"
        );
    }

    #[test]
    fn a_column_item_is_narrowed_by_the_margins_that_actually_narrow_it() {
        // In a column the main axis is vertical, so the margins that take room
        // from the width are the horizontal pair. Using the vertical pair made
        // an item with `margin-top` narrower and one with `margin-left` full
        // width — both backwards.
        let page = Page::new(
            "<html><body><div class='wrap'><div class='a'></div></div></body></html>",
            ".wrap { display: flex; flex-direction: column; width: 200px }
             .a { height: 20px; margin-top: 30px; margin-left: 10px }",
            800.0,
            600.0,
        );
        fn find(node: &crate::layout::LayoutNode) -> Option<f32> {
            if node.margin[0] == 30.0 {
                return Some(node.rect.width);
            }
            node.children.iter().find_map(find)
        }
        assert_eq!(
            find(&page.layout_root),
            Some(190.0),
            "200 wide less the 10px on its left, and nothing for the 30 on top"
        );
    }

    /// A column stacks downwards. It used to be positioned the way a row is —
    /// each item moved along the x axis by the *height* of the one before it —
    /// so a column of boxes marched sideways across the page.
    #[test]
    fn a_flex_column_stacks_its_items_downwards() {
        let page = Page::new(
            "<html><body><div id='wrap'>
                <div id='a'></div><div id='b'></div>
             </div></body></html>",
            "#wrap { display: flex; flex-direction: column; width: 200px }
             #a { height: 20px } #b { height: 30px }",
            800.0,
            600.0,
        );
        let (a, b) = (rect_of(&page, "a"), rect_of(&page, "b"));
        assert_eq!(a.x, b.x, "one above the other, not side by side");
        assert_eq!(
            b.y,
            a.y + a.height,
            "and the second starts where the first ends"
        );
        assert_eq!(
            rect_of(&page, "wrap").height,
            50.0,
            "the column is as tall as what it stacked"
        );
    }

    /// A flex container measured its height from its topmost child down. An
    /// item pushed below the content edge — by alignment, or by a taller one
    /// beside it — left that gap out, so the container came out shorter than
    /// what it held and its content spilled past the bottom edge.
    #[test]
    fn a_flex_row_is_tall_enough_for_an_item_that_sits_low_in_it() {
        let page = Page::new(
            "<html><body><div id='wrap'>
                <div id='tall'></div><div id='low'></div>
             </div></body></html>",
            "#wrap { display: flex; align-items: flex-end; width: 300px }
             #tall { width: 50px; height: 80px }
             #low { width: 50px; height: 20px }",
            800.0,
            600.0,
        );
        let wrap = rect_of(&page, "wrap");
        let low = rect_of(&page, "low");
        assert!(
            low.y + low.height <= wrap.y + wrap.height + 0.5,
            "the short item ends inside the container: item {low:?} in {wrap:?}"
        );
        assert!(wrap.height >= 80.0, "as tall as the tallest item: {wrap:?}");
    }

    #[test]
    fn a_flex_item_with_a_top_margin_is_counted_from_above_it() {
        // The outer edge of a box is its top less its margin. Adding the margin
        // instead moved the edge inwards, and the container lost that much
        // height.
        let page = Page::new(
            "<html><body><div id='wrap'><div id='a'></div></div></body></html>",
            "#wrap { display: flex; width: 200px }
             #a { width: 50px; height: 20px; margin-top: 30px }",
            800.0,
            600.0,
        );
        assert_eq!(rect_of(&page, "wrap").height, 50.0, "30 above, 20 of box");
    }

    // -- Absolutely positioned boxes --

    fn popup_page(css: &str) -> Page {
        Page::new(
            "<html><body><div id='anchor'><div id='pop'>menu</div></div></body></html>",
            css,
            400.0,
            300.0,
        )
    }

    /// The positioning pass walked only the boxes already pulled out of the
    /// flow, so an absolutely positioned box anywhere inside ordinary content
    /// was never laid out: it kept the empty rect it was built with and sat in
    /// the corner of the page. Every dropdown panel is one of those.
    #[test]
    fn an_absolute_box_inside_the_page_is_laid_out_at_all() {
        let page = popup_page(
            "body { margin: 0 }
             #anchor { position: relative; width: 200px; height: 40px }
             #pop { position: absolute; top: 40px; left: 0 }",
        );
        let pop = rect_of(&page, "pop");
        assert_eq!(pop.y, 40.0, "below the box it belongs to");
        assert!(
            pop.width > 0.0 && pop.height > 0.0,
            "and a box of its own: {pop:?}"
        );
    }

    /// `top: 100%` puts a box's top edge on the bottom edge of what contains
    /// it — how a menu hangs under the control it belongs to. A percentage
    /// cannot be resolved by the cascade, which has no containing block to take
    /// a fraction of, so it is carried unresolved to where there is one.
    #[test]
    fn a_percentage_inset_measures_against_the_containing_block() {
        let page = popup_page(
            "body { margin: 0 }
             #anchor { position: relative; width: 200px; height: 40px }
             #pop { position: absolute; top: 100%; left: 0 }",
        );
        assert_eq!(rect_of(&page, "pop").y, 40.0);
    }

    #[test]
    fn an_absolute_box_is_measured_against_the_nearest_positioned_ancestor() {
        // Not the page: a menu inside a positioned header belongs to the
        // header, and a menu inside nothing in particular belongs to the page.
        let inside = popup_page(
            "body { margin: 0 }
             #anchor { position: relative; margin-top: 100px; width: 200px; height: 40px }
             #pop { position: absolute; top: 0; left: 0 }",
        );
        assert_eq!(
            rect_of(&inside, "pop").y,
            100.0,
            "measured from the positioned box it sits in"
        );

        let loose = popup_page(
            "body { margin: 0 }
             #anchor { margin-top: 100px; width: 200px; height: 40px }
             #pop { position: absolute; top: 0; left: 0 }",
        );
        assert_eq!(
            rect_of(&loose, "pop").y,
            0.0,
            "with no positioned ancestor it measures from the page"
        );
    }

    /// An absolute box with no width shrinks to fit. This used to measure the
    /// *height* of its content and use that as a width, so a menu came out one
    /// line-height across with its text running down the page.
    #[test]
    fn an_absolute_box_shrinks_to_fit_its_words() {
        let page = Page::new(
            "<html><body><div id='anchor'><div id='pop'>a longer piece of text</div></div></body></html>",
            "body { margin: 0 }
             #anchor { position: relative; width: 300px; height: 40px }
             #pop { position: absolute; top: 100% }",
            400.0,
            300.0,
        );
        let pop = rect_of(&page, "pop");
        assert!(
            pop.width > 60.0,
            "as wide as the words in it, not as tall as they are: {pop:?}"
        );
        assert!(pop.width <= 300.0, "and never wider than what contains it");
    }

    // -- Checkboxes and radio buttons --

    fn menu_page(markup: &str) -> Page {
        Page::new(
            markup,
            "#panel { display: none } #cb:checked ~ #panel { display: block }",
            400.0,
            300.0,
        )
    }

    fn panel_is_open(page: &Page) -> bool {
        page.arena
            .find_by_id("panel")
            .and_then(|id| page.styles.get(&id))
            .is_some_and(|style| style.display != crate::css::DisplayType::None)
    }

    const MENU: &str = r#"<html><body>
        <input type="checkbox" id="cb"><label for="cb">Menu</label>
        <div id="panel">contents</div>
    </body></html>"#;

    /// Clicking the box writes the state back as an attribute, which is what
    /// `:checked` reads and what survives the layout rebuild.
    #[test]
    fn ticking_a_box_opens_the_panel_it_controls() {
        let mut page = menu_page(MENU);
        assert!(!panel_is_open(&page), "closed to begin with");

        let cb = page.arena.find_by_id("cb").expect("the checkbox");
        assert!(page.toggle_control_and_recompute(cb));
        assert!(panel_is_open(&page), "and open once the box is ticked");

        assert!(page.toggle_control_and_recompute(cb));
        assert!(!panel_is_open(&page), "and shut again on the second click");
    }

    /// The box itself is usually invisible under the control the reader sees,
    /// so the label is what actually gets clicked.
    #[test]
    fn a_label_stands_for_the_box_it_names() {
        let page = menu_page(MENU);
        let label = (0..page.arena.len() as u32)
            .find(|&id| page.label_target(id).is_some())
            .expect("a label pointing at something");
        assert_eq!(page.label_target(label), page.arena.find_by_id("cb"));
    }

    #[test]
    fn a_label_wrapped_round_a_box_stands_for_it_too() {
        let page = menu_page(
            r#"<html><body>
                <label id="l"><input type="checkbox" id="cb"> Menu</label>
                <div id="panel">contents</div>
            </body></html>"#,
        );
        let label = page.arena.find_by_id("l").expect("the label");
        assert_eq!(page.label_target(label), page.arena.find_by_id("cb"));
    }

    /// Turning one radio on turns off the others that answer the same question,
    /// and clicking the one that is already on does nothing — you cannot clear
    /// a radio by clicking it.
    #[test]
    fn a_radio_turns_the_others_in_its_group_off() {
        let mut page = Page::new(
            r#"<html><body>
                <input type="radio" name="size" id="s" checked>
                <input type="radio" name="size" id="m">
                <input type="radio" name="colour" id="red">
            </body></html>"#,
            "",
            400.0,
            300.0,
        );
        let checked = |page: &Page, id: &str| {
            page.arena
                .find_by_id(id)
                .and_then(|node| page.arena.get_attribute(node, "checked"))
                .is_some()
        };

        let medium = page.arena.find_by_id("m").expect("the second size");
        assert!(page.toggle_control_and_recompute(medium));
        assert!(checked(&page, "m"));
        assert!(!checked(&page, "s"), "the other size is off now");

        assert!(
            !page.toggle_control_and_recompute(medium),
            "clicking the chosen one again changes nothing"
        );
    }

    #[test]
    fn a_radio_in_another_group_is_left_alone() {
        let mut page = Page::new(
            r#"<html><body>
                <input type="radio" name="size" id="s">
                <input type="radio" name="colour" id="red" checked>
            </body></html>"#,
            "",
            400.0,
            300.0,
        );
        let size = page.arena.find_by_id("s").expect("the size");
        page.toggle_control_and_recompute(size);
        assert!(
            page.arena
                .find_by_id("red")
                .and_then(|id| page.arena.get_attribute(id, "checked"))
                .is_some(),
            "a different question keeps its answer"
        );
    }

    #[test]
    fn a_toggle_is_a_small_square_rather_than_a_text_field() {
        // Sized like a field, a checkbox came out 160px wide with room in it
        // for text it never shows.
        let page = Page::new(
            "<html><body><input type='checkbox' id='cb'></body></html>",
            "body { margin: 0 }",
            400.0,
            300.0,
        );
        let rect = rect_of(&page, "cb");
        assert_eq!((rect.width, rect.height), (13.0, 13.0));
    }

    #[test]
    fn the_mark_is_only_drawn_when_the_box_is_ticked() {
        let marks = |markup: &str| {
            let page = Page::new(markup, "body { margin: 0 }", 400.0, 300.0);
            crate::layout::collect_toggle_boxes(&page.layout_root)
        };
        let off = marks("<html><body><input type='checkbox'></body></html>");
        let on = marks("<html><body><input type='checkbox' checked></body></html>");
        assert_eq!(off.len(), 1);
        assert!(!off[0].1.checked);
        assert!(on[0].1.checked);
        assert_eq!(on[0].1.kind, crate::layout::ToggleKind::Checkbox);
    }

    // -- Form controls --

    /// Every painted run as `(text, x, colour)`, rounded to the pixel.
    fn runs_of(page: &Page) -> Vec<(String, i32, [u8; 4])> {
        crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|run| (run.text, run.x.round() as i32, run.color))
            .collect()
    }

    fn field_page(html: &str) -> Page {
        Page::new(
            html,
            "body { margin: 0 }
             input { width: 200px; height: 30px; padding: 4px 8px; border: 1px solid #767676 }",
            600.0,
            200.0,
        )
    }

    /// A field's text is its content, painted inside it. Read as an ordinary
    /// run it joined the line of the block around it — the search box's
    /// placeholder was laid out across its neighbours and the field itself came
    /// out ten pixels wide.
    #[test]
    fn a_field_holds_its_own_text() {
        let page =
            field_page("<html><body><div><input placeholder='Search'>after</div></body></html>");
        let field = rect_of_tag(&page, "input");
        assert_eq!((field.width, field.height), (200.0, 30.0));

        let runs = runs_of(&page);
        let hint = runs
            .iter()
            .find(|(text, _, _)| text.contains("Search"))
            .unwrap_or_else(|| panic!("the placeholder should be painted: {runs:?}"));
        assert!(
            (hint.1 as f32) >= field.x && (hint.1 as f32) < field.x + field.width,
            "and painted inside the field: {runs:?}"
        );
    }

    #[test]
    fn a_field_is_a_box_on_the_line_beside_it() {
        // The words after a field start after the whole control, not after the
        // width of whatever text happens to be in it.
        let with_hint =
            field_page("<html><body><div><input placeholder='Search'>after</div></body></html>");
        let without = field_page("<html><body><div><input>after</div></body></html>");
        let after_x = |page: &Page| {
            runs_of(page)
                .into_iter()
                .find(|(text, _, _)| text.contains("after"))
                .map(|(_, x, _)| x)
                .expect("the word after the field")
        };
        assert_eq!(
            after_x(&with_hint),
            after_x(&without),
            "what is in the field does not move what is beside it"
        );
    }

    #[test]
    fn a_placeholder_is_muted_and_a_value_is_not() {
        let hint = field_page("<html><body><input placeholder='Search'></body></html>");
        let typed = field_page("<html><body><input value='Search'></body></html>");
        let colour_of = |page: &Page| runs_of(page)[0].2;
        assert_ne!(
            colour_of(&hint),
            colour_of(&typed),
            "a prompt and something the reader typed should not look the same"
        );
        assert_eq!(colour_of(&typed), [0, 0, 0, 255]);
    }

    #[test]
    fn a_fields_text_starts_inside_its_frame() {
        let page = field_page("<html><body><input value='typed'></body></html>");
        let (_, x, _) = runs_of(&page)[0];
        assert_eq!(x, 9, "past the 1px border and the 8px of padding");
    }

    /// The rect of the first box built from this tag.
    fn rect_of_tag(page: &Page, tag: &str) -> Rect {
        fn walk(node: &crate::layout::LayoutNode, page: &Page, tag: &str) -> Option<Rect> {
            let is_it = node.dom_node_id.is_some_and(|id| {
                page.arena
                    .get(crate::html::DomHandle(crate::html::NodeId::from_raw(id)))
                    .and_then(|n| n.tag_name().map(|t| t.to_string()))
                    .as_deref()
                    == Some(tag)
            });
            if is_it {
                return Some(node.rect);
            }
            node.children.iter().find_map(|c| walk(c, page, tag))
        }
        walk(&page.layout_root, page, tag).unwrap_or_else(|| panic!("no <{tag}> laid out"))
    }

    // -- Inline backgrounds --

    /// Where the highlight was painted, one rectangle per line it covers.
    fn highlight_rects(html: &str) -> Vec<(i32, i32, i32)> {
        let page = Page::new(
            html,
            "body { margin: 0 } .h { background-color: yellow }",
            300.0,
            600.0,
        );
        crate::layout::collect_decorations(&page.layout_root)
            .into_iter()
            .filter(|d| d.background_color == Some([255, 255, 0, 255]))
            .map(|d| {
                (
                    d.x.round() as i32,
                    d.y.round() as i32,
                    d.width.round() as i32,
                )
            })
            .collect()
    }

    /// An inline box has no rect of its own — its text is laid out in the lines
    /// of the block around it — so a background on one was never painted at
    /// all. Every highlighted phrase on a page came out unmarked.
    #[test]
    fn a_background_on_an_inline_box_is_painted_where_its_words_are() {
        let marks = highlight_rects(
            "<html><body><p>before <span class='h'>marked</span> after</p></body></html>",
        );
        assert_eq!(marks.len(), 1, "one phrase, one mark: {marks:?}");
        let (x, _, width) = marks[0];
        assert!(x > 0, "it starts after the word in front of it: {marks:?}");
        assert!(width > 0);
    }

    #[test]
    fn a_space_inside_the_phrase_is_covered_rather_than_cut_out() {
        // The space between two words belongs to no element, so reading it as
        // somebody else's would end the mark and start a second one, leaving a
        // gap in the middle of the highlight.
        let one = highlight_rects("<html><body><p><span class='h'>two</span></p></body></html>");
        let two =
            highlight_rects("<html><body><p><span class='h'>two words</span></p></body></html>");
        assert_eq!(two.len(), 1, "still one mark: {two:?}");
        assert!(two[0].2 > one[0].2, "and a wider one");
    }

    #[test]
    fn a_phrase_broken_across_two_lines_is_marked_twice() {
        // Not once: a single rectangle from the start of the first line to the
        // end of the second would paint over everything in between.
        let marks = highlight_rects(
            "<html><body><p><span class='h'>one two three four five six seven eight nine</span></p></body></html>",
        );
        assert!(marks.len() >= 2, "one mark per line: {marks:?}");
        assert!(
            marks[0].1 < marks[1].1,
            "and they are on different lines: {marks:?}"
        );
    }

    #[test]
    fn a_phrase_keeps_its_mark_across_something_nested_in_it() {
        // A run carries the id of the innermost element it came from, so the
        // bold part looks like somebody else's unless the span recognises its
        // own descendants.
        let marks = highlight_rects(
            "<html><body><p><span class='h'>outer <b>bold</b> more</span></p></body></html>",
        );
        assert_eq!(marks.len(), 1, "one unbroken mark: {marks:?}");
    }

    #[test]
    fn a_box_with_a_rect_of_its_own_is_still_painted_from_it() {
        // Only boxes with nowhere to paint go through the fragment path; an
        // inline-block has a rect and must not be measured out of the lines.
        let page = Page::new(
            "<html><body><span id='i'></span></body></html>",
            "#i { display: inline-block; width: 30px; height: 10px; background-color: red }",
            300.0,
            600.0,
        );
        let marks: Vec<(f32, f32)> = crate::layout::collect_decorations(&page.layout_root)
            .into_iter()
            .filter(|d| d.background_color == Some([255, 0, 0, 255]))
            .map(|d| (d.width, d.height))
            .collect();
        assert_eq!(marks, [(30.0, 10.0)]);
    }

    // -- Masked icons --

    /// An icon drawn as a mask: one shape, coloured by the box it sits in.
    /// This is how a whole toolbar's worth of icons is usually written.
    fn masked_icon_page() -> Page {
        Page::new(
            "<html><body><span class='icon'></span></body></html>",
            ".icon { display: inline-block; width: 20px; height: 20px;
                     background-color: #202122;
                     -webkit-mask-image: url(search.svg);
                     mask-image: url(search.svg);
                     mask-repeat: no-repeat; }",
            800.0,
            600.0,
        )
    }

    /// An icon is an empty `<span>` with a size and a picture. The size used
    /// to be dropped on the way into the layout tree — width and height do
    /// nothing to a plain inline box, and inline-block was going down the same
    /// path — so the box came out a pixel square and never appeared.
    #[test]
    fn an_inline_block_keeps_the_size_it_was_given() {
        let page = Page::new(
            "<html><body><span class='i'></span></body></html>",
            ".i { display: inline-block; width: 20px; height: 20px; background-color: red }",
            800.0,
            600.0,
        );
        let deco = crate::layout::collect_decorations(&page.layout_root)
            .into_iter()
            .find(|d| d.background_color == Some([255, 0, 0, 255]))
            .expect("the box should paint something");
        assert_eq!((deco.width, deco.height), (20.0, 20.0));
    }

    #[test]
    fn a_plain_inline_box_is_still_as_wide_as_its_words() {
        // `width` does not apply to a non-replaced inline box, and helping
        // ourselves to it would squeeze every styled `<span>` on a page into
        // whatever a stylesheet meant for its block cousins asked for.
        let page = Page::new(
            "<html><body><span class='i'>some words here</span></body></html>",
            ".i { display: inline; width: 20px }",
            800.0,
            600.0,
        );
        let runs = crate::layout::collect_text_nodes(&page.layout_root);
        let right = runs
            .iter()
            .map(|run| run.x + run.width)
            .fold(0.0f32, f32::max);
        assert!(
            right > 28.0,
            "the words run past the 20px the rule asked for: {runs:?}"
        );
    }

    #[test]
    fn a_masked_box_carries_its_mask_to_the_painter() {
        let page = masked_icon_page();
        let deco = crate::layout::collect_decorations(&page.layout_root)
            .into_iter()
            .find(|d| d.mask_image.is_some())
            .expect("the icon should reach the paint list");
        assert_eq!(deco.mask_image.as_deref(), Some("search.svg"));
        assert_eq!(deco.mask_repeat, crate::css::BackgroundRepeat::NoRepeat);
        assert_eq!(
            deco.background_color,
            Some([32, 33, 34, 255]),
            "the colour the mask will be painted in"
        );
    }

    /// The mask is a picture and has to be fetched like one. Without this the
    /// box knows its shape and never gets it.
    #[test]
    fn a_mask_is_fetched_like_any_other_picture() {
        let page = masked_icon_page();
        let urls: Vec<String> = page
            .pending_image_requests(Rect::new(0.0, 0.0, 800.0, 600.0))
            .into_iter()
            .map(|(url, _, _)| url)
            .collect();
        assert!(
            urls.iter().any(|url| url.contains("search.svg")),
            "{urls:?}"
        );
    }

    #[test]
    fn a_lazy_image_below_the_fold_is_not_requested_yet() {
        let page = lazily_loaded_page();
        let urls: Vec<String> = page
            .pending_image_requests(Rect::new(0.0, 0.0, 800.0, 600.0))
            .into_iter()
            .map(|(url, _, _)| url)
            .collect();
        assert!(urls.iter().any(|url| url.contains("top.png")));
        assert!(
            !urls.iter().any(|url| url.contains("bottom.png")),
            "the lazy image is 3000px down, so it can wait: {urls:?}"
        );
    }

    #[test]
    fn scrolling_to_a_lazy_image_asks_for_it() {
        let page = lazily_loaded_page();
        let urls: Vec<String> = page
            .pending_image_requests(Rect::new(0.0, 2800.0, 800.0, 600.0))
            .into_iter()
            .map(|(url, _, _)| url)
            .collect();
        assert!(
            urls.iter().any(|url| url.contains("bottom.png")),
            "got {urls:?}"
        );
    }

    #[test]
    fn an_eager_image_is_requested_wherever_it_sits() {
        let page = Page::new(
            "<html><body>
                <div style='height: 3000px'></div>
                <img src='deep.png' width='10' height='10'>
              </body></html>",
            "",
            800.0,
            600.0,
        );
        let urls: Vec<String> = page
            .pending_image_requests(Rect::new(0.0, 0.0, 800.0, 600.0))
            .into_iter()
            .map(|(url, _, _)| url)
            .collect();
        assert!(urls.iter().any(|url| url.contains("deep.png")));
    }

    #[test]
    fn an_image_already_asked_for_is_not_asked_for_again() {
        let mut page = lazily_loaded_page();
        let first = page.pending_image_requests(Rect::new(0.0, 0.0, 800.0, 600.0));
        assert!(!first.is_empty());
        page.mark_images_requested(first.into_iter().map(|(url, _, _)| url));
        assert!(
            page.pending_image_requests(Rect::new(0.0, 0.0, 800.0, 600.0))
                .is_empty()
        );
    }

    #[test]
    fn an_animation_is_already_showing_its_first_frame_when_the_page_is_laid_out() {
        let page = Page::new(
            "<html><body><div id='box'>x</div></body></html>",
            "@keyframes grow { from { width: 20px } to { width: 400px } }
             #box { display: block; animation: grow 100s linear infinite; }",
            800.0,
            600.0,
        );
        let width = find_box_width(&page.layout_root).expect("the box is laid out");
        assert!(
            (20.0..40.0).contains(&width),
            "a hundred-second animation has barely begun: {width}"
        );
        assert!(
            page.animations_running(),
            "and it keeps the page repainting"
        );
    }

    #[test]
    fn a_page_with_no_animation_does_not_ask_to_be_repainted() {
        let page = Page::new(
            "<html><body><div id='box'>x</div></body></html>",
            "#box { display: block; width: 200px; }",
            800.0,
            600.0,
        );
        assert!(!page.animations_running());
    }

    #[test]
    fn a_transition_eases_a_change_the_cascade_makes() {
        let mut page = Page::new(
            "<html><body><div id='box'>x</div></body></html>",
            "#box { display: block; width: 100px; transition: width 100s linear; }",
            800.0,
            600.0,
        );
        assert_eq!(find_box_width(&page.layout_root), Some(100.0));

        // A script changing the style is the same kind of change a `:hover`
        // rule makes: the cascade produces a new value, and the transition is
        // what stops the box arriving there at once.
        page.eval_script("document.getElementById('box').style.setProperty('width', '300px')");

        let width = find_box_width(&page.layout_root).expect("the box is laid out");
        assert!(
            (100.0..120.0).contains(&width),
            "the box has set out but not arrived: {width}"
        );
        assert!(page.animations_running());
    }

    /// The laid-out width of the box the animation tests use.
    fn find_box_width(node: &crate::layout::LayoutNode) -> Option<f32> {
        if node.dom_node_id.is_some() && node.rect.height > 0.0 && node.explicit_width.is_some() {
            return Some(node.rect.width);
        }
        node.children.iter().find_map(find_box_width)
    }

    /// The media boxes of a page built from this markup.
    fn media_boxes(html: &str) -> Vec<crate::layout::MediaBox> {
        let page = Page::new(html, "", 800.0, 600.0);
        crate::layout::collect_media_boxes(&page.layout_root)
    }

    #[test]
    fn a_video_takes_the_default_size_css_gives_it() {
        let boxes = media_boxes("<html><body><video></video></body></html>");
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].kind, crate::layout::MediaKind::Video);
        assert_eq!((boxes[0].rect.width, boxes[0].rect.height), (300.0, 150.0));
        assert!(!boxes[0].controls);
    }

    #[test]
    fn a_video_is_sized_by_its_attributes() {
        let boxes = media_boxes(
            "<html><body><video width='640' height='360' controls></video></body></html>",
        );
        assert_eq!((boxes[0].rect.width, boxes[0].rect.height), (640.0, 360.0));
        assert!(boxes[0].controls);
    }

    #[test]
    fn a_poster_is_fetched_like_any_other_picture() {
        let page = Page::new(
            "<html><body><video poster='frame.jpg'></video></body></html>",
            "",
            800.0,
            600.0,
        );
        let urls: Vec<String> = page
            .pending_image_requests(Rect::new(0.0, 0.0, 800.0, 600.0))
            .into_iter()
            .map(|(url, _, _)| url)
            .collect();
        assert!(
            urls.iter().any(|url| url.contains("frame.jpg")),
            "got {urls:?}"
        );
    }

    #[test]
    fn an_audio_element_shows_nothing_unless_it_has_controls() {
        assert!(media_boxes("<html><body><audio src='a.mp3'></audio></body></html>").is_empty());

        let boxes = media_boxes("<html><body><audio src='a.mp3' controls></audio></body></html>");
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].kind, crate::layout::MediaKind::Audio);
        assert!(boxes[0].rect.height > 0.0);
    }

    #[test]
    fn the_fallback_inside_a_media_element_is_not_put_on_the_page() {
        let page = Page::new(
            "<html><body><video>Your browser cannot play this.</video></body></html>",
            "",
            800.0,
            600.0,
        );
        let texts = crate::layout::collect_text_nodes(&page.layout_root);
        assert!(
            !texts.iter().any(|t| t.text.contains("cannot play")),
            "the fallback is for browsers without video, not for this one"
        );
    }

    #[test]
    fn a_canvas_is_a_box_of_the_size_its_attributes_declare() {
        let page = Page::new(
            "<html><body><canvas width='320' height='200'></canvas></body></html>",
            "",
            800.0,
            600.0,
        );
        let boxes = crate::layout::collect_canvas_boxes(&page.layout_root);
        assert_eq!(boxes.len(), 1);
        assert_eq!((boxes[0].rect.width, boxes[0].rect.height), (320.0, 200.0));
    }

    #[test]
    fn a_canvas_with_no_attributes_takes_the_html_default_size() {
        let page = Page::new(
            "<html><body><canvas></canvas></body></html>",
            "",
            800.0,
            600.0,
        );
        let boxes = crate::layout::collect_canvas_boxes(&page.layout_root);
        assert_eq!((boxes[0].rect.width, boxes[0].rect.height), (300.0, 150.0));
    }

    #[test]
    fn what_a_script_drew_survives_the_relayout_after_it() {
        let mut page = Page::new(
            "<html><body><canvas id='c' width='20' height='20'></canvas></body></html>",
            "",
            800.0,
            600.0,
        );
        page.eval_script(
            "var g = document.getElementById('c').getContext('2d');
             g.fillStyle = 'red';
             g.fillRect(0, 0, 20, 20);",
        );
        let canvas = crate::layout::collect_canvas_boxes(&page.layout_root)[0];
        let surface = page
            .canvas_surface(canvas.dom_node_id)
            .expect("the box and the surface agree on which canvas this is");
        assert_eq!(surface.pixels[3], 255);
    }

    #[test]
    fn the_fallback_inside_a_canvas_is_not_put_on_the_page() {
        let page = Page::new(
            "<html><body><canvas>No canvas here.</canvas></body></html>",
            "",
            800.0,
            600.0,
        );
        let texts = crate::layout::collect_text_nodes(&page.layout_root);
        assert!(!texts.iter().any(|t| t.text.contains("No canvas")));
    }

    fn frame_boxes(html: &str) -> Vec<crate::layout::FrameBox> {
        Page::new(html, "", 800.0, 600.0).frame_boxes()
    }

    #[test]
    fn an_iframe_is_a_box_of_the_default_size_with_room_for_its_document() {
        let boxes = frame_boxes("<html><body><iframe src='inner.html'></iframe></body></html>");
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].src, "inner.html");
        assert_eq!((boxes[0].rect.width, boxes[0].rect.height), (300.0, 150.0));
        assert!(
            boxes[0].content.width < boxes[0].rect.width,
            "the UA border takes a couple of pixels off each side"
        );
    }

    #[test]
    fn an_iframe_is_sized_by_its_attributes() {
        let boxes = frame_boxes(
            "<html><body><iframe src='a' width='500' height='90'></iframe></body></html>",
        );
        assert_eq!((boxes[0].rect.width, boxes[0].rect.height), (500.0, 90.0));
    }

    #[test]
    fn an_iframe_with_no_source_embeds_nothing() {
        assert!(frame_boxes("<html><body><iframe></iframe></body></html>").is_empty());
    }

    #[test]
    fn an_object_pointing_at_a_picture_is_a_picture() {
        let page = Page::new(
            "<html><body><object data='chart.png'></object></body></html>",
            "",
            800.0,
            600.0,
        );
        assert!(page.frame_boxes().is_empty());
        let images = crate::layout::collect_image_nodes(&page.layout_root);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].src, "chart.png");
    }

    #[test]
    fn an_object_declaring_an_image_type_is_a_picture_whatever_its_url_looks_like() {
        let page = Page::new(
            "<html><body><object data='/render?id=7' type='image/png'></object></body></html>",
            "",
            800.0,
            600.0,
        );
        assert!(page.frame_boxes().is_empty());
        assert_eq!(
            crate::layout::collect_image_nodes(&page.layout_root).len(),
            1
        );
    }

    #[test]
    fn an_embed_pointing_at_a_document_gets_a_context_of_its_own() {
        let boxes = frame_boxes("<html><body><embed src='player.html'></embed></body></html>");
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].src, "player.html");
    }

    #[test]
    fn the_fallback_inside_an_iframe_is_not_put_on_the_page() {
        let page = Page::new(
            "<html><body><iframe src='a'>Frames are not supported.</iframe></body></html>",
            "",
            800.0,
            600.0,
        );
        let texts = crate::layout::collect_text_nodes(&page.layout_root);
        assert!(!texts.iter().any(|t| t.text.contains("not supported")));
    }

    #[test]
    fn a_frame_holds_the_document_put_into_it() {
        let mut page = Page::new(
            "<html><body><iframe src='inner.html'></iframe></body></html>",
            "",
            800.0,
            600.0,
        );
        let holder = page.frame_boxes()[0].dom_node_id;
        assert!(page.frame(holder).is_none());

        let inner = Page::new(
            "<html><head><title>Inner</title></head><body>hello</body></html>",
            "",
            296.0,
            146.0,
        );
        page.set_frame(holder, inner);
        assert_eq!(page.frame(holder).map(|p| p.title.as_str()), Some("Inner"));
    }

    #[test]
    fn page_new_parses_and_layouts() {
        let page = Page::new(
            "<html><body><div id='x'>Hello</div></body></html>",
            "div { display: block; background-color: blue; padding: 10px; }",
            800.0,
            600.0,
        );

        assert!(
            page.layout_root.children.len() > 0,
            "Layout root should have children"
        );
    }

    #[test]
    fn page_collect_rects_basic() {
        let page = Page::new(
            "<html><body>
                <div class='a'>First</div>
                <div class='b'>Second</div>
              </body></html>",
            ".a { display: block; background-color: red; padding: 10px; }
             .b { display: block; background-color: green; padding: 10px; }",
            800.0,
            600.0,
        );

        let rects = page.collect_rects();
        assert!(
            rects.len() >= 2,
            "Should have at least 2 colored rects, got {}",
            rects.len()
        );

        // Verify colors are set
        for (_, color) in &rects {
            assert!(color.is_some(), "Collected rects should have colors");
        }
    }

    #[test]
    fn full_pipeline_smoke_test() {
        let page = Page::new(
            r#"<html><body>
                <div id="header" class="header">Header</div>
                <div class="content">
                    <p class="box green">Green box</p>
                    <p class="box red">Red box</p>
                </div>
                <div id="footer" class="footer">Footer</div>
              </body></html>"#,
            r#".header { display: block; background-color: blue; padding: 20px; }
               .content { display: block; }
               .box { display: block; padding: 15px; }
               .green { background-color: green; }
               .red { background-color: red; }
               .footer { display: block; background-color: orange; padding: 10px; }"#,
            1280.0,
            800.0,
        );

        let rects = page.collect_rects();

        // Should have multiple colored rectangles from the styled divs/ps
        assert!(
            !rects.is_empty(),
            "Pipeline should produce at least one render rect"
        );

        // All collected rects should have valid dimensions
        for (rect, _) in &rects {
            assert!(rect.width >= 0.0, "Rect width should be non-negative");
            assert!(rect.height >= 0.0, "Rect height should be non-negative");
        }
    }

    #[test]
    fn flexbox_pipeline_test() {
        // Full pipeline: HTML with flex container → CSS flex properties → layout → render rects
        let page = Page::new(
            r#"<html><body>
                <div class="flex-container">
                    <div class="item red">Item 1</div>
                    <div class="item green">Item 2</div>
                    <div class="item blue">Item 3</div>
                </div>
              </body></html>"#,
            r#".flex-container { display: flex; flex-direction: row; padding: 10px; }
               .item { flex-grow: 1; padding: 5px; }
               .red { background-color: red; }
               .green { background-color: green; }
               .blue { background-color: blue; }"#,
            800.0,
            600.0,
        );

        let rects = page.collect_rects();

        // Should have colored rectangles from the flex items
        assert!(
            !rects.is_empty(),
            "Flexbox pipeline should produce render rects"
        );

        // Find the three colored items and verify they are positioned left-to-right
        let red_rects: Vec<_> = rects
            .iter()
            .filter(|(_, c)| c == &Some([255, 0, 0, 255]))
            .collect();
        let green_rects: Vec<_> = rects
            .iter()
            .filter(|(_, c)| c == &Some([0, 128, 0, 255]))
            .collect();
        let blue_rects: Vec<_> = rects
            .iter()
            .filter(|(_, c)| c == &Some([0, 0, 255, 255]))
            .collect();

        // At minimum, we expect the flex items to produce colored rects
        assert!(
            red_rects.len() >= 1 || green_rects.len() >= 1 || blue_rects.len() >= 1,
            "Expected at least one colored flex item"
        );

        // All rects should have non-negative dimensions
        for (rect, _) in &rects {
            assert!(rect.width >= 0.0);
            assert!(rect.height >= 0.0);
        }
    }

    // ------ Widths that come from the containing block ------

    /// The laid-out width of the first element carrying `class`.
    fn width_of(page: &Page, class: &str) -> f32 {
        fn find(arena: &DomArena, node: &crate::layout::LayoutNode, class: &str) -> Option<f32> {
            if let Some(id) = node.dom_node_id {
                let handle = crate::html::DomHandle(crate::html::NodeId::from_raw(id));
                if let Some(dom) = arena.get(handle) {
                    if dom
                        .get_attr("class")
                        .is_some_and(|c| c.split(' ').any(|c| c == class))
                    {
                        return Some(node.rect.width);
                    }
                }
            }
            node.children
                .iter()
                .find_map(|child| find(arena, child, class))
        }
        find(&page.arena, &page.layout_root, class)
            .unwrap_or_else(|| panic!("no element with class {class}"))
    }

    /// A percentage width is a share of the containing block. The cascade
    /// cannot resolve one — it does not know how wide the parent came out — so
    /// they used to be dropped, which a block box hides by filling its parent
    /// anyway.
    #[test]
    fn a_percentage_width_is_a_share_of_the_containing_block() {
        let page = Page::new(
            r#"<body><div class="outer"><div class="inner">x</div></div></body>"#,
            ".outer { width: 800px } .inner { width: 50% }",
            1000.0,
            600.0,
        );
        assert_eq!(width_of(&page, "inner"), 400.0);
    }

    /// On a flex item the dropped percentage was not hidden at all: the item
    /// fell back to its content size. `width: 100%` on ja.wikipedia.org's
    /// header left it 300px wide — its `min-width` — inside a 1580px window.
    #[test]
    fn a_flex_item_honours_a_percentage_width() {
        let page = Page::new(
            r#"<body><div class="fc"><header class="h">x</header></div></body>"#,
            ".fc { display: flex; justify-content: center; width: 800px }
             .h { width: 100%; min-width: 18.75em; max-width: 99.75rem }",
            1000.0,
            600.0,
        );
        assert_eq!(width_of(&page, "h"), 800.0);
    }

    #[test]
    fn a_percentage_min_or_max_width_resolves_too() {
        let page = Page::new(
            r#"<body><div class="outer"><div class="inner">x</div></div></body>"#,
            ".outer { width: 800px } .inner { width: 200px; min-width: 50% }",
            1000.0,
            600.0,
        );
        assert_eq!(width_of(&page, "inner"), 400.0, "min-width: 50% wins");
    }

    /// A row's main axis is horizontal, so an auto-width item measures its
    /// content *width*. It used to measure the item's height instead, which is
    /// how a menu item ended up 1px across with its label running down the page.
    #[test]
    fn an_auto_width_flex_item_in_a_row_is_as_wide_as_its_content() {
        let page = Page::new(
            r#"<body><ul class="bar"><li class="one"><a>Log in</a></li></ul></body>"#,
            ".bar { display: flex; margin: 0; padding: 0 } .one { display: block }",
            1000.0,
            600.0,
        );
        let width = width_of(&page, "one");
        assert!(
            width > 30.0,
            "an item holding 'Log in' cannot be {width}px wide"
        );
    }

    /// A row of flex items stands side by side, so the space the row needs is
    /// their sum. Measuring it as the widest item made every other item shrink
    /// to fit inside the longest one.
    #[test]
    fn a_flex_row_asks_for_the_sum_of_its_items() {
        let page = Page::new(
            r#"<body><div class="wrap"><ul class="bar">
                 <li class="a"><a>Donate</a></li>
                 <li class="b"><a>Create account</a></li>
                 <li class="c"><a>Log in</a></li>
               </ul></div></body>"#,
            ".wrap { display: flex } .bar { display: flex; margin: 0; padding: 0 }
             li { display: block }",
            1000.0,
            600.0,
        );
        let (a, b, c) = (
            width_of(&page, "a"),
            width_of(&page, "b"),
            width_of(&page, "c"),
        );
        assert!(
            b > a && b > c,
            "the longest label needs the widest item: {a}, {b}, {c}"
        );
        assert!(
            width_of(&page, "bar") >= a + b + c,
            "the row must hold all three: {a} + {b} + {c} in {}",
            width_of(&page, "bar")
        );
    }

    /// `font-size: 150%` is a multiple of the parent's size, and so is `1.5em`.
    /// Percentages were dropped outright, which left ja.wikipedia.org's
    /// headings at body size.
    #[test]
    fn a_percentage_font_size_multiplies_the_parents() {
        let page = Page::new(
            r#"<body><div class="parent"><span class="child">x</span></div></body>"#,
            ".parent { font-size: 20px } .child { font-size: 150% }",
            1000.0,
            600.0,
        );
        fn font_size(
            arena: &DomArena,
            node: &crate::layout::LayoutNode,
            class: &str,
        ) -> Option<f32> {
            if let Some(id) = node.dom_node_id {
                let handle = crate::html::DomHandle(crate::html::NodeId::from_raw(id));
                if let Some(dom) = arena.get(handle) {
                    if dom.get_attr("class") == Some(class) {
                        return Some(node.font_size);
                    }
                }
            }
            node.children
                .iter()
                .find_map(|child| font_size(arena, child, class))
        }
        assert_eq!(
            font_size(&page.arena, &page.layout_root, "child"),
            Some(30.0)
        );
    }

    #[test]
    fn page_img_tag_creates_layout_node_with_src() {
        // Verify that <img> tags get their src attribute extracted into layout nodes.
        // Note: Without explicit width/height CSS, inline <img> elements will have
        // zero dimensions and be filtered by collect_image_nodes (which requires
        // positive dimensions). The image_src field IS set correctly on the node —
        // this test verifies that behavior via a direct layout node check.
        use crate::layout::{LayoutDomNode, LayoutNode};

        let page = Page::new(
            r#"<html><body>
                <img src="https://example.com/logo.png" />
              </body></html>"#,
            "",
            800.0,
            600.0,
        );

        // Walk layout tree looking for a node with image_src set
        fn find_image_node(node: &LayoutNode) -> Option<&LayoutNode> {
            if node.image_src.is_some() {
                return Some(node);
            }
            for child in &node.children {
                if let Some(found) = find_image_node(child) {
                    return Some(found);
                }
            }
            None
        }

        let img_node = find_image_node(&page.layout_root);
        assert!(
            img_node.is_some(),
            "Expected an img node with image_src set"
        );
        assert_eq!(
            img_node.unwrap().image_src.as_deref(),
            Some("https://example.com/logo.png")
        );
    }

    #[test]
    fn background_image_reaches_the_decoration_list() {
        let page = Page::new(
            "<html><body><div class='hero'>x</div></body></html>",
            ".hero { display: block; width: 300px; height: 200px; \
             background: #eee url(hero.png) no-repeat center / cover; }",
            800.0,
            600.0,
        );

        let deco = crate::layout::collect_decorations(&page.layout_root)
            .into_iter()
            .find(|d| d.background_image.is_some())
            .expect("the hero div should carry a background image");

        assert_eq!(deco.background_image.as_deref(), Some("hero.png"));
        assert_eq!(deco.background_size, css::BackgroundSize::Cover);
        assert_eq!(deco.background_repeat, css::BackgroundRepeat::NoRepeat);
        assert_eq!(deco.background_color, Some([238, 238, 238, 255]));
    }

    /// A page with one `<select>` and the given option markup.
    fn select_page(options: &str) -> Page {
        Page::new(
            &format!("<html><body><select id='s'>{options}</select></body></html>"),
            "",
            800.0,
            600.0,
        )
    }

    fn select_id(page: &Page) -> u32 {
        page.arena
            .find_by_id("s")
            .expect("the select is in the DOM")
    }

    #[test]
    fn a_select_shows_only_its_selected_option() {
        // Without the UA `option { display: none }` every label pours into the
        // page as flow content.
        let page =
            select_page("<option>Red</option><option selected>Green</option><option>Blue</option>");

        let texts: Vec<String> = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert_eq!(texts, vec!["Green".to_string()]);
    }

    #[test]
    fn a_select_with_no_selected_attribute_shows_the_first_option() {
        let page = select_page("<option>First</option><option>Second</option>");
        let texts: Vec<String> = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert_eq!(texts, vec!["First".to_string()]);
    }

    #[test]
    fn select_options_are_listed_with_their_state() {
        let page = select_page("<option>A</option><option selected>B</option>");
        let options = page.select_options(select_id(&page));

        assert_eq!(options.len(), 2);
        assert_eq!(options[0].1, "A");
        assert!(!options[0].2);
        assert_eq!(options[1].1, "B");
        assert!(options[1].2, "the marked option reports as selected");
    }

    #[test]
    fn options_inside_an_optgroup_are_found() {
        let page = select_page(
            "<optgroup label='Warm'><option>Red</option></optgroup>\
             <optgroup label='Cool'><option>Blue</option></optgroup>",
        );
        let labels: Vec<String> = page
            .select_options(select_id(&page))
            .into_iter()
            .map(|(_, label, _)| label)
            .collect();
        assert_eq!(labels, vec!["Red".to_string(), "Blue".to_string()]);
    }

    #[test]
    fn choosing_an_option_moves_the_selection_and_relayouts() {
        let mut page = select_page("<option>A</option><option selected>B</option>");
        let sid = select_id(&page);
        let first = page.select_options(sid)[0].0;

        page.select_option_and_recompute(sid, first);

        let options = page.select_options(sid);
        assert!(options[0].2, "the clicked option is now selected");
        assert!(!options[1].2, "the previous selection was cleared");

        let texts: Vec<String> = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert_eq!(
            texts,
            vec!["A".to_string()],
            "the control shows the new label"
        );
    }

    /// Where the single text run of a 400px paragraph lands.
    fn aligned_text_x(align: &str) -> (f32, f32) {
        let page = Page::new(
            "<html><body><p>hello</p></body></html>",
            &format!("body {{ margin: 0 }} p {{ width: 400px; text-align: {align}; }}"),
            800.0,
            600.0,
        );
        let runs = crate::layout::collect_text_nodes(&page.layout_root);
        assert_eq!(runs.len(), 1, "expected one run, got {runs:?}");
        (runs[0].x, runs[0].width)
    }

    /// Find the widest box in the tree whose display matches.
    fn find_box(node: &crate::layout::LayoutNode, display: css::DisplayType) -> Option<Rect> {
        let mut found = if node.display == display {
            Some(node.rect)
        } else {
            None
        };
        for child in node.children.iter().chain(node.absolute_children.iter()) {
            if let Some(rect) = find_box(child, display) {
                if found.is_none_or(|f: Rect| rect.width > f.width) {
                    found = Some(rect);
                }
            }
        }
        found
    }

    /// The rect of the element with the given id.
    fn rect_of(page: &Page, id: &str) -> Rect {
        let dom_id = page.arena.find_by_id(id).expect("element is in the DOM");
        crate::layout::find_layout_rect_by_dom_id(&page.layout_root, dom_id)
            .expect("element is laid out")
    }

    #[test]
    fn a_specified_width_is_not_shrunk_to_the_containing_block() {
        // CSS uses a specified width as specified; the box overflows rather than
        // shrinking. Clamping it left a bordered box narrower than the content
        // sized from that same width — a frame narrower than its image.
        let page = Page::new(
            "<html><body><div class='outer'><div id='wide'></div></div></body></html>",
            "body { margin: 0 } .outer { width: 200px } \
             #wide { width: 500px; border: 1px solid black }",
            800.0,
            600.0,
        );
        assert_eq!(rect_of(&page, "wide").width, 500.0);
    }

    #[test]
    fn max_width_still_cuts_a_specified_width_down() {
        // Removing the containing-block clamp must not remove the one clamp CSS
        // does apply.
        let page = Page::new(
            "<html><body><div id='capped'></div></body></html>",
            "body { margin: 0 } #capped { width: 500px; max-width: 300px }",
            800.0,
            600.0,
        );
        assert_eq!(rect_of(&page, "capped").width, 300.0);
    }

    #[test]
    fn a_box_with_a_specified_width_does_not_give_way_to_a_float() {
        // Narrowing a block to sit beside a float is for auto widths. A
        // specified width stays specified — this is the path the Wikipedia
        // image frame went through, since `display: flex` establishes a BFC.
        let page = Page::new(
            "<html><body>\
             <div class='f'></div><div id='flex'></div>\
             </body></html>",
            "body { margin: 0 } .f { float: left; width: 300px; height: 100px } \
             #flex { display: flex; width: 600px; border: 1px solid black }",
            800.0,
            600.0,
        );
        assert_eq!(
            rect_of(&page, "flex").width,
            600.0,
            "the specified width survives the float narrowing"
        );
    }

    #[test]
    fn an_auto_width_block_is_left_to_the_float_logic() {
        // The narrowing guard keys off `explicit_width`, so an auto-width box
        // must reach the float code exactly as before. Asserting the width here
        // would pin unrelated float behaviour, so this only pins that no width
        // was invented for it.
        let page = Page::new(
            "<html><body><div class='f'></div><div id='auto'></div></body></html>",
            "body { margin: 0 } .f { float: left; width: 300px; height: 100px } \
             #auto { display: flex; height: 50px }",
            800.0,
            600.0,
        );
        let dom_id = page.arena.find_by_id("auto").unwrap();
        assert_eq!(page.styles.get(&dom_id).unwrap().explicit_width, None);
        assert!(rect_of(&page, "auto").width > 0.0);
    }

    #[test]
    fn an_inline_block_shrinks_to_fit_instead_of_collapsing_to_a_pixel() {
        // An inline-block's rect is empty when inline box collection reads it,
        // and line breaking floored the empty one at 1px. The box then laid its
        // own text out in that pixel: every CJK character is a break
        // opportunity, so a Japanese caption came out one character per line.
        let page = Page::new(
            "<html><body><div class='wrap'><span class='cap'>\
             日本語のキャプションが一行に収まる</span></div></body></html>",
            "body { margin: 0 } .wrap { width: 600px } .cap { display: inline-block }",
            800.0,
            600.0,
        );

        let cap = find_box(&page.layout_root, css::DisplayType::InlineBlock)
            .expect("the inline-block is in the layout tree");
        assert!(
            cap.width > 100.0,
            "the inline-block should shrink to fit its text, got width {}",
            cap.width
        );

        let runs = crate::layout::collect_text_nodes(&page.layout_root);
        assert!(
            runs.len() < 5,
            "the caption should not break per character, got {} runs: {:?}",
            runs.len(),
            runs.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn content_after_an_inline_block_clears_its_real_height() {
        // The line's height came from the same 1px floor, so whatever followed
        // was placed a pixel below a box hundreds of pixels tall.
        let page = Page::new(
            "<html><body>\
             <div class='wrap'><span class='cap'>あ い う え お か き く け こ</span></div>\
             <p id='after'>下の段落</p></body></html>",
            "body { margin: 0 } .wrap { width: 80px } .cap { display: inline-block } \
             p { margin: 0 }",
            800.0,
            600.0,
        );

        let cap = find_box(&page.layout_root, css::DisplayType::InlineBlock).unwrap();
        let after = page.arena.find_by_id("after").unwrap();
        let after_y = crate::layout::find_layout_rect_by_dom_id(&page.layout_root, after)
            .expect("the paragraph is laid out")
            .y;

        assert!(cap.height > 20.0, "the wrapped box is tall: {}", cap.height);
        assert!(
            after_y >= cap.y + cap.height - 1.0,
            "following content must start below the box: box bottom {}, paragraph y {}",
            cap.y + cap.height,
            after_y
        );
    }

    #[test]
    fn dir_rtl_starts_the_line_at_the_right_edge() {
        // `direction: rtl` makes `text-align: start` mean the right edge, so the
        // text is pushed over without the page naming an alignment at all.
        let page = Page::new(
            "<html><body><p dir='rtl'>שלום</p></body></html>",
            "body { margin: 0 } p { width: 400px; }",
            800.0,
            600.0,
        );
        let runs = crate::layout::collect_text_nodes(&page.layout_root);
        assert_eq!(runs.len(), 1);
        assert!(
            runs[0].x > 200.0,
            "right-to-left text should sit at the right of a 400px box, got x={}",
            runs[0].x
        );
    }

    #[test]
    fn the_dir_attribute_and_the_css_property_agree() {
        for source in [
            ("<p dir='rtl'>a</p>", "p { width: 400px }"),
            ("<p>a</p>", "p { width: 400px; direction: rtl }"),
        ] {
            let page = Page::new(
                &format!("<html><body>{}</body></html>", source.0),
                &format!("body {{ margin: 0 }} {}", source.1),
                800.0,
                600.0,
            );
            let p = page
                .arena
                .find_by_tag("p")
                .expect("the paragraph is in the DOM");
            assert_eq!(
                page.styles.get(&p).unwrap().direction,
                css::Direction::Rtl,
                "for {source:?}"
            );
        }
    }

    #[test]
    fn direction_inherits_to_descendants() {
        let page = Page::new(
            "<html dir='rtl'><body><div><span id='deep'>x</span></div></body></html>",
            "",
            800.0,
            600.0,
        );
        let deep = page.arena.find_by_id("deep").unwrap();
        assert_eq!(
            page.styles.get(&deep).unwrap().direction,
            css::Direction::Rtl
        );
    }

    #[test]
    fn text_align_moves_the_painted_text_not_just_child_boxes() {
        // The alignment shift used to be applied only where inline child
        // elements were positioned, so the text itself never moved.
        let (left_x, w) = aligned_text_x("left");
        assert!(
            left_x.abs() < 1.0,
            "left starts at the content edge: {left_x}"
        );

        let (right_x, _) = aligned_text_x("right");
        assert!(
            (right_x - (400.0 - w)).abs() < 1.0,
            "right should end at the content edge: x={right_x}, width={w}"
        );

        let (center_x, _) = aligned_text_x("center");
        assert!(
            (center_x - (400.0 - w) / 2.0).abs() < 1.0,
            "center should split the free space: x={center_x}, width={w}"
        );
    }

    /// A page whose inline script rewrites an element, built under `policy`.
    fn scripted_page(policy: &[&str]) -> Page {
        let html = "<html><body><div id='greeting'>before</div>\
                    <script>document.getElementById('greeting').textContent = 'after';</script>\
                    </body></html>";
        let policies: Vec<String> = policy.iter().map(|p| p.to_string()).collect();
        Page::new_with_csp(
            html,
            "",
            "",
            800.0,
            600.0,
            &crate::network::security::Csp::parse(&policies),
        )
    }

    fn greeting(page: &Page) -> String {
        let id = page.arena.find_by_id("greeting").unwrap();
        page.arena.get_text_content(id)
    }

    #[test]
    fn a_page_with_no_policy_runs_its_inline_scripts() {
        assert_eq!(greeting(&scripted_page(&[])), "after");
    }

    #[test]
    fn a_policy_without_unsafe_inline_stops_an_inline_script_running() {
        // Blocking inline script is the single most common thing a CSP is set
        // up to do, and this engine does run inline scripts — so the policy has
        // to be known before the document is built, not applied afterwards.
        assert_eq!(greeting(&scripted_page(&["script-src 'self'"])), "before");
        assert_eq!(greeting(&scripted_page(&["default-src 'none'"])), "before");
    }

    #[test]
    fn a_policy_that_permits_inline_script_lets_it_run() {
        assert_eq!(
            greeting(&scripted_page(&["script-src 'self' 'unsafe-inline'"])),
            "after"
        );
    }

    #[test]
    fn a_script_carrying_the_policys_nonce_runs_and_one_without_it_does_not() {
        // Nonce-based policies are what real sites use — Wikipedia among them —
        // so a page's own scripts have to survive one.
        let policy = crate::network::security::Csp::parse(&["script-src 'nonce-r4nd0m'".into()]);
        let with_nonce = "<html><body><div id='greeting'>before</div>\
             <script nonce='r4nd0m'>document.getElementById('greeting').textContent='after';</script>\
             </body></html>";
        let page = Page::new_with_csp(with_nonce, "", "", 800.0, 600.0, &policy);
        assert_eq!(greeting(&page), "after");

        let wrong_nonce = with_nonce.replace("r4nd0m'>", "guessed'>");
        let page = Page::new_with_csp(&wrong_nonce, "", "", 800.0, 600.0, &policy);
        assert_eq!(greeting(&page), "before");
    }

    /// Every text run of a page, in paint order.
    ///
    /// CJK is broken into one run per character by line breaking, so the runs
    /// are joined: what these tests are about is which text is on the page and
    /// in what order, not how it was split for measuring.
    fn texts(page: &Page) -> String {
        crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .map(|run| run.text)
            .collect::<Vec<_>>()
            .join("")
    }

    /// A page whose `p` has generated content on both sides.
    fn generated(css: &str) -> Page {
        Page::new(
            "<html><body><p data-label='ラベル'>本文</p></body></html>",
            &format!("body {{ margin: 0 }} p {{ margin: 0 }} {css}"),
            800.0,
            600.0,
        )
    }

    #[test]
    fn before_and_after_put_their_text_around_the_element() {
        let page = generated("p::before { content: '[' } p::after { content: ']' }");
        assert_eq!(texts(&page), "[本文]");
    }

    #[test]
    fn an_element_with_no_rule_generates_nothing() {
        let page = generated("");
        assert_eq!(texts(&page), "本文");
    }

    #[test]
    fn content_none_generates_no_box() {
        // `content` is what decides whether the box exists at all, so a rule
        // that styles a pseudo-element without content must not produce one.
        let page = generated("p::before { content: none; color: red }");
        assert_eq!(texts(&page), "本文");

        let page = generated("p::before { color: red }");
        assert_eq!(texts(&page), "本文");
    }

    #[test]
    fn attr_reads_the_attribute_off_the_originating_element() {
        let page = generated("p::before { content: attr(data-label) }");
        assert_eq!(texts(&page), "ラベル本文");
    }

    #[test]
    fn a_hex_escape_becomes_the_character_it_names() {
        // Icon fonts are addressed this way; printing the digits instead would
        // put "f101" on the page.
        let page = generated("p::before { content: '\\2192 ' }");
        assert!(texts(&page).starts_with('→'), "got {:?}", texts(&page));
    }

    #[test]
    fn a_generated_box_inherits_from_the_element_it_belongs_to() {
        let page = generated("p { font-size: 30px } p::before { content: 'x' }");
        let run = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .find(|r| r.text == "x")
            .expect("the generated box is laid out");
        assert_eq!(run.font_size, 30.0, "inherited from the p");
    }

    #[test]
    fn a_generated_box_can_be_styled_apart_from_its_element() {
        let page = generated("p { color: black } p::before { content: 'x'; color: red }");
        let run = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .find(|r| r.text == "x")
            .unwrap();
        assert_eq!(run.color, [255, 0, 0, 255]);
    }

    #[test]
    fn an_empty_content_string_still_generates_a_box_to_paint() {
        // The empty-string box is how pages draw a shape: no text, but a size
        // and a background.
        let page = generated(
            "p::before { content: ''; display: block; width: 40px; height: 10px; \
             background-color: blue }",
        );
        let painted = crate::layout::collect_decorations(&page.layout_root)
            .into_iter()
            .find(|d| d.background_color == Some([0, 0, 255, 255]))
            .expect("the generated box paints its background");
        assert_eq!((painted.width, painted.height), (40.0, 10.0));
    }

    #[test]
    fn generated_content_applies_to_every_element_a_selector_reaches() {
        let page = Page::new(
            "<html><body><ul><li>あ</li><li>い</li></ul></body></html>",
            "li::before { content: '・' }",
            800.0,
            600.0,
        );
        assert_eq!(texts(&page).matches('・').count(), 2);
    }

    #[test]
    fn a_structural_pseudo_class_still_narrows_which_elements_generate() {
        // `li:first-child::before` must not decorate every item.
        let page = Page::new(
            "<html><body><ul><li>あ</li><li>い</li></ul></body></html>",
            "li:first-child::before { content: '★' }",
            800.0,
            600.0,
        );
        assert_eq!(texts(&page).matches('★').count(), 1);
    }

    #[test]
    fn a_more_specific_rule_wins_for_a_generated_box_too() {
        let page = Page::new(
            "<html><body><p class='x'>本文</p></body></html>",
            "p::before { content: 'A' } p.x::before { content: 'B' }",
            800.0,
            600.0,
        );
        assert!(texts(&page).starts_with('B'), "got {:?}", texts(&page));
    }

    /// A page with one 100x50 box, styled by `css`.
    fn transformed(css: &str) -> Page {
        Page::new(
            "<html><body><div id='box'>text</div></body></html>",
            &format!(
                "body {{ margin: 0 }} \
                 #box {{ width: 100px; height: 50px; background-color: blue }} {css}"
            ),
            800.0,
            600.0,
        )
    }

    /// Where the blue box is actually painted, which is not where it was laid
    /// out once a transform is involved.
    fn painted_box(page: &Page) -> crate::layout::VisualDecoration {
        crate::layout::build_display_list(&page.layout_root)
            .into_iter()
            .find_map(|entry| match entry.item {
                crate::layout::PaintItem::Decoration(d)
                    if d.background_color == Some([0, 0, 255, 255]) =>
                {
                    Some(d)
                }
                _ => None,
            })
            .expect("the box paints a background")
    }

    #[test]
    fn an_elements_text_is_drawn_at_the_size_and_colour_the_element_says() {
        // A text node has no style of its own, and taking the initial values
        // for it meant every run came out 16px black: a heading was drawn at
        // body size while the heading box knew its own size perfectly well.
        let page = Page::new(
            "<html><body><h1>Title</h1><p id='p'>para</p></body></html>",
            "body { margin: 0 } #p { font-size: 30px; color: red }",
            800.0,
            600.0,
        );
        let runs = crate::layout::collect_text_nodes(&page.layout_root);

        let heading = runs.iter().find(|r| r.text == "Title").expect("h1 text");
        assert!(
            heading.font_size > 16.0,
            "the UA sheet makes an h1 2em, so its text is bigger than body text: {}",
            heading.font_size
        );

        let para = runs.iter().find(|r| r.text == "para").expect("p text");
        assert_eq!(para.font_size, 30.0);
        assert_eq!(para.color, [255, 0, 0, 255]);
    }

    #[test]
    fn a_translated_box_paints_where_it_was_moved_to() {
        let painted = painted_box(&transformed("#box { transform: translate(30px, 12px) }"));
        assert_eq!((painted.x, painted.y), (30.0, 12.0));
    }

    #[test]
    fn a_transform_does_not_move_the_box_in_the_flow() {
        // A transform is a painting effect: the space the box took is still
        // taken, and its neighbours do not move.
        let page = Page::new(
            "<html><body><div id='moved'></div><p id='after'>下</p></body></html>",
            "body { margin: 0 } p { margin: 0 } \
             #moved { width: 100px; height: 50px; transform: translate(0, 200px) }",
            800.0,
            600.0,
        );
        assert_eq!(
            rect_of(&page, "after").y,
            50.0,
            "the paragraph follows the box's laid-out position, not its painted one"
        );
    }

    #[test]
    fn a_scaled_box_grows_about_its_centre() {
        let painted = painted_box(&transformed("#box { transform: scale(2) }"));
        assert_eq!((painted.width, painted.height), (200.0, 100.0));
        assert_eq!(
            (painted.x, painted.y),
            (-50.0, -25.0),
            "growing about the centre pushes the corner out by half"
        );
    }

    #[test]
    fn the_text_inside_a_transformed_box_travels_with_it() {
        // The subtree moves as one; text left behind would sit outside the
        // background it belongs to.
        let page = transformed("#box { transform: translate(40px, 0) }");
        let run = crate::layout::collect_text_nodes(&page.layout_root)
            .into_iter()
            .find(|r| r.text == "text");
        let plain = run.expect("the text is laid out").x;

        let moved = crate::layout::build_display_list(&page.layout_root)
            .into_iter()
            .find_map(|entry| match entry.item {
                crate::layout::PaintItem::Text(t) if t.text == "text" => Some(t.x),
                _ => None,
            })
            .expect("the text is painted");
        assert_eq!(moved - plain, 40.0);
    }

    #[test]
    fn scaled_text_is_drawn_at_the_scaled_size() {
        let page = transformed("#box { font-size: 10px; transform: scale(3) }");
        let painted = crate::layout::build_display_list(&page.layout_root)
            .into_iter()
            .find_map(|entry| match entry.item {
                crate::layout::PaintItem::Text(t) if t.text == "text" => Some(t),
                _ => None,
            })
            .expect("the text is painted");
        assert_eq!(painted.font_size, 30.0);
    }

    #[test]
    fn a_rotation_paints_the_box_where_it_was_laid_out() {
        // Known limitation, pinned so it is a decision rather than a surprise:
        // the compositor cannot draw a turned rectangle, so the box is painted
        // untransformed instead of vanishing.
        let painted = painted_box(&transformed("#box { transform: rotate(30deg) }"));
        assert_eq!((painted.x, painted.y), (0.0, 0.0));
        assert_eq!((painted.width, painted.height), (100.0, 50.0));
    }

    #[test]
    fn an_untransformed_page_paints_exactly_as_before() {
        let page = transformed("");
        let painted = painted_box(&page);
        assert_eq!((painted.x, painted.y), (0.0, 0.0));
        assert_eq!((painted.width, painted.height), (100.0, 50.0));
    }

    /// A page with one image, whose decoded size is already known.
    fn page_with_decoded_image(markup: &str, css: &str, natural: (u32, u32)) -> Page {
        let mut page = Page::new(
            &format!("<html><body>{markup}</body></html>"),
            css,
            800.0,
            600.0,
        );
        page.image_cache.insert(
            "photo.png".to_string(),
            CachedImage {
                rgba: vec![0; (natural.0 * natural.1 * 4) as usize],
                width: natural.0,
                height: natural.1,
            },
        );
        page.recompute_with_hover(&[]);
        page
    }

    /// The rect of the one image in the page.
    fn image_rect(page: &Page) -> Rect {
        fn find(node: &crate::layout::LayoutNode) -> Option<Rect> {
            if node.image_src.is_some() {
                return Some(node.rect);
            }
            node.children
                .iter()
                .chain(node.absolute_children.iter())
                .find_map(find)
        }
        find(&page.layout_root).expect("the image is in the layout tree")
    }

    #[test]
    fn an_image_with_no_declared_size_takes_the_size_of_its_picture() {
        // Without this the box is empty: the image reserves no space, whatever
        // follows is placed on top of it, and the painter draws the picture at
        // its natural size over that content.
        let page = page_with_decoded_image("<img src='photo.png'>", "", (320, 240));
        let rect = image_rect(&page);
        assert_eq!((rect.width, rect.height), (320.0, 240.0));
    }

    #[test]
    fn a_declared_width_derives_the_height_from_the_aspect_ratio() {
        let page = page_with_decoded_image("<img src='photo.png' width='160'>", "", (320, 240));
        let rect = image_rect(&page);
        assert_eq!(rect.width, 160.0);
        assert_eq!(rect.height, 120.0, "half the width is half the height");
    }

    #[test]
    fn a_declared_height_derives_the_width() {
        let page = page_with_decoded_image("<img src='photo.png' height='120'>", "", (320, 240));
        let rect = image_rect(&page);
        assert_eq!(rect.width, 160.0);
        assert_eq!(rect.height, 120.0);
    }

    #[test]
    fn a_size_declared_in_both_directions_is_left_alone() {
        // The page asked for a distortion; that is the page's business.
        let page = page_with_decoded_image(
            "<img src='photo.png'>",
            "img { width: 100px; height: 300px }",
            (320, 240),
        );
        let rect = image_rect(&page);
        assert_eq!((rect.width, rect.height), (100.0, 300.0));
    }

    #[test]
    fn content_after_an_image_clears_the_space_it_takes() {
        // The symptom the sizing fixes: a paragraph after an unsized image was
        // laid out as though the image were not there.
        let mut page = Page::new(
            "<html><body><img src='photo.png'><p id='after'>下の段落</p></body></html>",
            "body { margin: 0 } p { margin: 0 }",
            800.0,
            600.0,
        );
        page.image_cache.insert(
            "photo.png".to_string(),
            CachedImage {
                rgba: vec![0; 200 * 150 * 4],
                width: 200,
                height: 150,
            },
        );
        page.recompute_with_hover(&[]);

        let image = image_rect(&page);
        let after = rect_of(&page, "after");
        assert!(image.height >= 150.0);
        assert!(
            after.y >= image.y + image.height - 1.0,
            "the paragraph should start below the image: image bottom {}, paragraph y {}",
            image.y + image.height,
            after.y
        );
    }

    #[test]
    fn an_image_that_has_not_arrived_yet_is_left_as_it_was() {
        // Nothing is known about its size, so nothing is invented for it: the
        // box keeps the empty-inline floor it had before, and the painter's own
        // fallback covers the gap until the picture arrives.
        let page = Page::new(
            "<html><body><img src='missing.png'></body></html>",
            "",
            800.0,
            600.0,
        );
        assert!(image_rect(&page).width < 4.0);
    }

    #[test]
    fn a_srcset_image_is_chosen_by_the_width_it_is_drawn_at() {
        let page = Page::new(
            "<html><body>\
             <img srcset='small.png 400w, large.png 1600w' width='1000'>\
             </body></html>",
            "",
            800.0,
            600.0,
        );
        fn find_src(node: &crate::layout::LayoutNode) -> Option<String> {
            if let Some(src) = &node.image_src {
                return Some(src.clone());
            }
            node.children
                .iter()
                .chain(node.absolute_children.iter())
                .find_map(find_src)
        }
        assert_eq!(
            find_src(&page.layout_root).as_deref(),
            Some("large.png"),
            "a 1000px slot needs more than a 400px source"
        );
    }

    #[test]
    fn zoom_scales_a_specified_width() {
        let mut page = Page::new(
            "<html><body><div id='box'></div></body></html>",
            "body { margin: 0 } #box { width: 100px; height: 40px }",
            800.0,
            600.0,
        );
        assert_eq!(rect_of(&page, "box").width, 100.0);
        assert_eq!(rect_of(&page, "box").height, 40.0);

        page.set_zoom(2.0);
        assert_eq!(rect_of(&page, "box").width, 200.0);
        assert_eq!(rect_of(&page, "box").height, 80.0);
    }

    #[test]
    fn a_declared_height_is_the_height_of_a_block_box() {
        // Block height came from content alone, so `height` did nothing at
        // all: an empty spacer collapsed to nothing.
        let page = Page::new(
            "<html><body><div id='spacer'></div></body></html>",
            "body { margin: 0 } #spacer { height: 40px }",
            800.0,
            600.0,
        );
        assert_eq!(rect_of(&page, "spacer").height, 40.0);
    }

    #[test]
    fn a_border_box_height_covers_its_own_padding() {
        let page = Page::new(
            "<html><body><div id='b'></div></body></html>",
            "body { margin: 0 } #b { box-sizing: border-box; height: 50px; padding: 10px }",
            800.0,
            600.0,
        );
        assert_eq!(rect_of(&page, "b").height, 50.0);
    }

    #[test]
    fn zoom_scales_text_that_nobody_sized() {
        // Text with no declared size inherits the initial 16px. If zoom only
        // touched declared lengths, a zoomed page would grow every box and
        // leave the text in it unchanged.
        let mut page = Page::new(
            "<html><body><p id='t'>text</p></body></html>",
            "",
            800.0,
            600.0,
        );
        let dom_id = page.arena.find_by_id("t").unwrap();
        assert_eq!(page.styles.get(&dom_id).unwrap().font_size, 16.0);

        page.set_zoom(1.5);
        let dom_id = page.arena.find_by_id("t").unwrap();
        assert_eq!(page.styles.get(&dom_id).unwrap().font_size, 24.0);
    }

    #[test]
    fn zoom_leaves_viewport_units_alone() {
        // `50vw` is half the window whatever the zoom: the window did not
        // change size, so scaling it too would zoom the page twice.
        for zoom in [1.0, 2.0] {
            let mut page = Page::new(
                "<html><body><div id='half'></div></body></html>",
                "body { margin: 0 } #half { width: 50vw; height: 10px }",
                800.0,
                600.0,
            );
            page.set_zoom(zoom);
            assert_eq!(
                rect_of(&page, "half").width,
                400.0,
                "at zoom {zoom} a vw length still measures against the window"
            );
        }
    }

    #[test]
    fn zoom_compounds_em_only_once() {
        // `em` resolves against a font size that zoom has already scaled, so
        // scaling it again would square the zoom on every nested element.
        let mut page = Page::new(
            "<html><body><div id='outer'><div id='inner'>x</div></div></body></html>",
            "body { margin: 0; font-size: 10px } #outer { font-size: 2em } \
             #inner { font-size: 2em }",
            800.0,
            600.0,
        );
        page.set_zoom(2.0);

        let inner = page.arena.find_by_id("inner").unwrap();
        // 10px base × zoom 2 = 20, then 2em twice = 80.
        assert_eq!(page.styles.get(&inner).unwrap().font_size, 80.0);
    }

    #[test]
    fn page_has_empty_image_cache() {
        let page = Page::new("<html><body></body></html>", "", 800.0, 600.0);
        assert!(page.image_cache.is_empty());
    }

    #[test]
    fn page_caches_images() {
        let mut page = Page::new("<html><body></body></html>", "", 800.0, 600.0);
        let dummy_rgba = vec![255u8, 0, 0, 255]; // 1x1 red pixel
        page.image_cache.insert(
            "test.png".to_string(),
            CachedImage {
                rgba: dummy_rgba,
                width: 1,
                height: 1,
            },
        );
        assert_eq!(page.image_cache.len(), 1);
    }

    // ------ a stylesheet switched on after it loaded ------

    /// The shape google.com uses: the account bar's styles are fetched under
    /// `media="print"` so they do not hold up the first paint, and the sheet's
    /// own `onload` switches it to `all`.
    fn deferred_sheet_page() -> Page {
        let html = r#"<html><head>
            <link id="ogb_ss" rel="stylesheet" href="/og.css" media="print">
            </head><body><div class="bar">ACCOUNT</div>
            <script>
              const linkEl = document.getElementById('ogb_ss');
              linkEl.onload = () => { linkEl.media = 'all' };
              linkEl.removeAttribute('id');
            </script></body></html>"#;
        let sources = vec![crate::network::StyleSheetSource {
            href: Some("https://example.com/og.css".into()),
            media: Some("print".into()),
            text: ".bar { display: block; height: 40px }".into(),
        }];
        let css = crate::network::merge_style_sources(&sources);
        let mut page = Page::new(html, &css, 800.0, 600.0);
        page.page_url = "https://example.com/".into();
        page.set_style_sources(sources);
        page
    }

    fn bar_height(page: &Page) -> Option<f32> {
        fn walk(node: &crate::layout::LayoutNode, out: &mut Option<f32>) {
            if node.explicit_height == Some(40.0) {
                *out = Some(node.rect.height);
            }
            for child in node.children.iter().chain(node.absolute_children.iter()) {
                walk(child, out);
            }
        }
        let mut out = None;
        walk(&page.layout_root, &mut out);
        out
    }

    #[test]
    fn a_print_sheet_switched_to_all_by_script_takes_effect() {
        let page = deferred_sheet_page();
        assert_eq!(
            page.arena
                .nodes
                .borrow()
                .iter()
                .find(|n| n.tag_name().map(|t| t.to_string()).as_deref() == Some("link"))
                .and_then(|n| n.get_attr("media")),
            Some("all"),
            "the sheet's onload ran and set media"
        );
        assert_eq!(
            bar_height(&page),
            Some(40.0),
            "and the rules inside it now reach the page"
        );
    }

    #[test]
    fn a_sheet_left_on_print_stays_off_the_screen() {
        // The same page without the script that switches it on.
        let html = r#"<html><head>
            <link rel="stylesheet" href="/og.css" media="print">
            </head><body><div class="bar">ACCOUNT</div></body></html>"#;
        let sources = vec![crate::network::StyleSheetSource {
            href: Some("https://example.com/og.css".into()),
            media: Some("print".into()),
            text: ".bar { display: block; height: 40px }".into(),
        }];
        let css = crate::network::merge_style_sources(&sources);
        let mut page = Page::new(html, &css, 800.0, 600.0);
        page.page_url = "https://example.com/".into();
        page.set_style_sources(sources);
        assert_eq!(
            bar_height(&page),
            None,
            "print styles do not reach the screen"
        );
    }

    #[test]
    fn an_element_reflects_its_media_attribute_both_ways() {
        let mut page = Page::new(
            r#"<html><body><link id="s" rel="stylesheet" href="/a.css" media="print"></body></html>"#,
            "",
            800.0,
            600.0,
        );
        page.eval_script(
            "globalThis.__read = document.getElementById('s').media;             document.getElementById('s').media = 'screen';",
        );
        assert_eq!(
            page.arena
                .nodes
                .borrow()
                .iter()
                .find(|n| n.get_attr("href").is_some())
                .and_then(|n| n.get_attr("media")),
            Some("screen"),
            "the setter writes the content attribute"
        );
    }
}
