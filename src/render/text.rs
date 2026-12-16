/// Text rendering using Parley for text layout and swash for glyph rasterization.
///
/// This module handles text measurement, glyph layout, and bitmap rasterization.
/// Full GPU rendering (glyph atlas, texture upload) is a follow-up task.
///
/// Current scope:
/// - Font database initialization (system fonts via Fontique)
/// - Text measurement (advance width, line height)
/// - Glyph layout via Parley
/// - Glyph data collection for rendering
/// - Bitmap rasterization via swash (accessed through parley's re-export)
///
/// TODO: Glyph atlas texture, wgpu text render pipeline, draw calls.
use parley::{
    Alignment, AlignmentOptions, FontContext, Layout, LayoutContext, PositionedLayoutItem,
};

/// Glyph information extracted from laid-out text for rendering.
#[derive(Clone, Debug)]
pub struct GlyphInfo {
    /// X position in layout space (pixels from left).
    pub x: f32,
    /// Y position in layout space (pixels from top).
    pub y: f32,
    /// Glyph advance width (for positioning next glyph).
    pub advance: f32,
    /// Font size in pixels.
    pub font_size: f32,
    /// RGBA color (0.0..=1.0).
    pub color: [f32; 4],
}

/// A rasterized glyph bitmap ready for upload to GPU texture.
#[derive(Clone)]
pub struct GlyphBitmap {
    /// X position on the atlas/output surface (pixels from left).
    pub x: u32,
    /// Y position on the atlas/output surface (pixels from top).
    pub y: u32,
    /// Bitmap width in pixels.
    pub width: u32,
    /// Bitmap height in pixels.
    pub height: u32,
    /// Pre-multiplied RGBA pixel data.
    pub rgba: Vec<u8>,
}

/// A single line of laid-out text and its position.
#[derive(Clone)]
pub struct TextRun {
    /// Text content.
    pub text: String,
    /// Position in layout space (top-left corner).
    pub x: f32,
    pub y: f32,
    /// Font size in pixels.
    pub font_size: f32,
    /// RGBA color (0.0..=1.0).
    pub color: [f32; 4],
    /// Family name.
    pub family: String,
    /// Computed advance width (for layout consumption).
    pub advance: f32,
    /// Line height (ascender + descender).
    pub line_height: f32,
}

/// A font downloaded for an `@font-face` rule.
#[derive(Clone)]
struct WebFont {
    /// The family name the CSS asked for, lowercased for matching.
    css_family: String,
    /// The decoded sfnt bytes, shared between the renderers that register them.
    data: std::sync::Arc<Vec<u8>>,
}

/// Web fonts declared by the current page.
///
/// Process-wide because a `TextRenderer` is built fresh for every measure and
/// every paint pass — a font registered into one renderer's collection would
/// otherwise be gone by the time the next one measures with it.
static WEB_FONTS: std::sync::Mutex<Vec<WebFont>> = std::sync::Mutex::new(Vec::new());

/// Make a downloaded font available to every renderer built from now on.
///
/// `css_family` is the name from the `@font-face` rule, which need not match
/// the family name inside the file; the mapping between them is resolved when
/// a renderer registers the font.
///
/// Several files may share one `css_family` — that is what `@font-face` rules
/// for the regular, bold and italic faces of a typeface look like. Every file
/// is kept: files whose internal family name matches are merged into one
/// family carrying all of them, and the shaper then picks among the faces by
/// weight and style. Keeping only the first file would leave bold text
/// synthesised from the regular face.
pub fn register_web_font(css_family: &str, sfnt: Vec<u8>) {
    let mut fonts = WEB_FONTS.lock().unwrap();
    let css_family = css_family.to_ascii_lowercase();
    fonts.push(WebFont {
        css_family,
        data: std::sync::Arc::new(sfnt),
    });
}

/// Drop the previous page's web fonts. Called when navigating.
pub fn clear_web_fonts() {
    WEB_FONTS.lock().unwrap().clear();
}

/// How many web fonts are currently registered.
pub fn web_font_count() -> usize {
    WEB_FONTS.lock().unwrap().len()
}

/// Text renderer using Parley for glyph layout and swash for rasterization.
pub struct TextRenderer {
    /// Font context for loading font faces (system fonts auto-discovered).
    font_ctx: FontContext,
    /// Layout context for caching/scratch space.
    layout_ctx: LayoutContext<()>,
    /// Maps a lowercased `@font-face` family to the family names the downloaded
    /// files actually registered themselves under. A CSS family can map to
    /// more than one internal name — when its faces declare different ones —
    /// listed here in registration order.
    web_font_aliases: rustc_hash::FxHashMap<String, Vec<String>>,
    /// System families that cover CJK, appended to the stack for runs that
    /// need them. See [`TextRenderer::resolve_stack`].
    cjk_fallback: Vec<String>,
    /// Ascent/descent/leading by family, then by font size in bits.
    ///
    /// Inline layout asks for these once per line box, and the answer for a
    /// given family and size never changes. Laying a probe string out each
    /// time cost about 10ms over ja.wikipedia.org's 500-odd lines. Nested so
    /// the outer lookup can borrow the family rather than build a key.
    line_metrics_cache: rustc_hash::FxHashMap<String, rustc_hash::FxHashMap<u64, (f32, f32, f32)>>,
}

/// Whether a character lives in one of the CJK blocks.
///
/// Used to decide when a font stack needs a CJK family appended. The
/// punctuation blocks matter most: those characters have Unicode script
/// `Common`, so they carry no fallback identity of their own.
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{2EFF}'   // CJK Radicals Supplement
        | '\u{3000}'..='\u{303F}' // CJK Symbols and Punctuation
        | '\u{3040}'..='\u{309F}' // Hiragana
        | '\u{30A0}'..='\u{30FF}' // Katakana
        | '\u{31F0}'..='\u{31FF}' // Katakana Phonetic Extensions
        | '\u{3200}'..='\u{32FF}' // Enclosed CJK Letters and Months
        | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
        | '\u{AC00}'..='\u{D7AF}' // Hangul Syllables
        | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
        | '\u{FF00}'..='\u{FFEF}' // Halfwidth and Fullwidth Forms
    )
}

/// How wide a laid-out run is, trailing whitespace included.
///
/// `Layout::max_content_width()` is the *max-content* width, which by
/// definition stops at the last non-space glyph: a run that is only a space
/// measures 0 through it. Inline layout puts real space between words with
/// that number, so a 0 there jams every word in a line together. The line's
/// own advance is the full pen movement and does include the space.
fn line_advance(layout: &Layout<()>) -> f32 {
    let advance = layout
        .lines()
        .map(|line| line.metrics().advance)
        .fold(0.0f32, f32::max);
    advance.max(layout.max_content_width())
}

impl TextRenderer {
    /// Create a new text renderer with system fonts loaded.
    ///
    /// Parley's `FontContext::new()` auto-discovers system fonts via Fontique.
    /// Any web fonts the page has downloaded are registered on top.
    pub fn new() -> Self {
        let mut renderer = Self {
            font_ctx: FontContext::new(),
            layout_ctx: LayoutContext::new(),
            web_font_aliases: rustc_hash::FxHashMap::default(),
            cjk_fallback: Vec::new(),
            line_metrics_cache: rustc_hash::FxHashMap::default(),
        };
        renderer.cjk_fallback = renderer.discover_cjk_fallback();
        renderer.install_web_fonts();
        renderer
    }

    /// Ask the system which families cover CJK.
    ///
    /// The shaper resolves fallback from a run's Unicode script, so a run of
    /// kanji finds a Japanese font on its own. CJK *punctuation* is script
    /// `Common`, which resolves to nothing in particular — the names found here
    /// are what [`TextRenderer::resolve_stack`] appends to give it somewhere to
    /// land.
    fn discover_cjk_fallback(&mut self) -> Vec<String> {
        use parley::fontique::{FallbackKey, Script};

        let mut names = Vec::new();
        // Hiragana first: on a system with both Japanese and Chinese fonts it
        // picks the Japanese one, which has the right punctuation shapes.
        for script in [Script(*b"Hira"), Script(*b"Hani")] {
            let ids: Vec<_> = self
                .font_ctx
                .collection
                .fallback_families(FallbackKey::new(script, None))
                .collect();
            for id in ids {
                if let Some(name) = self.font_ctx.collection.family_name(id) {
                    let name = name.to_string();
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
        names
    }

    /// Register the page's web fonts into this renderer's font collection.
    fn install_web_fonts(&mut self) {
        let fonts = WEB_FONTS.lock().unwrap().clone();
        for font in fonts {
            let registered = self
                .font_ctx
                .collection
                .register_fonts(font.data.as_ref().clone());
            // A font file names its own family, which is often — but not
            // always — what the @font-face rule called it. Record every name
            // the file registered itself under so the CSS name can be
            // rewritten to them at lookup time. Faces sharing an internal
            // name merge into one family carrying all of them; faces with
            // different internal names each become an entry the stack can
            // fall through to, in registration order.
            let mut names: Vec<String> = Vec::new();
            for (family_id, _) in &registered {
                if let Some(name) = self.font_ctx.collection.family_name(*family_id) {
                    let name = name.to_string();
                    if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                        names.push(name);
                    }
                }
            }
            if names.is_empty() {
                log::warn!("web font '{}' registered no families", font.css_family);
                continue;
            }
            // More than one @font-face rule can share a CSS family; merge
            // into whatever is already recorded for it.
            let entry = self
                .web_font_aliases
                .entry(font.css_family.clone())
                .or_default();
            for name in names {
                if !entry.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                    entry.push(name);
                }
            }
        }
        // A stack that fell through to a system face may now resolve to a
        // downloaded one with different metrics.
        self.line_metrics_cache.clear();
    }

    /// Prepare a font stack for one run of text.
    ///
    /// Two rewrites happen here:
    ///
    /// * an `@font-face` family becomes the name(s) the downloaded file(s)
    ///   actually registered themselves under, which need not be what the CSS
    ///   called them; a family whose faces declared different internal names
    ///   expands to all of them, in registration order, so the shaper can try
    ///   each;
    /// * a CJK family is appended when the run contains CJK characters.
    ///
    /// The second is not redundant with the shaper's own fallback. The shaper
    /// picks a fallback from the run's Unicode script and inherits `Common`
    /// characters from whatever preceded them *in the same call* — but line
    /// breaking hands us one CJK character at a time, so a run holding only
    /// `、` or `）` has nothing to inherit from and resolves to a Latin font
    /// that has no such glyph. Appending keeps Latin families ahead of the CJK
    /// one, so Latin text is unaffected; only characters the earlier families
    /// do not cover reach it.
    fn resolve_stack<'a>(&self, stack: &'a str, text: &str) -> std::borrow::Cow<'a, str> {
        let needs_cjk = !self.cjk_fallback.is_empty() && text.chars().any(is_cjk);
        if self.web_font_aliases.is_empty() && !needs_cjk {
            return std::borrow::Cow::Borrowed(stack);
        }

        let mut changed = needs_cjk;
        let mut families: Vec<String> = Vec::new();
        for entry in stack.split(',') {
            let name = entry.trim();
            match self.web_font_aliases.get(&name.to_ascii_lowercase()) {
                Some(aliases) => {
                    changed = true;
                    for alias in aliases {
                        if !families.iter().any(|f| f.eq_ignore_ascii_case(alias)) {
                            families.push(alias.clone());
                        }
                    }
                }
                None => families.push(name.to_string()),
            }
        }

        if needs_cjk {
            for name in &self.cjk_fallback {
                if !families.iter().any(|f| f.eq_ignore_ascii_case(name)) {
                    families.push(name.clone());
                }
            }
        }

        if changed {
            std::borrow::Cow::Owned(families.join(", "))
        } else {
            std::borrow::Cow::Borrowed(stack)
        }
    }

    /// Measure a string and return the total advance width and height.
    ///
    /// This is used by the layout engine to compute text box dimensions
    /// before rendering.
    pub fn measure(&mut self, text: &str, font_size: f32, family: &str) -> (f32, f32) {
        self.measure_styled(
            text,
            font_size,
            family,
            crate::css::TextStyleFlags::default(),
        )
    }

    /// Push the weight, slant and spacing properties shared by measuring and
    /// rasterizing, so both agree on how wide a run is.
    fn push_text_style(
        builder: &mut parley::RangedBuilder<'_, ()>,
        style: crate::css::TextStyleFlags,
    ) {
        if style.bold {
            builder.push_default(parley::StyleProperty::FontWeight(parley::FontWeight::BOLD));
        }
        if style.italic {
            builder.push_default(parley::StyleProperty::FontStyle(parley::FontStyle::Italic));
        }
        if style.letter_spacing != 0.0 {
            builder.push_default(parley::StyleProperty::LetterSpacing(style.letter_spacing));
        }
        if style.word_spacing != 0.0 {
            builder.push_default(parley::StyleProperty::WordSpacing(style.word_spacing));
        }
    }

    /// Measure a string with the bold/italic/spacing styling that will be used
    /// to draw it.
    ///
    /// Layout must measure with the same styling the rasterizer applies, or
    /// bold and letter-spaced text overflows the box it was measured into.
    pub fn measure_styled(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        style: crate::css::TextStyleFlags,
    ) -> (f32, f32) {
        let display_scale = 1.0;
        let family = self.resolve_stack(family, text);
        let mut builder = self
            .layout_ctx
            .ranged_builder(&mut self.font_ctx, text, display_scale);

        // Set default styles
        builder.push_default(parley::StyleProperty::FontSize(font_size));
        builder.push_default(parley::StyleProperty::FontStack(family.as_ref().into()));
        builder.push_default(parley::StyleProperty::LineHeight(1.2));
        Self::push_text_style(&mut builder, style);

        let mut layout: Layout<()> = builder.build(text);

        // Break lines at max width (no wrapping for measurement)
        layout.break_all_lines(None);
        layout.align(None, Alignment::Start, AlignmentOptions::default());

        // Parley still lays out one line for an empty string, and that line
        // carries an advance. Nothing was asked to be drawn, so nothing is wide.
        let width = if text.is_empty() {
            0.0
        } else {
            line_advance(&layout)
        };
        let height = layout.height();

        (width, height)
    }

    /// What the chosen font says about the space a line of it needs:
    /// `(ascent, descent, line_gap)` in pixels at `font_size`.
    ///
    /// Inline layout used `font_size * 0.8` for the ascent and `* 1.4` for the
    /// height, which is a guess that happens to suit a Latin face at a default
    /// size. A Japanese face is taller above the baseline and deeper below it,
    /// so text sat high in its line and descenders were clipped by whatever
    /// came after.
    ///
    /// Measured on a probe string carrying both an ascender and a descender,
    /// so the fallback chain resolves the same way it will when the real text
    /// is laid out.
    pub fn line_metrics(&mut self, font_size: f32, family: &str, sample: &str) -> (f32, f32, f32) {
        // Which face answers depends on the script: a stack of Latin families
        // has a CJK one appended for a Japanese run, and that face is taller
        // above the baseline and deeper below it. Probing with Latin letters
        // alone would take the metrics from a font the Japanese glyphs are not
        // drawn in. The Latin letters stay in the probe so a mixed line gets
        // the taller of the two, which is what it needs.
        let cjk = sample.chars().any(is_cjk);
        let probe = if cjk { "Hgp\u{65e5}" } else { "Hgp" };
        let size_key = ((font_size.to_bits() as u64) << 1) | cjk as u64;
        if let Some(hit) = self
            .line_metrics_cache
            .get(family)
            .and_then(|by_size| by_size.get(&size_key))
        {
            return *hit;
        }
        let key = family.to_string();
        let family = self.resolve_stack(family, probe);
        let mut builder = self
            .layout_ctx
            .ranged_builder(&mut self.font_ctx, probe, 1.0);
        builder.push_default(parley::StyleProperty::FontSize(font_size));
        builder.push_default(parley::StyleProperty::FontStack(family.as_ref().into()));
        // The gap the font asks for, not a multiplier of our own: `line-height`
        // is the page's business and is applied by the caller.
        builder.push_default(parley::StyleProperty::LineHeight(1.0));
        let mut layout: Layout<()> = builder.build(probe);
        layout.break_all_lines(None);

        let metrics = match layout.lines().next() {
            Some(line) => {
                let m = line.metrics();
                (m.ascent, m.descent, m.leading)
            }
            // No line means no font answered. Fall back to the old ratios
            // rather than to zero, which would collapse every line.
            None => (font_size * 0.8, font_size * 0.2, 0.0),
        };
        self.line_metrics_cache
            .entry(key)
            .or_default()
            .insert(size_key, metrics);
        metrics
    }

    /// Layout text runs and return the computed dimensions.
    ///
    /// Each run is laid out independently. The advance and line_height
    /// fields are populated with computed values.
    pub fn layout_runs(&mut self, runs: &[TextRun], _max_width: f32) -> Vec<TextRun> {
        let mut result = Vec::with_capacity(runs.len());

        for run in runs {
            let (advance, line_height) = self.measure(&run.text, run.font_size, &run.family);

            result.push(TextRun {
                advance,
                line_height,
                ..run.clone()
            });
        }

        result
    }

    /// Iterate over all glyph runs in a laid-out text.
    ///
    /// Returns (x, y, advance) for each glyph run line.
    /// Used for rendering preparation.
    pub fn layout_text_lines(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        max_width: f32,
    ) -> Vec<(f32, f32, f32)> {
        let display_scale = 1.0;
        let family = self.resolve_stack(family, text);
        let mut builder = self
            .layout_ctx
            .ranged_builder(&mut self.font_ctx, text, display_scale);

        builder.push_default(parley::StyleProperty::FontSize(font_size));
        builder.push_default(parley::StyleProperty::FontStack(family.as_ref().into()));
        builder.push_default(parley::StyleProperty::LineHeight(1.2));

        let mut layout: Layout<()> = builder.build(text);
        layout.break_all_lines(Some(max_width));
        layout.align(
            Some(max_width),
            Alignment::Start,
            AlignmentOptions::default(),
        );

        let mut lines = Vec::new();
        for line in layout.lines() {
            let metrics = line.metrics();
            for item in line.items() {
                match item {
                    PositionedLayoutItem::GlyphRun(glyph_run) => {
                        let advance = glyph_run.advance();
                        lines.push((glyph_run.offset(), metrics.offset, advance));
                    }
                    PositionedLayoutItem::InlineBox(_box) => {
                        // Skip inline boxes for now
                    }
                }
            }
        }

        lines
    }

    /// Collect glyph data from laid-out text for rendering.
    ///
    /// Uses Parley to shape and layout the text, then iterates over each
    /// glyph run to extract position, advance, font size, and color info.
    pub fn collect_glyph_data(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        x: f32,
        y: f32,
        max_width: f32,
        color: [f32; 4],
    ) -> Vec<GlyphInfo> {
        let display_scale = 1.0;
        let family = self.resolve_stack(family, text);
        let mut builder = self
            .layout_ctx
            .ranged_builder(&mut self.font_ctx, text, display_scale);

        builder.push_default(parley::StyleProperty::FontSize(font_size));
        builder.push_default(parley::StyleProperty::FontStack(family.as_ref().into()));
        builder.push_default(parley::StyleProperty::LineHeight(1.2));

        let mut layout: Layout<()> = builder.build(text);
        layout.break_all_lines(Some(max_width));
        layout.align(
            Some(max_width),
            Alignment::Start,
            AlignmentOptions::default(),
        );

        let mut glyphs = Vec::new();
        let mut cursor_x = x;
        let mut line_y = y;

        for line in layout.lines() {
            let metrics = line.metrics();
            let baseline = line_y + metrics.ascent;

            for item in line.items() {
                match item {
                    PositionedLayoutItem::GlyphRun(glyph_run) => {
                        let glyph_x = cursor_x + glyph_run.offset();

                        for g in glyph_run.glyphs() {
                            glyphs.push(GlyphInfo {
                                x: glyph_x + g.x,
                                y: baseline - metrics.ascent,
                                advance: g.advance,
                                font_size,
                                color,
                            });

                            let px_advance = g.advance * display_scale;
                            cursor_x += px_advance;
                        }
                    }
                    PositionedLayoutItem::InlineBox(_) => {
                        // Skip inline boxes for now
                    }
                }
            }

            line_y += metrics.descent + metrics.leading;
            cursor_x = x;
        }

        glyphs
    }

    /// Rasterize laid-out text into an RGBA bitmap buffer using swash.
    pub fn rasterize_to_bitmap(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        color: [f32; 4],
        origin_x: f32,
        origin_y: f32,
        max_width: f32,
        buffer: &mut [u8],
        width: u32,
        height: u32,
    ) {
        self.rasterize_to_bitmap_styled(
            text,
            font_size,
            family,
            color,
            origin_x,
            origin_y,
            max_width,
            crate::css::TextStyleFlags::default(),
            buffer,
            width,
            height,
        );
    }

    /// Rasterize laid-out text, applying the bold/italic/decoration flags.
    pub fn rasterize_to_bitmap_styled(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        color: [f32; 4],
        origin_x: f32,
        origin_y: f32,
        max_width: f32,
        style: crate::css::TextStyleFlags,
        buffer: &mut [u8],
        width: u32,
        height: u32,
    ) {
        if width == 0 || height == 0 || text.is_empty() {
            return;
        }

        let display_scale = 1.0;
        let family = self.resolve_stack(family, text);
        let mut builder = self
            .layout_ctx
            .ranged_builder(&mut self.font_ctx, text, display_scale);

        builder.push_default(parley::StyleProperty::FontSize(font_size));
        builder.push_default(parley::StyleProperty::FontStack(family.as_ref().into()));
        builder.push_default(parley::StyleProperty::LineHeight(1.2));
        Self::push_text_style(&mut builder, style);

        let mut layout: Layout<()> = builder.build(text);
        layout.break_all_lines(Some(max_width));
        layout.align(
            Some(max_width),
            Alignment::Start,
            AlignmentOptions::default(),
        );

        // swash ScaleContext manages LRU caches for glyph rasterization
        let mut scale_ctx = swash::scale::ScaleContext::new();
        let mut line_y = origin_y;

        for line in layout.lines() {
            let metrics = line.metrics();
            let baseline = line_y + metrics.ascent;
            let mut cursor_x = origin_x;
            let line_start_x = cursor_x;

            for item in line.items() {
                match item {
                    PositionedLayoutItem::GlyphRun(glyph_run) => {
                        // Get the Run from GlyphRun, then access the Font
                        let run = glyph_run.run();
                        let font = run.font();
                        let font_data = font.data.as_ref();

                        // Create a swash FontRef from parley's font data
                        // peniko::Font stores raw bytes in .data and face index in .index
                        let swash_font =
                            match swash::FontRef::from_index(font_data, font.index as usize) {
                                Some(f) => f,
                                None => {
                                    // Advance cursor past this run if we can't load the font
                                    cursor_x += glyph_run.advance() * display_scale;
                                    continue;
                                }
                            };

                        // Build a scaler for this font at the desired size
                        let ppem = (font_size * display_scale) as u32;
                        let mut scaler = scale_ctx.builder(swash_font).size(ppem as f32).build();

                        // Configure rasterization to produce an alpha mask
                        let sources = [swash::scale::Source::Outline];
                        let render = swash::scale::Render::new(&sources);

                        for g in glyph_run.glyphs() {
                            let px = ((cursor_x + g.x).round()).clamp(-10000.0, 10000.0) as i32;
                            let py = (baseline - g.y).clamp(-10000.0, 10000.0) as i32;

                            if let Some(image) = render.render(&mut scaler, g.id) {
                                let glyph_x = px.saturating_add(image.placement.left);
                                let glyph_y = py.saturating_sub(image.placement.top);
                                Self::draw_glyph_alpha(
                                    &image, glyph_x, glyph_y, color, buffer, width, height,
                                );
                            }

                            cursor_x += g.advance * display_scale;
                        }
                    }
                    PositionedLayoutItem::InlineBox(_) => {
                        // Skip inline boxes
                    }
                }
            }

            if style.has_decoration() {
                let line_w = (cursor_x - line_start_x).max(0.0);
                if line_w > 0.0 {
                    let u_color = [
                        (color[0] * 255.0) as u8,
                        (color[1] * 255.0) as u8,
                        (color[2] * 255.0) as u8,
                        (color[3] * 255.0) as u8,
                    ];
                    let thickness = (font_size / 14.0).max(1.0);
                    // Each decoration sits at a different height relative to the
                    // baseline: under it, through the middle of the x-height, and
                    // above the ascender.
                    let mut draw_at = |y: f32| {
                        crate::render::draw_underline(
                            buffer,
                            width,
                            height,
                            line_start_x,
                            y,
                            line_w,
                            thickness,
                            u_color,
                        );
                    };
                    if style.underline {
                        draw_at(baseline + 2.0);
                    }
                    if style.line_through {
                        draw_at(baseline - metrics.ascent * 0.32);
                    }
                    if style.overline {
                        draw_at(line_y);
                    }
                }
            }

            line_y += metrics.descent + metrics.leading;
        }
    }

    /// Draw a swash glyph alpha image into an RGBA buffer with color tinting.
    fn draw_glyph_alpha(
        image: &swash::scale::image::Image,
        glyph_x: i32,
        glyph_y: i32,
        color: [f32; 4],
        buffer: &mut [u8],
        buf_width: u32,
        buf_height: u32,
    ) {
        if image.data.is_empty() || buffer.is_empty() {
            return;
        }

        // Image placement contains the glyph bitmap dimensions and offset
        let width = image.placement.width;
        let height = image.placement.height;
        // swash Mask images are packed (1 byte per pixel), stride is exactly width.
        // If image.content is SubpixelMask, it would be 3 bytes per pixel, etc.
        // Assuming we are doing standard antialiasing (Mask), content size is width * height.
        let stride = width;

        if (stride * height) as usize > image.data.len() {
            return;
        }

        // Clamp glyph bounds to buffer bounds
        let start_x = glyph_x.max(0) as u32;
        let start_y = glyph_y.max(0) as u32;
        let end_x = (glyph_x + width as i32).min(buf_width as i32) as u32;
        let end_y = (glyph_y + height as i32).min(buf_height as i32) as u32;

        for gy in 0..height.min(end_y.saturating_sub(start_y)) {
            let src_row_start = (gy * stride) as usize;
            let buf_row_y = start_y + gy;

            for gx in 0..width.min(end_x.saturating_sub(start_x)) {
                let buf_x = start_x + gx;
                let buf_idx = (buf_row_y * buf_width * 4 + buf_x * 4) as usize;

                if buf_idx + 3 >= buffer.len() {
                    continue;
                }

                let alpha = image.data[src_row_start + gx as usize] as f32 / 255.0;
                let a = color[3] * alpha;

                // Alpha blend: src over dest
                buffer[buf_idx] = ((color[0] * a * 255.0)
                    + (buffer[buf_idx] as f32 / 255.0 * (1.0 - a)) * 255.0)
                    as u8;
                buffer[buf_idx + 1] = ((color[1] * a * 255.0)
                    + (buffer[buf_idx + 1] as f32 / 255.0 * (1.0 - a)) * 255.0)
                    as u8;
                buffer[buf_idx + 2] = ((color[2] * a * 255.0)
                    + (buffer[buf_idx + 2] as f32 / 255.0 * (1.0 - a)) * 255.0)
                    as u8;
                buffer[buf_idx + 3] =
                    (a * 255.0 + (buffer[buf_idx + 3] as f32 / 255.0 * (1.0 - a)) * 255.0) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises the tests that touch the process-wide `WEB_FONTS` list so
    /// their count assertions cannot race each other. No other test in the
    /// crate registers web fonts, so this lock is never contended outside
    /// this group.
    static WEB_FONT_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Build a minimal sfnt carrying only a `name` table with a single
    /// nameID 1 (family name) record — enough for fontique to register the
    /// file under `family_name`.
    ///
    /// fontique's scan reads the table directory and the name table only;
    /// with head/os2/post absent, weight, style and width fall back to their
    /// defaults. The record uses the Windows platform (3), English US
    /// (0x0409) and UTF-16BE strings: that is the record fontique's
    /// "English or first" ranking prefers, and read-fonts measures
    /// `string_offset` from the start of the string storage — which for one
    /// record sits right after it, hence offset 0.
    fn build_name_only_font(family_name: &str) -> Vec<u8> {
        let mut strings = Vec::new();
        for unit in family_name.encode_utf16() {
            strings.extend_from_slice(&unit.to_be_bytes());
        }

        // Name table, format 0: header, one 12-byte record, then the string.
        let mut name_table = Vec::with_capacity(18 + strings.len());
        name_table.extend_from_slice(&0u16.to_be_bytes()); // format
        name_table.extend_from_slice(&1u16.to_be_bytes()); // count
        name_table.extend_from_slice(&18u16.to_be_bytes()); // storage offset
        name_table.extend_from_slice(&3u16.to_be_bytes()); // platform: Windows
        name_table.extend_from_slice(&1u16.to_be_bytes()); // encoding: UTF-16BE
        name_table.extend_from_slice(&0x0409u16.to_be_bytes()); // language: en-US
        name_table.extend_from_slice(&1u16.to_be_bytes()); // nameID: family name
        name_table.extend_from_slice(&(strings.len() as u16).to_be_bytes());
        name_table.extend_from_slice(&0u16.to_be_bytes()); // offset into storage
        name_table.extend_from_slice(&strings);

        // sfnt wrapper: version 1.0, one table record, then the table itself.
        // The header is 12 bytes and each table record 16, so the table data
        // starts at 12 + 16 = 28.
        let mut font = Vec::with_capacity(28 + name_table.len());
        font.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        font.extend_from_slice(&1u16.to_be_bytes()); // numTables
        font.extend_from_slice(&16u16.to_be_bytes()); // searchRange
        font.extend_from_slice(&0u16.to_be_bytes()); // entrySelector
        font.extend_from_slice(&0u16.to_be_bytes()); // rangeShift
        font.extend_from_slice(b"name");
        font.extend_from_slice(&0u32.to_be_bytes()); // checkSum, not verified
        font.extend_from_slice(&28u32.to_be_bytes()); // offset
        font.extend_from_slice(&(name_table.len() as u32).to_be_bytes());
        font.extend_from_slice(&name_table);

        font
    }

    #[test]
    fn text_renderer_new() {
        let _renderer = TextRenderer::new();
        // Just verify it creates without panic
        assert!(true);
    }

    #[test]
    fn a_lone_space_has_a_width() {
        let mut renderer = TextRenderer::new();
        let (space, _) = renderer.measure(" ", 16.0, "sans-serif");
        assert!(
            space > 0.0,
            "a space measured on its own is what inline layout puts between              two words; 0 jams them together"
        );
    }

    #[test]
    fn a_space_measured_alone_agrees_with_one_measured_in_context() {
        let mut renderer = TextRenderer::new();
        let (space, _) = renderer.measure(" ", 16.0, "sans-serif");
        let (a, _) = renderer.measure("a", 16.0, "sans-serif");
        let (b, _) = renderer.measure("b", 16.0, "sans-serif");
        let (a_b, _) = renderer.measure("a b", 16.0, "sans-serif");
        assert!(
            (a + space + b - a_b).abs() < 0.5,
            "'a' + ' ' + 'b' = {} but 'a b' = {a_b}",
            a + space + b
        );
    }

    #[test]
    fn a_stack_is_untouched_when_no_web_fonts_are_registered() {
        let renderer = TextRenderer::new();
        let stack = "Inter, Helvetica, sans-serif";
        assert!(
            matches!(renderer.resolve_stack(stack, "latin text"), std::borrow::Cow::Borrowed(s) if s == stack),
            "the common case must not allocate"
        );
    }

    #[test]
    fn cjk_punctuation_gets_a_cjk_family_appended() {
        // A run holding only `、` has no preceding character for the shaper to
        // inherit a script from, so without this it resolves to a Latin font
        // and renders as .notdef — the tofu boxes seen on Japanese pages.
        let renderer = TextRenderer::new();
        if renderer.cjk_fallback.is_empty() {
            return; // no CJK fonts installed; nothing to assert
        }

        let stack = "Segoe UI, Arial, sans-serif";
        let resolved = renderer.resolve_stack(stack, "、");
        assert!(
            resolved.starts_with(stack),
            "the authored families stay in front: {resolved}"
        );
        assert!(
            resolved.contains(&renderer.cjk_fallback[0]),
            "a CJK family is appended: {resolved}"
        );

        assert_eq!(
            renderer.resolve_stack(stack, "plain latin"),
            stack,
            "Latin-only runs are left alone"
        );
    }

    #[test]
    fn a_web_font_family_is_rewritten_to_the_name_the_file_registered() {
        // The @font-face name and the family inside the file often differ; the
        // stack has to be rewritten or the lookup finds nothing.
        let mut renderer = TextRenderer::new();
        renderer.web_font_aliases.insert(
            "myicons".to_string(),
            vec!["Font Awesome 6 Free".to_string()],
        );

        assert_eq!(
            renderer.resolve_stack("MyIcons, sans-serif", "icons"),
            "Font Awesome 6 Free, sans-serif"
        );
        assert_eq!(
            renderer.resolve_stack("Helvetica, serif", "text"),
            "Helvetica, serif",
            "families that are not web fonts are left alone"
        );
    }

    #[test]
    fn every_face_declared_under_one_css_family_is_kept() {
        let _guard = WEB_FONT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // Bold and italic @font-face rules share the CSS family of the
        // regular one; dropping all but the first file would leave the
        // shaper synthesising the other faces from the regular one.
        let before = web_font_count();
        register_web_font(
            "aruto fixture face family",
            build_name_only_font("Aruto Fixture Face Regular"),
        );
        register_web_font(
            "ARUTO Fixture Face Family",
            build_name_only_font("Aruto Fixture Face Bold"),
        );
        register_web_font(
            "aruto fixture face family",
            build_name_only_font("Aruto Fixture Face Italic"),
        );
        assert_eq!(
            web_font_count() - before,
            3,
            "every @font-face file is kept, whatever its css family casing"
        );

        let renderer = TextRenderer::new();
        let aliases = renderer
            .web_font_aliases
            .get("aruto fixture face family")
            .expect("the css family is recorded");
        assert_eq!(
            aliases,
            &vec![
                "Aruto Fixture Face Regular".to_string(),
                "Aruto Fixture Face Bold".to_string(),
                "Aruto Fixture Face Italic".to_string(),
            ],
            "all internal names are recorded, in registration order"
        );
    }

    #[test]
    fn faces_sharing_an_internal_name_merge_into_one_family() {
        let _guard = WEB_FONT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let before = web_font_count();
        register_web_font(
            "aruto fixture merge family",
            build_name_only_font("Aruto Fixture Merge Face"),
        );
        register_web_font(
            "aruto fixture merge family",
            build_name_only_font("Aruto Fixture Merge Face"),
        );
        assert_eq!(web_font_count() - before, 2);

        let mut renderer = TextRenderer::new();
        // fontique merges files whose internal family name matches into one
        // family carrying every face, so the shaper can pick by weight and
        // style instead of synthesising them.
        let family = renderer
            .font_ctx
            .collection
            .family_by_name("Aruto Fixture Merge Face")
            .expect("the merged family is registered");
        assert_eq!(
            family.fonts().len(),
            2,
            "both faces are in the one family, not two families of one"
        );

        // The css family still expands to a single internal name: the
        // duplicate registration must not duplicate the alias.
        assert_eq!(
            renderer
                .web_font_aliases
                .get("aruto fixture merge family")
                .expect("the css family is recorded"),
            &vec!["Aruto Fixture Merge Face".to_string()],
            "duplicate internal names are deduplicated"
        );
    }

    #[test]
    fn a_css_family_expands_to_every_internal_name_its_faces_declared() {
        let _guard = WEB_FONT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        register_web_font(
            "aruto fixture expand family",
            build_name_only_font("Aruto Fixture Expand Alpha"),
        );
        register_web_font(
            "aruto fixture expand family",
            build_name_only_font("Aruto Fixture Expand Beta"),
        );

        let renderer = TextRenderer::new();
        // Faces that declare different internal names become separate
        // families; the css name must expand to all of them, in registration
        // order, so the shaper can try each until one fully covers the run.
        assert_eq!(
            renderer.resolve_stack("Aruto Fixture Expand Family, sans-serif", "text"),
            "Aruto Fixture Expand Alpha, Aruto Fixture Expand Beta, sans-serif"
        );
    }

    #[test]
    fn measure_ascii_text() {
        let mut renderer = TextRenderer::new();
        let (advance, height) = renderer.measure("Hello", 16.0, "sans-serif");
        assert!(advance > 0.0, "ASCII text should have positive advance");
        assert!(height > 0.0, "Text should have positive height");
    }

    #[test]
    fn measure_empty_text() {
        let mut renderer = TextRenderer::new();
        let (advance, height) = renderer.measure("", 16.0, "sans-serif");
        assert_eq!(advance, 0.0, "Empty text has zero advance");
        // Empty text may have zero or minimal height
        assert!(height >= 0.0);
    }

    #[test]
    fn layout_single_run() {
        let mut renderer = TextRenderer::new();
        let runs = vec![TextRun {
            text: "Test".to_string(),
            x: 0.0,
            y: 0.0,
            font_size: 14.0,
            color: [0.0, 0.0, 0.0, 1.0],
            family: "sans-serif".to_string(),
            advance: 0.0,
            line_height: 0.0,
        }];
        let laid_out = renderer.layout_runs(&runs, 800.0);
        assert_eq!(laid_out.len(), 1);
        assert!(laid_out[0].advance > 0.0);
    }

    #[test]
    fn layout_text_lines_basic() {
        let mut renderer = TextRenderer::new();
        let lines = renderer.layout_text_lines("Hello World", 16.0, "sans-serif", 800.0);
        assert!(!lines.is_empty(), "Should have at least one line");
    }

    #[test]
    fn collect_glyph_data_basic() {
        let mut renderer = TextRenderer::new();
        let glyphs = renderer.collect_glyph_data(
            "Hi",
            16.0,
            "sans-serif",
            10.0,
            20.0,
            800.0,
            [0.0, 0.0, 0.0, 1.0],
        );
        assert!(!glyphs.is_empty(), "Should collect glyph data for text");
        // Each glyph should have valid position and advance
        for g in &glyphs {
            assert!(g.x >= 0.0);
            assert!(g.y >= 0.0);
            assert!(g.advance > 0.0, "Glyph advance should be positive");
        }
    }

    #[test]
    fn glyph_info_fields() {
        let glyph = GlyphInfo {
            x: 10.0,
            y: 20.0,
            advance: 8.5,
            font_size: 16.0,
            color: [1.0, 0.0, 0.0, 1.0],
        };
        assert_eq!(glyph.x, 10.0);
        assert_eq!(glyph.advance, 8.5);
        assert_eq!(glyph.color[0], 1.0);
    }

    #[test]
    fn rasterize_to_bitmap_empty() {
        let mut renderer = TextRenderer::new();
        let mut buffer = vec![255u8; 100 * 100 * 4];
        // Empty text should not crash
        renderer.rasterize_to_bitmap(
            "",
            16.0,
            "sans-serif",
            [0.0, 0.0, 0.0, 1.0],
            0.0,
            0.0,
            800.0,
            &mut buffer,
            100,
            100,
        );
    }

    #[test]
    fn rasterize_to_bitmap_zero_size() {
        let mut renderer = TextRenderer::new();
        // Zero-sized buffer should not crash
        renderer.rasterize_to_bitmap(
            "Hello",
            16.0,
            "sans-serif",
            [0.0, 0.0, 0.0, 1.0],
            0.0,
            0.0,
            800.0,
            &mut [],
            0,
            0,
        );
    }

    #[test]
    fn rasterize_to_bitmap_with_text() {
        let mut renderer = TextRenderer::new();
        let size = 200 * 200 * 4;
        let mut buffer = vec![255u8; size];
        // Render black text into white background
        renderer.rasterize_to_bitmap(
            "AB",
            16.0,
            "sans-serif",
            [0.0, 0.0, 0.0, 1.0],
            50.0,
            50.0,
            400.0,
            &mut buffer,
            200,
            200,
        );
        // Should not panic; hard to check pixel values without font guarantees
    }
}
