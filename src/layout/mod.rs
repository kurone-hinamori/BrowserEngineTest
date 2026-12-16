/// Layout engine module.
///
/// Responsible for:
/// - Box model computation (content, padding, border, margin)
/// - Flexbox layout
/// - Inline text layout
/// - Render tree construction
use crate::css::{
    AlignContent, AlignItems, BoxSizing, ClearType, ComputedValues, DisplayType, FlexBasis,
    FlexDirection, FlexWrap, FloatType, GridTrack, JustifyContent, Overflow, PositionType,
};
use rustc_hash::FxHashMap;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// This rect moved into viewport coordinates: layout rects are in
    /// document coordinates, and subtracting the scroll offset puts the
    /// top-left of the viewport at (0, 0), the way `getBoundingClientRect()`
    /// reports.
    pub fn to_viewport(&self, scroll_x: f32, scroll_y: f32) -> Self {
        Self::new(self.x - scroll_x, self.y - scroll_y, self.width, self.height)
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    /// Returns the right edge of the rectangle.
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    /// Returns the bottom edge of the rectangle.
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// Returns the union rectangle that contains both self and other.
    pub fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::new(x, y, right - x, bottom - y)
    }

    /// Returns the intersection rectangle, or None if they don't overlap.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right > x && bottom > y {
            Some(Rect::new(x, y, right - x, bottom - y))
        } else {
            None
        }
    }

    pub fn area(&self) -> f32 {
        self.width * self.height
    }
}

/// Inline box types within a line (inline formatting context).
#[derive(Debug, Clone)]
pub enum InlineBox {
    Text {
        text: String,
        width: f32, // measured width of this run
        color: Option<[u8; 4]>,
        font_size: f32,
        /// The run's `font-family` fallback chain, in CSS list form.
        font_family: String,
        dom_node_id: Option<u32>,
        interaction_type: InteractionType,
        text_style: crate::css::TextStyleFlags,
    },
    Element {
        child_index: usize, // index into parent's children vec for the LayoutNode
        width: f32,
        height: f32,
        baseline_offset: f32, // distance from bottom of element to baseline
        dom_node_id: Option<u32>,
        interaction_type: InteractionType,
    },
    Whitespace {
        collapsible: bool,
        width: f32,
    },
    LineBreak,
}

impl InlineBox {
    #[cfg(test)]
    pub fn test_text(text: impl Into<String>, font_size: f32) -> Self {
        Self::Text {
            text: text.into(),
            width: 0.0,
            color: None,
            font_size,
            font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
            dom_node_id: None,
            interaction_type: InteractionType::None,
            text_style: crate::css::TextStyleFlags::default(),
        }
    }

    #[cfg(test)]
    pub fn test_element(child_index: usize, width: f32, height: f32) -> Self {
        Self::Element {
            child_index,
            width,
            height,
            baseline_offset: 0.0,
            dom_node_id: None,
            interaction_type: InteractionType::None,
        }
    }
}

/// A line box contains inline boxes and records its metrics.
#[derive(Debug, Clone)]
pub struct LineBox {
    /// Top position of this line (relative to block container, or global y).
    pub y: f32,
    /// X position of this line (affected by floats).
    pub x: f32,
    /// Baseline position for alignment.
    pub baseline_y: f32,
    /// Total line height (max ascender + max descender in line).
    pub height: f32,
    pub boxes: Vec<InlineBox>,
}

impl LineBox {
    /// How far this line runs from its own left edge.
    ///
    /// A line has no stored width — it is the sum of what was placed on it,
    /// which is what tells the page how far right its content reaches.
    pub fn width(&self) -> f32 {
        self.boxes
            .iter()
            .map(|b| match b {
                InlineBox::Text { width, .. }
                | InlineBox::Element { width, .. }
                | InlineBox::Whitespace { width, .. } => *width,
                InlineBox::LineBreak => 0.0,
            })
            .sum()
    }
}

/// Kinds of interactive elements that change the mouse cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionType {
    /// No interaction (default).
    None,
    /// A hyperlink (<a> tag) — shows pointer cursor.
    Link,
    /// An input element (<input>, <textarea>, <button>) — shows I-beam cursor.
    Input,
    /// A `<select>` — keeps the arrow cursor, and opens a list when clicked.
    Select,
}

/// A node in the layout tree.
#[derive(Debug, Clone)]
pub struct LayoutNode {
    pub rect: Rect,
    pub display: DisplayType,
    /// Padding: [top, right, bottom, left]
    pub padding: [f32; 4],
    /// Margin: [top, right, bottom, left]
    pub margin: [f32; 4],
    /// Margin auto flags: [top, right, bottom, left]
    pub margin_auto: [bool; 4],
    /// Border: [top, right, bottom, left]
    pub border: [f32; 4],
    pub children: Vec<LayoutNode>,
    /// Text content for leaf nodes (inline text runs).
    pub text: Option<String>,
    /// Background color as RGBA (None = transparent/no background).
    pub background_color: Option<[u8; 4]>,
    /// `background-image` URL, still relative to the document base.
    pub background_image: Option<String>,
    pub background_size: crate::css::BackgroundSize,
    pub background_position: crate::css::BackgroundPosition,
    pub background_repeat: crate::css::BackgroundRepeat,
    /// `mask-image` URL, and how it is sized and placed over the box. Where
    /// this is set, the box's colour is painted through the picture's alpha
    /// rather than across the whole box.
    pub mask_image: Option<String>,
    pub mask_size: crate::css::BackgroundSize,
    pub mask_position: crate::css::BackgroundPosition,
    pub mask_repeat: crate::css::BackgroundRepeat,
    /// Foreground text color as RGBA (None = not explicitly set, defaults to black).
    pub color: Option<[u8; 4]>,
    /// Flex container properties
    pub flex_direction: FlexDirection,
    pub flex_wrap: FlexWrap,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    pub align_content: AlignContent,
    /// Gap between flex lines (row_gap = space between rows, column_gap = space between columns)
    pub row_gap: f32,
    pub column_gap: f32,
    /// Flex item properties
    pub flex_grow: f32,
    pub flex_shrink: f32,
    /// Flex basis
    pub flex_basis: FlexBasis,
    /// Box sizing model
    pub box_sizing: BoxSizing,
    /// Explicit width/height from CSS (for border-box support)
    pub explicit_width: Option<f32>,
    pub explicit_height: Option<f32>,
    /// Min/max width constraints
    pub min_width: Option<f32>,
    pub max_width: Option<f32>,
    /// The container's `line-height`, as a multiple of its font size.
    ///
    /// A line box is this tall whatever the glyphs in it measure — that is what
    /// the property is for. Inline layout used a fixed 1.4 and never read the
    /// page's value at all, so ja.wikipedia.org's `line-height: 1.6` body text
    /// came out a tenth too tight.
    pub line_height: f32,
    /// Min/max height constraints, applied by [`clamp_height`] wherever a
    /// box's height has just been settled.
    pub min_height: Option<f32>,
    pub max_height: Option<f32>,
    /// `width`, `min-width` and `max-width` given as a fraction of the
    /// containing block, resolved once its width is known. See
    /// [`resolve_percentage_widths`].
    /// Padding declared as a percentage; see `ComputedValues::padding_percent`.
    pub padding_percent: [Option<f32>; 4],
    pub width_percent: Option<f32>,
    pub min_width_percent: Option<f32>,
    pub max_width_percent: Option<f32>,
    /// `height`, `min-height` and `max-height` given the same way, resolved by
    /// [`resolve_percentage_heights`] against a containing block whose own
    /// height is already settled.
    pub height_percent: Option<f32>,
    pub min_height_percent: Option<f32>,
    pub max_height_percent: Option<f32>,
    /// `width` asked for as `min-content` / `max-content` / `fit-content`.
    /// Resolved into `explicit_width` by [`resolve_intrinsic_widths`], which
    /// runs where the box's children are already built.
    pub width_intrinsic: Option<crate::css::IntrinsicSize>,
    /// URL of an image source for <img> tags (None = not an image).
    pub image_src: Option<String>,
    /// `loading="lazy"` — the picture is not worth fetching until the reader
    /// scrolls near it.
    pub lazy_image: bool,
    /// The kind of media element this box is, if it is one. A media element
    /// paints its own chrome rather than any content it contains.
    pub media: Option<MediaKind>,
    /// Whether the media element asked for playback controls.
    pub media_controls: bool,
    /// The document this box embeds, still relative to the parent's base URL.
    /// An `<iframe>` — or an `<object>`/`<embed>` naming a document — is a
    /// browsing context of its own, painted inside this box.
    pub frame_src: Option<String>,
    /// Whether this box is a `<canvas>`. Its picture is not in the document —
    /// it is whatever script has drawn — so the painter fetches it from the
    /// page's canvas store rather than from the image cache.
    pub is_canvas: bool,
    /// Line boxes for block containers with inline children (None = no inline layout computed yet).
    pub line_boxes: Option<Vec<LineBox>>,
    /// Overflow behavior for clipping/scrolling.
    pub overflow: Overflow,
    /// Positioning type (static, relative, absolute).
    pub position: PositionType,
    /// Offset values: [top, right, bottom, left]
    pub offsets: [Option<f32>; 4],
    /// The same four, given as a fraction of the containing block and resolved
    /// once there is one to measure against. See [`ComputedValues::offset_percent`].
    pub offset_percents: [Option<f32>; 4],
    /// Absolutely positioned children extracted from the normal flow.
    pub absolute_children: Vec<LayoutNode>,
    /// Computed font size in pixels (copied from CSS ComputedValues).
    pub font_size: f32,
    /// Computed font family (copied from CSS ComputedValues).
    pub font_family: String,
    /// Grid container properties
    pub grid_columns: Vec<GridTrack>,
    pub grid_rows: Vec<GridTrack>,
    /// The named areas a grid container lays out, row by row.
    pub grid_areas: Vec<Vec<String>>,
    /// The area this item asked for by name, from `grid-area`.
    pub grid_area: Option<String>,
    pub grid_column_gap: f32,
    pub grid_row_gap: f32,
    /// CSS order property (for flex/grid item ordering)
    pub order: i32,
    /// Interaction type for cursor changes (link, input, etc.).
    pub interaction_type: InteractionType,
    /// Reference back to the DOM node ID (set only for element nodes, not text/image leaves).
    pub dom_node_id: Option<u32>,
    /// Alignment of individual item on cross-axis
    pub align_self: Option<crate::css::AlignSelf>,
    /// CSS float property (left, right, none)
    pub float: FloatType,
    /// CSS clear property (left, right, both, none)
    pub clear: ClearType,
    /// Resolved border colour per side: [top, right, bottom, left].
    pub border_color: [[u8; 4]; 4],
    /// Border style per side: [top, right, bottom, left].
    pub border_style: [crate::css::BorderStyle; 4],
    /// Border radius in pixels
    pub border_radius: f32,
    /// Typography properties
    pub text_style: crate::css::TextStyleFlags,
    pub text_align: crate::css::TextAlign,
    /// `direction` — the inline base direction of this box.
    pub direction: crate::css::Direction,
    /// `visibility` — hidden nodes still lay out, they are just not painted.
    pub visibility: crate::css::Visibility,
    /// `cursor` — `Auto` defers to `interaction_type`.
    pub cursor: crate::css::Cursor,
    /// `z-index`; `None` is `auto`, which sorts as 0 alongside its siblings.
    pub z_index: Option<i32>,
    /// `transform` — applied when the box is painted, not when it is laid out.
    pub transform: crate::css::Transform,
    /// `transform-origin` — the point the transform happens about.
    pub transform_origin: crate::css::TransformOrigin,
    /// `filter` — paint-time effects applied to this box and its descendants
    /// as one picture.
    pub filter: crate::css::Filter,
    pub is_line_break: bool,
    /// Whether this box is a list item whose marker sits beside it rather than
    /// in its text, and so needs its first line pulled left over the marker.
    /// See [`place_list_markers`].
    pub outside_marker: bool,
    /// What the first list item inside this box is numbered — `<ol start>`.
    /// Ordinary boxes carry 1, which is what an unnumbered list would count
    /// from anyway.
    pub list_start: i32,
    /// The on/off state of this box, when it is a checkbox or a radio button.
    /// `None` for everything else.
    pub toggle: Option<ToggleState>,
    /// Whether this box draws its own content instead of flowing it.
    ///
    /// A form control's value belongs inside the control. Left to the ordinary
    /// inline path, the text on a `<input>` joined the line of the block around
    /// it — so a search field's placeholder was laid out across its neighbours
    /// and the field itself came out a few pixels wide.
    pub replaced: bool,
    /// Where an inline box actually sits, in the lines of the block that
    /// contains it.
    ///
    /// An inline box has no box of its own — its text is laid out in its
    /// container's lines and its own rect stays empty — so a background or a
    /// border on it has nothing to be painted into. These are the rectangles
    /// to paint it in: one per line it appears on, because a phrase broken
    /// across two lines is two marks rather than one block covering everything
    /// between them. Empty for every box that has a rect of its own.
    pub inline_fragments: Vec<Rect>,
}

impl LayoutNode {
    pub fn new(rect: Rect) -> Self {
        Self {
            rect,
            display: DisplayType::Block,
            padding: [0.0; 4],
            margin: [0.0; 4],
            margin_auto: [false; 4],
            border: [0.0; 4],
            children: Vec::new(),
            text: None,
            background_color: None,
            background_image: None,
            background_size: crate::css::BackgroundSize::Auto,
            background_position: crate::css::BackgroundPosition::default(),
            background_repeat: crate::css::BackgroundRepeat::Repeat,
            mask_image: None,
            mask_size: crate::css::BackgroundSize::Auto,
            mask_position: crate::css::BackgroundPosition::default(),
            mask_repeat: crate::css::BackgroundRepeat::Repeat,
            color: None,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            align_content: AlignContent::Normal,
            row_gap: 0.0,
            column_gap: 0.0,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: FlexBasis::Auto,
            box_sizing: BoxSizing::ContentBox,
            explicit_width: None,
            padding_percent: [None; 4],
            width_percent: None,
            min_width_percent: None,
            max_width_percent: None,
            height_percent: None,
            min_height_percent: None,
            max_height_percent: None,
            width_intrinsic: None,
            line_height: crate::css::DEFAULT_LINE_HEIGHT,
            min_height: None,
            max_height: None,
            explicit_height: None,
            min_width: None,
            max_width: None,
            image_src: None,
            lazy_image: false,
            media: None,
            media_controls: false,
            is_canvas: false,
            frame_src: None,
            line_boxes: None,
            overflow: Overflow::Visible,
            position: PositionType::Static,
            transform: crate::css::Transform::default(),
            transform_origin: crate::css::TransformOrigin::default(),
            filter: crate::css::Filter::default(),
            offsets: [None, None, None, None],
            offset_percents: [None; 4],
            absolute_children: Vec::new(),
            font_size: 16.0,
            font_family: String::new(),
            grid_columns: Vec::new(),
            grid_rows: Vec::new(),
            grid_areas: Vec::new(),
            grid_area: None,
            grid_column_gap: 0.0,
            grid_row_gap: 0.0,
            order: 0,
            interaction_type: InteractionType::None,
            dom_node_id: None,
            align_self: None,
            float: FloatType::None,
            clear: ClearType::None,
            border_color: [[0, 0, 0, 255]; 4],
            border_style: [crate::css::BorderStyle::None; 4],
            border_radius: 0.0,
            text_style: crate::css::TextStyleFlags::default(),
            text_align: crate::css::TextAlign::Start,
            direction: crate::css::Direction::Ltr,
            visibility: crate::css::Visibility::Visible,
            cursor: crate::css::Cursor::Auto,
            z_index: None,
            is_line_break: false,
            outside_marker: false,
            list_start: 1,
            toggle: None,
            replaced: false,
            inline_fragments: Vec::new(),
        }
    }

    pub fn new_with_display(rect: Rect, display: DisplayType) -> Self {
        Self {
            display,
            ..Self::new(rect)
        }
    }

    pub fn add_child(&mut self, child: LayoutNode) {
        self.children.push(child);
    }

    /// Returns the content box rect (excluding padding, border, margin).
    pub fn content_box(&self) -> Rect {
        Rect::new(
            self.rect.x + self.margin[3] + self.border[3] + self.padding[3],
            self.rect.y + self.margin[0] + self.border[0] + self.padding[0],
            self.rect.width - self.horizontal_margin_and_padding_and_border(),
            self.rect.height - self.vertical_margin_and_padding_and_border(),
        )
    }

    /// The border box: the layout rect itself. Kept as a named method so the
    /// observer entries can report `borderBoxSize` next to `contentRect`.
    pub fn border_box(&self) -> Rect {
        self.rect
    }

    fn horizontal_margin_and_padding_and_border(&self) -> f32 {
        self.margin[1]
            + self.margin[3]
            + self.border[1]
            + self.border[3]
            + self.padding[1]
            + self.padding[3]
    }

    fn vertical_margin_and_padding_and_border(&self) -> f32 {
        self.margin[0]
            + self.margin[2]
            + self.border[0]
            + self.border[2]
            + self.padding[0]
            + self.padding[2]
    }
}

/// Trait for DOM nodes so the layout engine can query them without depending
/// on the internal `DomNode` struct directly.
pub trait LayoutDomNode {
    fn tag_name(&self) -> String;
    fn get_attr(&self, name: &str) -> Option<String>;
    fn children_ids(&self) -> Vec<u32>;
    fn text_content(&self) -> Option<&str>;
    /// Whether this node generates a box at all.
    ///
    /// A comment and a doctype are neither an element nor text; they were
    /// falling through as elements with an empty tag name and each getting a
    /// box. `<div id="siteNotice"><!-- CentralNotice --></div>` is empty in
    /// Chrome and 19px tall here, because the comment inside it made a line.
    fn is_rendered(&self) -> bool {
        true
    }
    fn attributes(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

// ------ Float Context ------

/// Tracks active floats within a Block Formatting Context (BFC).
#[derive(Debug, Clone, Default)]
pub struct FloatContext {
    pub left_floats: Vec<Rect>,
    pub right_floats: Vec<Rect>,
}

impl FloatContext {
    pub fn new() -> Self {
        Self {
            left_floats: Vec::new(),
            right_floats: Vec::new(),
        }
    }

    /// Computes the minimum Y coordinate required to clear the specified floats.
    pub fn get_clearance(&self, clear: ClearType) -> f32 {
        let mut y = 0.0f32;
        match clear {
            ClearType::Left => {
                for rect in &self.left_floats {
                    y = y.max(rect.bottom());
                }
            }
            ClearType::Right => {
                for rect in &self.right_floats {
                    y = y.max(rect.bottom());
                }
            }
            ClearType::Both => {
                for rect in &self.left_floats {
                    y = y.max(rect.bottom());
                }
                for rect in &self.right_floats {
                    y = y.max(rect.bottom());
                }
            }
            ClearType::None => {}
        }
        y
    }

    /// Determines the available horizontal space at a specific Y coordinate.
    pub fn get_line_constraints(
        &self,
        y: f32,
        height: f32,
        parent_x: f32,
        available_width: f32,
    ) -> (f32, f32) {
        let line_top = y;
        let line_bottom = y + height;

        let mut left_edge = parent_x;
        let mut right_edge = parent_x + available_width;

        for rect in &self.left_floats {
            // Check vertical intersection
            if rect.y < line_bottom && rect.bottom() > line_top {
                left_edge = left_edge.max(rect.right());
            }
        }

        for rect in &self.right_floats {
            if rect.y < line_bottom && rect.bottom() > line_top {
                right_edge = right_edge.min(rect.x);
            }
        }

        let width = (right_edge - left_edge).max(0.0);
        (left_edge, width)
    }

    /// Finds the optimal position (x, y) for a new float.
    pub fn get_float_position(
        &self,
        y: f32,
        width: f32,
        parent_x: f32,
        available_width: f32,
        is_left: bool,
    ) -> (f32, f32) {
        // Technically height isn't known until width is fixed for text,
        // but for block children width is shrink-to-fit or explicit.
        // We just need a sliver of vertical space to test if it fits horizontally.
        let mut y_curr = y;
        loop {
            // Using a tiny height to test intersection at the exact y_curr line
            let (cx, cw) = self.get_line_constraints(y_curr, 0.1, parent_x, available_width);
            if cw >= width || cw == available_width {
                if is_left {
                    return (cx, y_curr);
                } else {
                    return (cx + cw - width, y_curr);
                }
            }

            // If it doesn't fit, find the next y where a float ends
            let mut next_y = f32::MAX;
            for rect in self.left_floats.iter().chain(self.right_floats.iter()) {
                if rect.bottom() > y_curr {
                    next_y = next_y.min(rect.bottom());
                }
            }
            if next_y == f32::MAX {
                // No more floats to avoid, just return current cx (it's unconstrained)
                return (if is_left { cx } else { cx + cw - width }, y_curr);
            }
            y_curr = next_y;
        }
    }
}

/// Copy the style properties every box carries, whatever its `display`.
///
/// `build_layout_children` builds block-level and inline-level boxes down two
/// separate arms, and each arm used to copy the properties it needed by hand.
/// The lists drifted: the inline arm never copied `flex-grow`, so
/// `display: inline-block; flex-grow: 1` — google.com's `.AorTac`, which holds
/// the whole account bar — arrived at the flex layout asking to grow by zero.
/// Blockifying it as a flex item came later and only fixed `display`; the
/// number was already gone.
///
/// The flex *item* properties belong here rather than with the container ones,
/// because whether a box is an item is its parent's business, not something
/// its own `display` decides.
fn apply_common_style(node: &mut LayoutNode, style: &crate::css::ComputedValues) {
    node.padding = style.padding;
    node.margin = style.margin;
    node.background_color = style.background_color;
    node.background_image = style.background_image.clone();
    node.mask_image = style.mask_image.clone();
    node.mask_size = style.mask_size;
    node.mask_position = style.mask_position;
    node.mask_repeat = style.mask_repeat;
    node.background_size = style.background_size;
    node.background_position = style.background_position;
    node.background_repeat = style.background_repeat;
    node.color = style.color;
    node.font_size = style.font_size;
    node.font_family = style.font_family.clone();
    node.align_self = Some(style.align_self);
    node.margin_auto = style.margin_auto;

    // Copy overflow and positioning properties
    node.overflow = style.overflow_x;
    node.position = style.position;
    node.offsets = [
        style.offset_top,
        style.offset_right,
        style.offset_bottom,
        style.offset_left,
    ];
    node.offset_percents = style.offset_percent;
    node.float = style.float;
    node.clear = style.clear;
    node.border = style.used_border_width();
    node.border_color = resolved_border_colors(style);
    node.border_style = style.border_style;
    node.border_radius = style.border_radius;
    node.text_style = style.text_style;
    node.visibility = style.visibility;
    node.cursor = style.cursor;
    node.z_index = style.z_index;
    node.transform = style.transform.clone();
    node.transform_origin = style.transform_origin;
    node.text_align = style.text_align;
    node.direction = style.direction;

    // What a box asks of the line it sits in, which is a question any box can
    // be asked — an inline-level box becomes a flex item the moment its parent
    // is a flex container.
    node.flex_grow = style.flex_grow;
    node.flex_shrink = style.flex_shrink;
    node.flex_basis = style.flex_basis;
    node.order = style.order;
}

/// Build a layout tree from DOM nodes and computed styles.
///
/// Takes a root node ID, a map of node_id -> ComputedValues,
/// and a way to look up DOM nodes by ID.
pub fn build_layout_tree<N, F>(
    root_id: u32,
    styles: &FxHashMap<u32, ComputedValues>,
    get_node: F,
    _page_width: f32,
) -> LayoutNode
where
    N: LayoutDomNode,
    F: Copy + Fn(u32) -> Option<N>,
{
    let root_styles = styles.get(&root_id).cloned().unwrap_or_default();

    let root_dom = get_node(root_id);
    let mut root_layout =
        LayoutNode::new_with_display(Rect::new(0.0, 0.0, _page_width, 0.0), root_styles.display);
    root_layout.padding = root_styles.padding;
    root_layout.margin = root_styles.margin;
    root_layout.flex_direction = root_styles.flex_direction;
    root_layout.flex_wrap = root_styles.flex_wrap;
    root_layout.justify_content = root_styles.justify_content;
    root_layout.align_items = root_styles.align_items;
    root_layout.align_content = root_styles.align_content;
    root_layout.row_gap = root_styles.row_gap;
    root_layout.column_gap = root_styles.column_gap;
    root_layout.overflow = root_styles.overflow_x;
    root_layout.position = root_styles.position;
    root_layout.transform = root_styles.transform.clone();
    root_layout.transform_origin = root_styles.transform_origin;
    root_layout.offsets = [
        root_styles.offset_top,
        root_styles.offset_right,
        root_styles.offset_bottom,
        root_styles.offset_left,
    ];
    root_layout.offset_percents = root_styles.offset_percent;
    root_layout.float = root_styles.float;
    root_layout.clear = root_styles.clear;
    root_layout.border = root_styles.used_border_width();
    root_layout.border_color = resolved_border_colors(&root_styles);
    root_layout.border_style = root_styles.border_style;
    root_layout.border_radius = root_styles.border_radius;
    root_layout.text_style = root_styles.text_style;
    root_layout.visibility = root_styles.visibility;
    root_layout.cursor = root_styles.cursor;
    root_layout.z_index = root_styles.z_index;
    root_layout.text_align = root_styles.text_align;
    root_layout.direction = root_styles.direction;

    // Propagate font properties from computed styles
    root_layout.font_size = root_styles.font_size;
    root_layout.font_family = root_styles.font_family.clone();

    // Copy box-sizing, explicit dimensions, flex basis, and min/max width
    root_layout.box_sizing = root_styles.box_sizing;
    root_layout.explicit_width = root_styles.explicit_width;
    root_layout.explicit_height = root_styles.explicit_height;
    root_layout.min_width = root_styles.min_width;
    root_layout.max_width = root_styles.max_width;
    root_layout.padding_percent = root_styles.padding_percent;
    root_layout.width_percent = root_styles.width_percent;
    root_layout.min_width_percent = root_styles.min_width_percent;
    root_layout.max_width_percent = root_styles.max_width_percent;
    root_layout.height_percent = root_styles.height_percent;
    root_layout.min_height_percent = root_styles.min_height_percent;
    root_layout.max_height_percent = root_styles.max_height_percent;
    root_layout.flex_basis = root_styles.flex_basis;

    // Copy grid properties
    root_layout.grid_columns = root_styles.grid_template_columns.clone();
    root_layout.grid_rows = root_styles.grid_template_rows.clone();
    root_layout.grid_areas = root_styles.grid_template_areas.clone();
    root_layout.grid_area = root_styles.grid_area.clone();
    root_layout.grid_column_gap = root_styles.grid_column_gap;
    root_layout.grid_row_gap = root_styles.grid_row_gap;
    root_layout.order = root_styles.order;

    if let Some(node) = root_dom {
        build_layout_children(&mut root_layout, &node.children_ids(), styles, get_node, 0);
    }

    root_layout
}

/// Maximum nesting depth for layout tree traversal.
/// Real-world pages rarely exceed 50 levels; 512 provides a large safety margin
/// while preventing stack overflow on pathologically deep DOM trees.
const MAX_LAYOUT_DEPTH: usize = 512;

fn build_layout_children<N, F>(
    parent: &mut LayoutNode,
    child_ids: &[u32],
    styles: &FxHashMap<u32, ComputedValues>,
    get_node: F,
    depth: usize,
) where
    N: LayoutDomNode,
    F: Copy + Fn(u32) -> Option<N>,
{
    if depth > MAX_LAYOUT_DEPTH {
        // Safety: prevent stack overflow on deeply nested DOM trees.
        // Silently stop building  Ethe page will render partially rather than crash.
        return;
    }

    let is_parent_flex_or_grid = matches!(
        parent.display,
        DisplayType::Flex | DisplayType::InlineFlex | DisplayType::Grid
    );
    let mut anon_block: Option<LayoutNode> = None;
    // What the next list item among these siblings is numbered. `<ol start>`
    // moves the first one; a `value` on an item moves it and everything after.
    let mut next_ordinal = parent.list_start;

    for &child_id in child_ids {
        if let Some(node) = get_node(child_id) {
            // A comment or a doctype makes no box.
            if !node.is_rendered() {
                continue;
            }
            let tag = node.tag_name().to_lowercase();
            // A text node has no style of its own — the box around it is what
            // says how its text looks. Falling back to the initial values made
            // every run 16px black, so a heading's own text was drawn at body
            // size while the heading box knew better.
            let child_styles = match styles.get(&child_id) {
                Some(style) => style.clone(),
                None => inherited_text_style(parent),
            };

            // `aria-hidden="true"` is not a visual instruction. It marks an
            // element as redundant for a screen reader — usually because the
            // accessible name is carried by something beside it — and the
            // element stays on screen. Skipping these took the whole
            // `<label>` of every ja.wikipedia.org dropdown out of the tree,
            // and the masked icon inside it with it: 10 elements, which is
            // most of what "styles carrying a mask 29, boxes laid out with
            // one 2" was counting.
            //
            // The class names below are the opposite case: conventions for
            // content that *is* hidden visually, by CSS this engine reads
            // only partly (`clip`, a 1px box, an off-screen position).
            // Approximating them by name is a stopgap until it does.
            //
            // Only names that are *conventions* belong here. `gb_a` was on
            // this list and matched exactly one element on google.com: the
            // sign-in button, which is the most prominent thing in the account
            // bar. A minified class name carries no meaning to borrow — it is
            // whatever the last build assigned — so matching one by substring
            // hides whatever happens to be called that today.
            let class_str = node.get_attr("class").unwrap_or_default().to_lowercase();
            let is_skip_or_hidden = class_str.contains("vntupb")
                || class_str.contains("w4kjb")
                || class_str.contains("sr-only")
                || class_str.contains("visually-hidden")
                || class_str.contains("phibootstrap")
                || class_str.contains("u-screen-reader");
            if is_skip_or_hidden {
                continue;
            }

            // Skip hidden inputs and non-rendered tags
            if tag == "input" {
                if let Some(t) = node.get_attr("type") {
                    if t.trim().eq_ignore_ascii_case("hidden") {
                        continue;
                    }
                }
            } else if matches!(
                tag.as_str(),
                "script" | "style" | "noscript" | "template" | "head" | "meta" | "link" | "title"
            ) {
                continue;
            }

            match child_styles.display {
                DisplayType::None => continue,
                DisplayType::Block
                | DisplayType::Flex
                | DisplayType::InlineFlex
                | DisplayType::Grid
                | DisplayType::Table
                | DisplayType::TableRowGroup
                | DisplayType::TableHeaderGroup
                | DisplayType::TableFooterGroup
                | DisplayType::TableRow
                | DisplayType::TableCell
                | DisplayType::TableCaption
                | DisplayType::TableColumn
                | DisplayType::TableColumnGroup => {
                    let display = child_styles.display;
                    let mut layout_node =
                        LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), display);
                    apply_common_style(&mut layout_node, &child_styles);

                    // What this box does to the children inside it, which only a
                    // container is asked.
                    layout_node.flex_direction = child_styles.flex_direction;
                    layout_node.flex_wrap = child_styles.flex_wrap;
                    layout_node.justify_content = child_styles.justify_content;
                    layout_node.align_items = child_styles.align_items;
                    layout_node.align_content = child_styles.align_content;
                    layout_node.row_gap = child_styles.row_gap;
                    layout_node.column_gap = child_styles.column_gap;
                    layout_node.box_sizing = child_styles.box_sizing;
                    layout_node.explicit_width = child_styles.explicit_width;
                    layout_node.explicit_height = child_styles.explicit_height;
                    layout_node.min_width = child_styles.min_width;
                    layout_node.max_width = child_styles.max_width;
                    layout_node.padding_percent = child_styles.padding_percent;
                    layout_node.width_percent = child_styles.width_percent;
                    layout_node.min_width_percent = child_styles.min_width_percent;
                    layout_node.max_width_percent = child_styles.max_width_percent;
                    layout_node.height_percent = child_styles.height_percent;
                    layout_node.min_height_percent = child_styles.min_height_percent;
                    layout_node.max_height_percent = child_styles.max_height_percent;
                    layout_node.width_intrinsic = child_styles.width_intrinsic;
                    layout_node.line_height = child_styles.line_height;
                    layout_node.min_height = child_styles.min_height;
                    layout_node.max_height = child_styles.max_height;

                    // Copy grid properties
                    layout_node.grid_columns = child_styles.grid_template_columns.clone();
                    layout_node.grid_rows = child_styles.grid_template_rows.clone();
                    layout_node.grid_areas = child_styles.grid_template_areas.clone();
                    layout_node.grid_area = child_styles.grid_area.clone();
                    layout_node.grid_column_gap = child_styles.grid_column_gap;
                    layout_node.grid_row_gap = child_styles.grid_row_gap;

                    // Extract image src and dimensions from <img> and <svg> tags
                    if node.tag_name() == "img" {
                        apply_img_attributes(&mut layout_node, &node, &child_styles);
                    } else if node.tag_name() == "svg" {
                        let attr_w = child_styles.width.or_else(|| {
                            node.get_attr("width")
                                .and_then(|w| w.trim().trim_end_matches("px").parse::<f32>().ok())
                        });
                        let attr_h = child_styles.height.or_else(|| {
                            node.get_attr("height")
                                .and_then(|h| h.trim().trim_end_matches("px").parse::<f32>().ok())
                        });
                        let vb_dims = node.get_attr("viewBox").and_then(|vb| {
                            let parts: Vec<&str> = vb.split_whitespace().collect();
                            if parts.len() == 4 {
                                let w = parts[2].parse::<f32>().ok()?;
                                let h = parts[3].parse::<f32>().ok()?;
                                if w > 0.0 && h > 0.0 {
                                    Some((w, h))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        });

                        let (w, h) = match (attr_w, attr_h) {
                            (Some(w), Some(h)) => (w, h),
                            (Some(w), None) => {
                                let aspect = vb_dims.map(|(vw, vh)| vh / vw).unwrap_or(1.0);
                                (w, (w * aspect).max(1.0))
                            }
                            (None, Some(h)) => {
                                let aspect = vb_dims.map(|(vw, vh)| vw / vh).unwrap_or(1.0);
                                ((h * aspect).max(1.0), h)
                            }
                            (None, None) => {
                                if let Some((vw, vh)) = vb_dims {
                                    if vw <= 320.0 && vh <= 320.0 {
                                        (vw, vh)
                                    } else {
                                        let aspect = vh / vw;
                                        (24.0, (24.0 * aspect).max(1.0))
                                    }
                                } else {
                                    (24.0, 24.0)
                                }
                            }
                        };

                        layout_node.rect.width = w;
                        layout_node.rect.height = h;
                        layout_node.explicit_width = Some(w);
                        layout_node.explicit_height = Some(h);

                        // Save SVG XML string as a data: URI
                        let svg_xml = serialize_dom_node_to_xml(child_id, &get_node);
                        layout_node.image_src =
                            Some(format!("data:image/svg+xml;utf8,{}", svg_xml));
                    }

                    // Set interaction type based on tag name for cursor changes
                    let tag = node.tag_name().to_lowercase();
                    layout_node.interaction_type = match tag.as_str() {
                        "a" => InteractionType::Link,
                        "input" | "textarea" | "button" => InteractionType::Input,
                        "select" => InteractionType::Select,
                        _ => InteractionType::None,
                    };

                    // Handle <input> / <textarea> / <button> text and default sizing
                    apply_form_control_defaults(&tag, &node, &mut layout_node, get_node);
                    // `<ol start="5">` numbers its first item 5. Read here
                    // rather than by the items, which cannot see the list they
                    // are in from where they are built.
                    if let Some(start) = node
                        .get_attr("start")
                        .and_then(|v| v.trim().parse::<i32>().ok())
                    {
                        layout_node.list_start = start;
                    }
                    apply_media_defaults(&tag, &node, &mut layout_node, &child_styles);
                    apply_canvas_defaults(&tag, &node, &mut layout_node, &child_styles);
                    apply_frame_defaults(&tag, &node, &mut layout_node, &child_styles);

                    // Track DOM node ID for hit-testing / :hover
                    layout_node.dom_node_id = Some(child_id);

                    if tag == "svg"
                        || layout_node.image_src.is_some()
                        || layout_node.media.is_some()
                        || layout_node.is_canvas
                        || layout_node.frame_src.is_some()
                        || matches!(tag.as_str(), "iframe" | "object" | "embed")
                    {
                        // Leaf image, SVG, media or canvas node — its
                        // descendants are its data or its fallback, and neither
                        // goes in the flow
                    } else {
                        let text = node.text_content().map(|t| t.to_string());
                        if text.is_some() && node.children_ids().is_empty() {
                            layout_node.text = text;
                        } else {
                            build_layout_children(
                                &mut layout_node,
                                &node.children_ids(),
                                styles,
                                get_node,
                                depth + 1,
                            );
                        }
                        attach_generated_content(&mut layout_node, child_id, styles, &node);
                        if child_styles.list_item {
                            if let Some(value) = node
                                .get_attr("value")
                                .and_then(|v| v.trim().parse::<i32>().ok())
                            {
                                next_ordinal = value;
                            }
                            attach_list_marker(&mut layout_node, &child_styles, next_ordinal);
                            next_ordinal += 1;
                        }
                    }

                    // Whether this box *is* a run of text, rather than an
                    // element that happens to hold some. `text_content` answers
                    // only for a DOM text node, which is the distinction the
                    // flex rules below need: `layout_node.text` is also how a
                    // form control carries its value, its placeholder, or a
                    // `<select>`'s chosen label.
                    let is_bare_text = node.text_content().is_some();

                    let is_empty_whitespace = layout_node
                        .text
                        .as_deref()
                        .map_or(false, is_collapsible_whitespace);
                    let is_empty_inline = matches!(layout_node.display, DisplayType::Inline)
                        && layout_node.text.is_none()
                        && layout_node.image_src.is_none()
                        && layout_node.children.is_empty();

                    if is_parent_flex_or_grid && (is_empty_whitespace || is_empty_inline) {
                        continue;
                    }

                    if is_parent_flex_or_grid
                        && (matches!(
                            layout_node.display,
                            DisplayType::Inline | DisplayType::InlineBlock
                        ) || is_bare_text)
                    {
                        if anon_block.is_none() {
                            anon_block = Some(anonymous_block(parent));
                        }
                        anon_block.as_mut().unwrap().add_child(layout_node);
                    } else {
                        if let Some(anon) = anon_block.take() {
                            parent.add_child(anon);
                        }
                        parent.add_child(layout_node);
                    }
                }
                DisplayType::Inline | DisplayType::InlineBlock | DisplayType::InlineTable => {
                    let mut layout_node = LayoutNode::new_with_display(
                        Rect::new(0.0, 0.0, 0.0, 0.0),
                        child_styles.display,
                    );
                    apply_common_style(&mut layout_node, &child_styles);

                    // A width on a plain inline box does nothing — the box is
                    // as wide as the words in it — but an inline-block is a box,
                    // and a page that gives one a size means it. Without this an
                    // empty `<span>` sized by CSS into an icon or a spacer came
                    // out one pixel square and disappeared.
                    if matches!(
                        child_styles.display,
                        DisplayType::InlineBlock | DisplayType::InlineTable
                    ) {
                        layout_node.box_sizing = child_styles.box_sizing;
                        layout_node.explicit_width = child_styles.explicit_width;
                        layout_node.explicit_height = child_styles.explicit_height;
                        layout_node.min_width = child_styles.min_width;
                        layout_node.max_width = child_styles.max_width;
                        layout_node.width_percent = child_styles.width_percent;
                        layout_node.min_width_percent = child_styles.min_width_percent;
                        layout_node.max_width_percent = child_styles.max_width_percent;
                        layout_node.height_percent = child_styles.height_percent;
                        layout_node.min_height_percent = child_styles.min_height_percent;
                        layout_node.max_height_percent = child_styles.max_height_percent;
                        layout_node.width_intrinsic = child_styles.width_intrinsic;
                        layout_node.line_height = child_styles.line_height;
                        layout_node.min_height = child_styles.min_height;
                        layout_node.max_height = child_styles.max_height;
                        if let Some(w) = child_styles.explicit_width {
                            layout_node.rect.width = w;
                        }
                        if let Some(h) = child_styles.explicit_height {
                            layout_node.rect.height = h;
                        }
                    }

                    // Extract image src and dimensions from <img> and <svg> tags
                    if node.tag_name() == "img" {
                        apply_img_attributes(&mut layout_node, &node, &child_styles);
                    } else if node.tag_name() == "svg" {
                        let attr_w = child_styles.width.or_else(|| {
                            node.get_attr("width")
                                .and_then(|w| w.trim().trim_end_matches("px").parse::<f32>().ok())
                        });
                        let attr_h = child_styles.height.or_else(|| {
                            node.get_attr("height")
                                .and_then(|h| h.trim().trim_end_matches("px").parse::<f32>().ok())
                        });
                        let vb_dims = node.get_attr("viewBox").and_then(|vb| {
                            let parts: Vec<&str> = vb.split_whitespace().collect();
                            if parts.len() == 4 {
                                let w = parts[2].parse::<f32>().ok()?;
                                let h = parts[3].parse::<f32>().ok()?;
                                if w > 0.0 && h > 0.0 {
                                    Some((w, h))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        });

                        let (w, h) = match (attr_w, attr_h) {
                            (Some(w), Some(h)) => (w, h),
                            (Some(w), None) => {
                                let aspect = vb_dims.map(|(vw, vh)| vh / vw).unwrap_or(1.0);
                                (w, (w * aspect).max(1.0))
                            }
                            (None, Some(h)) => {
                                let aspect = vb_dims.map(|(vw, vh)| vw / vh).unwrap_or(1.0);
                                ((h * aspect).max(1.0), h)
                            }
                            (None, None) => {
                                if let Some((vw, vh)) = vb_dims {
                                    if vw <= 320.0 && vh <= 320.0 {
                                        (vw, vh)
                                    } else {
                                        let aspect = vh / vw;
                                        (24.0, (24.0 * aspect).max(1.0))
                                    }
                                } else {
                                    (24.0, 24.0)
                                }
                            }
                        };

                        layout_node.rect.width = w;
                        layout_node.rect.height = h;
                        layout_node.explicit_width = Some(w);
                        layout_node.explicit_height = Some(h);

                        // Save SVG XML string as a data: URI
                        let svg_xml = serialize_dom_node_to_xml(child_id, &get_node);
                        layout_node.image_src =
                            Some(format!("data:image/svg+xml;utf8,{}", svg_xml));
                    }

                    // Set interaction type based on tag name for cursor changes
                    let tag = node.tag_name().to_lowercase();
                    layout_node.interaction_type = match tag.as_str() {
                        "a" => InteractionType::Link,
                        "input" | "textarea" | "button" => InteractionType::Input,
                        "select" => InteractionType::Select,
                        _ => InteractionType::None,
                    };
                    apply_form_control_defaults(&tag, &node, &mut layout_node, get_node);
                    // `<ol start="5">` numbers its first item 5. Read here
                    // rather than by the items, which cannot see the list they
                    // are in from where they are built.
                    if let Some(start) = node
                        .get_attr("start")
                        .and_then(|v| v.trim().parse::<i32>().ok())
                    {
                        layout_node.list_start = start;
                    }
                    apply_media_defaults(&tag, &node, &mut layout_node, &child_styles);
                    apply_canvas_defaults(&tag, &node, &mut layout_node, &child_styles);
                    apply_frame_defaults(&tag, &node, &mut layout_node, &child_styles);

                    // Track DOM node ID for hit-testing / :hover
                    layout_node.dom_node_id = Some(child_id);

                    if tag == "svg"
                        || layout_node.image_src.is_some()
                        || layout_node.media.is_some()
                        || layout_node.is_canvas
                        || layout_node.frame_src.is_some()
                        || matches!(tag.as_str(), "iframe" | "object" | "embed")
                    {
                        // Leaf image, SVG, media or canvas node — its
                        // descendants are its data or its fallback, and neither
                        // goes in the flow
                    } else {
                        let text = node.text_content().map(|t| t.to_string());
                        if text.is_some() && node.children_ids().is_empty() {
                            layout_node.text = text;
                        } else {
                            build_layout_children(
                                &mut layout_node,
                                &node.children_ids(),
                                styles,
                                get_node,
                                depth + 1,
                            );
                        }
                        attach_generated_content(&mut layout_node, child_id, styles, &node);
                        if child_styles.list_item {
                            if let Some(value) = node
                                .get_attr("value")
                                .and_then(|v| v.trim().parse::<i32>().ok())
                            {
                                next_ordinal = value;
                            }
                            attach_list_marker(&mut layout_node, &child_styles, next_ordinal);
                            next_ordinal += 1;
                        }
                    }

                    let is_empty_whitespace = layout_node
                        .text
                        .as_deref()
                        .map_or(false, is_collapsible_whitespace);
                    let is_empty_inline = matches!(layout_node.display, DisplayType::Inline)
                        && layout_node.text.is_none()
                        && layout_node.image_src.is_none()
                        && layout_node.children.is_empty();

                    if is_parent_flex_or_grid && (is_empty_whitespace || is_empty_inline) {
                        continue;
                    }

                    // Whether this box *is* a run of text, rather than an
                    // element that happens to hold some. `text_content` answers
                    // only for a DOM text node, which is the distinction the
                    // flex rules below need: `layout_node.text` is also how a
                    // form control carries its value, its placeholder, or a
                    // `<select>`'s chosen label.
                    let is_bare_text = node.text_content().is_some();

                    // A flex or grid item is block-level whatever `display`
                    // said — CSS blockifies it, because there is no line for
                    // an inline box to sit on among flex items. Only bare text
                    // gets an anonymous item wrapped around it.
                    //
                    // Wrapping an inline *element* instead left it inline
                    // inside the wrapper, so its own block children were never
                    // laid out as blocks: `.mw-logo-container` is a `<span>`
                    // holding two `display: block` images, and both wordmarks
                    // were painted at the same spot, one on top of the other.
                    //
                    // "Bare text" has to mean a text node, not any box with
                    // text on it. Asking `layout_node.text` dropped a typed-in
                    // `<input>` out of the flex line — a form control keeps its
                    // value there — so Amazon's email field collapsed from full
                    // width to the 160px default the moment it was typed into,
                    // inside a bordered box that stayed the width it was.
                    if is_parent_flex_or_grid && !is_bare_text {
                        layout_node.display = match layout_node.display {
                            DisplayType::Inline | DisplayType::InlineBlock => DisplayType::Block,
                            DisplayType::InlineTable => DisplayType::Table,
                            other => other,
                        };
                    }

                    if is_parent_flex_or_grid && is_bare_text {
                        if anon_block.is_none() {
                            anon_block = Some(anonymous_block(parent));
                        }
                        anon_block.as_mut().unwrap().add_child(layout_node);
                    } else {
                        if let Some(anon) = anon_block.take() {
                            parent.add_child(anon);
                        }
                        // A block-level box inside an inline one breaks it in
                        // two. The parent already knows how to lay out a mix of
                        // inline runs and block boxes, so hoisting the blocks up
                        // to this level is all that is needed.
                        //
                        // `inline-block` and `inline-table` are left whole:
                        // they are block containers, and a block child is
                        // something they can already lay out.
                        if layout_node.display == DisplayType::Inline {
                            for piece in split_inline_around_blocks(layout_node) {
                                parent.add_child(piece);
                            }
                        } else {
                            parent.add_child(layout_node);
                        }
                    }
                }
            }
        }
    }

    if let Some(anon) = anon_block.take() {
        parent.add_child(anon);
    }
}

fn serialize_dom_node_to_xml<N: LayoutDomNode, F: Fn(u32) -> Option<N>>(
    node_id: u32,
    get_node: &F,
) -> String {
    let mut out = String::new();
    serialize_dom_node_to_xml_inner(node_id, get_node, &mut out);

    // An inline `<svg>` in HTML is put in the SVG namespace by the parser and
    // does not have to say so. Taken back out as standalone XML it does: the
    // renderer reads it on its own and, without the declaration, finds a
    // document with no root node and gives up. Google's logo carries an
    // `xmlns` of its own and drew; the apps-grid icon beside the account bar
    // does not, and was the one picture on the page that never appeared.
    const SVG_NS: &str = " xmlns=\"http://www.w3.org/2000/svg\"";
    if out.starts_with("<svg") && !out.contains("xmlns=") {
        out.insert_str(4, SVG_NS);
    }
    out
}

fn serialize_dom_node_to_xml_inner<N: LayoutDomNode, F: Fn(u32) -> Option<N>>(
    node_id: u32,
    get_node: &F,
    out: &mut String,
) {
    let Some(node) = get_node(node_id) else {
        return;
    };
    let tag = node.tag_name();
    if !tag.is_empty() {
        out.push('<');
        out.push_str(&tag);
        for (k, v) in node.attributes() {
            out.push(' ');
            out.push_str(&k);
            out.push_str("=\"");
            for ch in v.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    _ => out.push(ch),
                }
            }
            out.push('"');
        }
        let children = node.children_ids();
        if children.is_empty() {
            out.push_str(" />");
        } else {
            out.push('>');
            for cid in children {
                serialize_dom_node_to_xml_inner(cid, get_node, out);
            }
            out.push_str("</");
            out.push_str(&tag);
            out.push('>');
        }
    } else if let Some(text) = node.text_content() {
        for ch in text.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
        }
    }
}

/// Compute the layout rectangles for a layout tree.
///
/// Block-level children are stacked vertically (top-to-bottom).
/// Flex containers lay out their children using flexbox algorithm.
/// Inline children are grouped into line boxes with word wrapping and baseline alignment.
/// Each node's margin, border, padding, and content box are computed.
/// Turn each child's percentage width into pixels.
///
/// A percentage is a share of the containing block's content width, which is
/// only settled once the parent has been laid out — so this runs at the top of
/// each of the four child-layout passes, where `available_width` is that
/// number.
///
/// Percentage *heights* are left alone: they resolve against the containing
/// block's height, and a block whose height is `auto` — nearly all of them —
/// makes such a height compute to `auto` anyway.
/// Turn each child's intrinsic width keyword into pixels.
///
/// `width: max-content` is not a share of the parent, it is a question about
/// the child's own contents — so unlike a percentage it can be answered as
/// soon as the box tree exists. It still needs `available_width`, because
/// `fit-content` is capped by it.
///
/// Runs beside [`resolve_percentage_widths`] and writes the same field, so
/// everything downstream sees an ordinary explicit width. Without it the
/// keyword parsed to no width at all and the box fell back to shrink-to-fit
/// against the space on offer: ja.wikipedia.org's dropdown panels sit in a
/// containing block as narrow as the button that opens them, so every menu
/// came out 12 pixels wide.
fn resolve_intrinsic_widths(
    parent: &mut LayoutNode,
    available_width: f32,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    for i in 0..parent.children.len() {
        let Some(kind) = parent.children[i].width_intrinsic else {
            continue;
        };
        // A percentage or a length already written into `explicit_width` this
        // pass wins: whichever declaration the cascade kept is the one that
        // set `width_intrinsic`, and it clears the field when it is a length.
        let width = intrinsic_width_for(&parent.children[i], kind, available_width, text_renderer);
        parent.children[i].explicit_width = Some(width);
    }
}

/// Resolve one intrinsic keyword against a box, as a **content** width —
/// `explicit_width` is a content-box figure under the default `box-sizing`.
fn intrinsic_width_for(
    node: &LayoutNode,
    kind: crate::css::IntrinsicSize,
    available_width: f32,
    text_renderer: &mut crate::render::text::TextRenderer,
) -> f32 {
    use crate::css::IntrinsicSize;
    let frame = node.padding[1] + node.padding[3] + node.border[1] + node.border[3];
    let border_box = match kind {
        IntrinsicSize::MinContent => {
            measure_intrinsic_width(node, IntrinsicMode::Min, 0, text_renderer)
        }
        IntrinsicSize::MaxContent => {
            measure_intrinsic_width(node, IntrinsicMode::Max, 0, text_renderer)
        }
        IntrinsicSize::FitContent => {
            let min = measure_intrinsic_width(node, IntrinsicMode::Min, 0, text_renderer);
            let max = measure_intrinsic_width(node, IntrinsicMode::Max, 0, text_renderer);
            max.min(available_width.max(min))
        }
    };
    let content = match node.box_sizing {
        crate::css::BoxSizing::BorderBox => border_box,
        crate::css::BoxSizing::ContentBox => border_box - frame,
    };
    content.max(0.0)
}

/// Hold a box open to its `min-height`, and cut it down to its `max-height`.
///
/// Runs wherever a height has just been settled — after a box's own children
/// have been laid out, and again on the parent once its content extent is
/// known. A floor is the more visible of the two: ja.wikipedia.org's article
/// tabs are 32px tall because `min-height` says so, and were coming out 19.6px,
/// the height of their text.
fn clamp_height(node: &mut LayoutNode) {
    node.rect.height = clamped_height(node, node.rect.height);
}

/// The same constraint applied to a height that is not in a rect yet — the
/// height an inline-level box is about to take on its line. The search box's
/// `<input>` is a replaced element and never passes through the rect version,
/// so its `min-height: 32px` was reaching the control but not the line under it.
fn clamped_height(node: &LayoutNode, height: f32) -> f32 {
    if node.min_height.is_none() && node.max_height.is_none() {
        return height;
    }
    // Under `content-box` the constraint names the content alone, so the
    // frame goes back on to compare it against a border-box height.
    let frame = match node.box_sizing {
        crate::css::BoxSizing::BorderBox => 0.0,
        crate::css::BoxSizing::ContentBox => {
            node.padding[0] + node.padding[2] + node.border[0] + node.border[2]
        }
    };
    let mut height = height;
    if let Some(min_h) = node.min_height {
        height = height.max(min_h + frame);
    }
    if let Some(max_h) = node.max_height {
        height = height.min(max_h + frame);
    }
    height.max(0.0)
}

fn resolve_percentage_widths(parent: &mut LayoutNode, available_width: f32) {
    for child in &mut parent.children {
        // All four paddings take their percentage from the containing block's
        // *width* — the top and bottom ones too. It reads like a mistake and is
        // not: it is what lets a box reserve a share of its own width as height,
        // which is how a page holds space for a picture whose size it does not
        // know yet.
        for side in 0..4 {
            if let Some(fraction) = child.padding_percent[side] {
                child.padding[side] = (available_width * fraction).max(0.0);
            }
        }
        if let Some(fraction) = child.width_percent {
            let width = (available_width * fraction).max(0.0);
            child.explicit_width = Some(width);
        }
        if let Some(fraction) = child.min_width_percent {
            child.min_width = Some((available_width * fraction).max(0.0));
        }
        if let Some(fraction) = child.max_width_percent {
            child.max_width = Some((available_width * fraction).max(0.0));
        }
    }
}

/// The content height this box imposes on the percentages inside it, if it
/// imposes one at all.
///
/// CSS calls this a *definite* height: one settled before the contents are
/// measured, so a child can take a fraction of it without the two defining each
/// other in a circle. A declared length is definite; so is a percentage that
/// has already been resolved into one by this box's own parent, since
/// [`resolve_percentage_heights`] writes its answer into `explicit_height`.
/// Everything else — a box as tall as whatever it holds — is not, and a
/// percentage against it computes to `auto`.
fn definite_content_height(node: &LayoutNode) -> Option<f32> {
    let height = node.explicit_height?;
    Some(match node.box_sizing {
        // A border-box height names the outer edge, so the frame comes off to
        // leave the content box the percentage is a share of.
        crate::css::BoxSizing::BorderBox => {
            (height - node.padding[0] - node.padding[2] - node.border[0] - node.border[2]).max(0.0)
        }
        crate::css::BoxSizing::ContentBox => height,
    })
}

/// Turn each child's percentage height into pixels, where this box has a
/// definite height for them to be a percentage *of*.
///
/// `containing_height` is that height — the content box of whatever contains
/// these children. `None` means it is indefinite, and the percentages are left
/// alone: `auto` is the right answer, not zero.
///
/// This runs top-down, one level at a time, and writes into `explicit_height`,
/// which is what makes the next level down definite in turn. That chain is how
/// `html, body { height: 100% }` reaches the flex container inside it.
fn resolve_percentage_heights(parent: &mut LayoutNode, containing_height: Option<f32>) {
    let Some(available_height) = containing_height else {
        return;
    };
    for child in &mut parent.children {
        if let Some(fraction) = child.height_percent {
            child.explicit_height = Some((available_height * fraction).max(0.0));
        }
        if let Some(fraction) = child.min_height_percent {
            child.min_height = Some((available_height * fraction).max(0.0));
        }
        if let Some(fraction) = child.max_height_percent {
            child.max_height = Some((available_height * fraction).max(0.0));
        }
    }
}

/// Resolve the percentage heights of the document root's children against the
/// viewport.
///
/// The viewport is the initial containing block, and it is the one definite
/// height on the page that layout cannot work out for itself — every other
/// level inherits its definiteness from the level above. Called once by the
/// page pipeline before [`compute_layout`], because `html { height: 100% }`
/// has nothing else to measure against.
pub fn resolve_root_percentage_heights(root: &mut LayoutNode, viewport_height: f32) {
    resolve_percentage_heights(root, Some(viewport_height));
}

pub fn compute_layout(
    root: &mut LayoutNode,
    page_width: f32,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    let available_width = page_width
        - root.margin[3]
        - root.border[3]
        - root.padding[3]
        - root.padding[1]
        - root.border[1]
        - root.margin[1];

    let start_x = root.rect.x + root.padding[3] + root.border[3];
    let start_y = root.rect.y + root.padding[0] + root.border[0];

    let mut float_ctx = FloatContext::new();

    match root.display {
        DisplayType::Flex | DisplayType::InlineFlex => {
            compute_flex_children(root, start_x, start_y, available_width, 0, text_renderer);
        }
        DisplayType::Grid => {
            compute_grid_children(root, start_x, start_y, available_width, 0, text_renderer);
        }
        DisplayType::Table | DisplayType::InlineTable => {
            compute_table_children(root, start_x, start_y, available_width, 0, text_renderer);
        }
        _ => {
            compute_block_children(
                root,
                start_x,
                start_y,
                available_width,
                0,
                text_renderer,
                &mut float_ctx,
            );
        }
    }
}

/// Extract out-of-flow positioned children from the normal flow.
/// This must run after `build_layout_children` and before `compute_layout`.
///
/// `position: absolute` and `position: fixed` elements are removed from
/// `node.children` and stored in `node.absolute_children` so they don't
/// participate in block or flex layout. A fixed box that stayed in flow was
/// google.com's blank page: its hidden side drawer is `height: 100vh`, so it
/// ate a whole viewport of flow and pushed the logo and search box below the
/// fold.
pub fn extract_absolute_children(node: &mut LayoutNode) {
    // Collect absolute children by swapping them out (stable without drain_filter)
    let mut abs_children: Vec<LayoutNode> = Vec::new();
    let mut i = 0;
    while i < node.children.len() {
        if node.children[i].position.is_out_of_flow() {
            abs_children.push(node.children.remove(i));
        } else {
            i += 1;
        }
    }

    // Paint order among positioned siblings is by z-index, lowest first, with
    // document order breaking ties. `sort_by_key` is stable, so equal keys keep
    // their original order. `auto` participates as 0.
    //
    // This covers positioned siblings, which is what pages actually rely on;
    // full stacking contexts (where a positioned ancestor traps its subtree's
    // z-indices) are not modelled yet.
    abs_children.sort_by_key(|c| c.z_index.unwrap_or(0));

    node.absolute_children = abs_children;

    // Recurse into remaining (normal-flow) children
    for child in &mut node.children {
        extract_absolute_children(child);
    }
}

/// Apply relative positioning offsets after normal layout computation.
///
/// Relatively positioned elements stay in the normal flow but their rect is
/// shifted by the specified top/right/bottom/left offsets.
pub fn apply_relative_positioning(node: &mut LayoutNode) {
    for child in &mut node.children {
        if child.position == PositionType::Relative {
            let dx = child.offsets[3].unwrap_or(0.0) - child.offsets[1].unwrap_or(0.0); // left - right
            let dy = child.offsets[0].unwrap_or(0.0) - child.offsets[2].unwrap_or(0.0); // top - bottom
            child.rect.x += dx;
            child.rect.y += dy;
        }
        apply_relative_positioning(child);
    }

    // Also handle absolute children's descendants
    for abs_child in &mut node.absolute_children {
        if abs_child.position == PositionType::Relative {
            let dx = abs_child.offsets[3].unwrap_or(0.0) - abs_child.offsets[1].unwrap_or(0.0);
            let dy = abs_child.offsets[0].unwrap_or(0.0) - abs_child.offsets[2].unwrap_or(0.0);
            abs_child.rect.x += dx;
            abs_child.rect.y += dy;
        }
        apply_relative_positioning(abs_child);
    }
}

/// Compute positions for out-of-flow positioned children relative to the
/// containing block.
///
/// The `containing_block` rect defines the content box of the nearest ancestor with
/// `position != Static`. For static ancestors, it defaults to the initial containing block.
///
/// `viewport` is the window onto the page, in the page's own coordinates with
/// the origin at the top of the document. A `position: fixed` box ignores
/// `containing_block` and is measured against this instead — that is the only
/// thing that separates `fixed` from `absolute` at layout time. Painting is
/// what keeps it still while the page scrolls; see [`paint_stacking_context_in`].
pub fn compute_absolute_positions(
    node: &mut LayoutNode,
    containing_block: Rect,
    viewport: Rect,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    for abs_child in &mut node.absolute_children {
        let containing_block = if abs_child.position == PositionType::Fixed {
            viewport
        } else {
            containing_block
        };
        // A percentage inset is a fraction of the containing block, and this is
        // the first point at which there is one to take a fraction of.
        resolve_offset_percentages(abs_child, containing_block);

        // So is a percentage width. The four in-flow passes resolve these for
        // the children they lay out, and an absolute box is in none of them —
        // so `width: 100%` on one fell through to shrink-to-fit. That is the
        // 2px underline under ja.wikipedia.org's selected tab: it asks for the
        // full width of the link and was coming out empty.
        if let Some(fraction) = abs_child.width_percent {
            abs_child.explicit_width = Some((containing_block.width * fraction).max(0.0));
        }
        if let Some(fraction) = abs_child.min_width_percent {
            abs_child.min_width = Some((containing_block.width * fraction).max(0.0));
        }
        if let Some(fraction) = abs_child.max_width_percent {
            abs_child.max_width = Some((containing_block.width * fraction).max(0.0));
        }

        // An out-of-flow box's containing block is a box already laid out, so
        // its height is definite whatever it was made of — unlike an in-flow
        // parent, which may still be waiting on this child to find out how tall
        // it is. That is what lets `height: 100%` fill an overlay.
        if let Some(fraction) = abs_child.height_percent {
            abs_child.explicit_height = Some((containing_block.height * fraction).max(0.0));
        }
        if let Some(fraction) = abs_child.min_height_percent {
            abs_child.min_height = Some((containing_block.height * fraction).max(0.0));
        }
        if let Some(fraction) = abs_child.max_height_percent {
            abs_child.max_height = Some((containing_block.height * fraction).max(0.0));
        }

        // Position based on offsets relative to containing block's content box
        let x = containing_block.x + abs_child.offsets[3].unwrap_or(0.0); // left offset (index 3)
        let y = containing_block.y + abs_child.offsets[0].unwrap_or(0.0); // top offset (index 0)

        // Compute intrinsic dimensions for the absolute child
        let content_height = compute_block_height_inner(abs_child, 0, text_renderer);
        let total_height = content_height
            + abs_child.padding[0]
            + abs_child.padding[2]
            + abs_child.border[0]
            + abs_child.border[2];

        // Width, as a border box. A declared width wins; an intrinsic keyword
        // is measured against the box's own contents; otherwise the box
        // shrinks to fit and never grows past the block that contains it.
        let frame =
            abs_child.padding[1] + abs_child.padding[3] + abs_child.border[1] + abs_child.border[3];
        // Under `content-box` a declared width names the content alone, so the
        // frame goes back on to make a border box; under `border-box` it is
        // already one.
        let outer = |content: f32| match abs_child.box_sizing {
            crate::css::BoxSizing::BorderBox => content,
            crate::css::BoxSizing::ContentBox => content + frame,
        };
        let mut total_width = if let Some(kind) = abs_child.width_intrinsic {
            // The containing block caps `fit-content` and nothing else: a
            // dropdown panel is deliberately wider than the button it hangs
            // from, which is the whole reason the page asks for max-content.
            outer(intrinsic_width_for(
                abs_child,
                kind,
                containing_block.width,
                text_renderer,
            ))
        } else if let Some(w) = abs_child.explicit_width {
            outer(w)
        } else if abs_child.rect.width > 0.0 {
            abs_child.rect.width
        } else if abs_child.children.is_empty() {
            // Nothing inside: the box is its own padding and border.
            frame
        } else {
            // An absolute box with no width shrinks to fit, and never past the
            // block that contains it. This used to measure the *height* of the
            // content and use it as a width, so a menu came out one line-height
            // across and its text ran down the page.
            let fit = compute_shrink_to_fit_width(abs_child, 0, text_renderer);
            fit.min(containing_block.width)
        };
        if let Some(min_w) = abs_child.min_width {
            total_width = total_width.max(outer(min_w));
        }
        if let Some(max_w) = abs_child.max_width {
            total_width = total_width.min(outer(max_w));
        }
        total_width = total_width.max(0.0);

        // Handle right/bottom offsets (if set, they constrain the box differently)
        if abs_child.offsets[1].is_some() {
            // Right offset: x = containing_block.right - offset_right - total_width
            // We need to recompute width first
            let cb_right = containing_block.right();
            total_width = total_width.max(0.0);
            abs_child.rect.x = cb_right - abs_child.offsets[1].unwrap_or(0.0) - total_width;
        } else {
            abs_child.rect.x = x;
        }

        if abs_child.offsets[2].is_some() {
            // Bottom offset: y = containing_block.bottom - offset_bottom - total_height
            let cb_bottom = containing_block.bottom();
            abs_child.rect.height = total_height.max(0.0);
            abs_child.rect.y =
                cb_bottom - abs_child.offsets[2].unwrap_or(0.0) - abs_child.rect.height;
        } else {
            abs_child.rect.y = y;
            abs_child.rect.height = total_height.max(0.0);
        }

        abs_child.rect.width = total_width.max(0.0);
        clamp_height(abs_child);

        // Compute layout for the absolute child's normal-flow children
        let inner_width = (abs_child.rect.width
            - abs_child.padding[3]
            - abs_child.padding[1]
            - abs_child.border[3]
            - abs_child.border[1])
            .max(0.0);

        let inner_x = abs_child.rect.x + abs_child.padding[3] + abs_child.border[3];
        let inner_y = abs_child.rect.y + abs_child.padding[0] + abs_child.border[0];

        match abs_child.display {
            DisplayType::Flex | DisplayType::InlineFlex => {
                compute_flex_children(abs_child, inner_x, inner_y, inner_width, 0, text_renderer);
            }
            DisplayType::Grid => {
                compute_grid_children(abs_child, inner_x, inner_y, inner_width, 0, text_renderer);
            }
            DisplayType::Table | DisplayType::InlineTable => {
                compute_table_children(abs_child, inner_x, inner_y, inner_width, 0, text_renderer);
            }
            _ => {
                compute_block_children(
                    abs_child,
                    inner_x,
                    inner_y,
                    inner_width,
                    0,
                    text_renderer,
                    &mut FloatContext::new(),
                );
            }
        }

        // Apply relative positioning to descendants within the absolute child
        apply_relative_positioning(abs_child);

        // Recurse: compute absolute children of this absolute node
        let abs_content_box = Rect::new(
            abs_child.rect.x + abs_child.padding[3] + abs_child.border[3],
            abs_child.rect.y + abs_child.padding[0] + abs_child.border[0],
            (abs_child.rect.width
                - abs_child.padding[1]
                - abs_child.padding[3]
                - abs_child.border[1]
                - abs_child.border[3])
                .max(0.0),
            (abs_child.rect.height
                - abs_child.padding[0]
                - abs_child.padding[2]
                - abs_child.border[0]
                - abs_child.border[2])
                .max(0.0),
        );
        compute_absolute_positions(abs_child, abs_content_box, viewport, text_renderer);
    }

    // Walking only the absolute children meant an absolutely positioned box
    // anywhere inside ordinary content was never laid out at all: it kept the
    // empty rect it was built with and sat at the top-left corner of the page.
    // Every dropdown panel on a page is one of those.
    //
    // A positioned box is the containing block for the absolutes inside it;
    // anything else passes on the one it was given, which is what makes `top`
    // measure from the right ancestor.
    for child in &mut node.children {
        let inner = if is_positioned(child) {
            content_box_of(child)
        } else {
            containing_block
        };
        compute_absolute_positions(child, inner, viewport, text_renderer);
    }
}

/// Turn any percentage insets into pixels, now that there is a containing
/// block to measure them against.
///
/// The horizontal pair take their fraction of its width and the vertical pair
/// of its height, as CSS says — `top: 100%` puts a box's top edge on the bottom
/// edge of what contains it, which is how a menu hangs below its button.
fn resolve_offset_percentages(node: &mut LayoutNode, containing_block: Rect) {
    for side in 0..4 {
        let Some(fraction) = node.offset_percents[side] else {
            continue;
        };
        let basis = if side % 2 == 0 {
            containing_block.height
        } else {
            containing_block.width
        };
        node.offsets[side] = Some(fraction * basis);
    }
}

/// The area inside a box's border and padding.
fn content_box_of(node: &LayoutNode) -> Rect {
    Rect::new(
        node.rect.x + node.padding[3] + node.border[3],
        node.rect.y + node.padding[0] + node.border[0],
        (node.rect.width - node.padding[1] - node.padding[3] - node.border[1] - node.border[3])
            .max(0.0),
        (node.rect.height - node.padding[0] - node.padding[2] - node.border[0] - node.border[2])
            .max(0.0),
    )
}

/// Check if a child participates in the inline formatting context.
/// Text nodes (nodes with `text` set) and inline/inline-block elements do so.
fn is_inline_child(child: &LayoutNode) -> bool {
    child.is_line_break
        || child.text.is_some()
        || matches!(
            child.display,
            DisplayType::Inline | DisplayType::InlineBlock | DisplayType::InlineTable
        )
}

/// Check if a child is a block-level participant (flex/grid/table children are also block-level here).
fn is_block_child(child: &LayoutNode) -> bool {
    !is_inline_child(child)
        && matches!(
            child.display,
            DisplayType::Block
                | DisplayType::Flex
                | DisplayType::InlineFlex
                | DisplayType::Grid
                | DisplayType::Table
                | DisplayType::TableRowGroup
                | DisplayType::TableHeaderGroup
                | DisplayType::TableFooterGroup
                | DisplayType::TableRow
                | DisplayType::TableCell
                | DisplayType::TableCaption
                | DisplayType::TableColumn
                | DisplayType::TableColumnGroup
        )
}

/// Stack block-level children vertically, computing each child's rect.
/// Inline children (text nodes and inline elements) are grouped into an inline
/// formatting context: build_inline_boxes + break_into_lines + position.
fn compute_block_children(
    parent: &mut LayoutNode,
    parent_x: f32,
    parent_y: f32,
    available_width: f32,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
    float_ctx: &mut FloatContext,
) {
    if depth > MAX_LAYOUT_DEPTH {
        return;
    }
    resolve_percentage_widths(parent, available_width);
    resolve_percentage_heights(parent, definite_content_height(parent));
    resolve_intrinsic_widths(parent, available_width, text_renderer);

    // --- Separate children into block and inline runs ---
    // We process the children list and find contiguous runs of inline children.
    // Each run is laid out as an inline formatting context. Block children use
    // the traditional vertical stacking.

    // `parent_y` is the box's content top — every caller works it out before
    // calling, the same way `parent_x` is worked out. Adding the padding again
    // here pushed the content down by it and left nothing below the last
    // child, so a framed box's bottom padding was missing and its last line
    // ran into the border. The welcome panel's "Help for Non-Japanese
    // Speakers" was cut off along the bottom edge this way.
    let mut y = parent_y;
    let children_count = parent.children.len();
    let mut i = 0;

    while i < children_count {
        let child = &parent.children[i];

        if is_inline_child(child)
            || matches!(
                child.display,
                DisplayType::Inline | DisplayType::InlineBlock
            )
        {
            // Start of an inline run  Ecollect consecutive inline children
            let mut run_end = i;
            while run_end < children_count && is_inline_child(&parent.children[run_end]) {
                run_end += 1;
            }

            // Inline-level boxes that size themselves need real dimensions
            // before the line is measured. See size_self_sizing_inline_box.
            for j in i..run_end {
                size_self_sizing_inline_box(
                    &mut parent.children[j],
                    available_width,
                    depth,
                    text_renderer,
                );
            }

            // Build inline boxes from the run
            let inline_boxes = build_inline_boxes_from_slice(parent, &parent.children[i..run_end]);

            if !inline_boxes.is_empty() {
                // Break into lines
                let mut line_boxes = break_into_lines(
                    inline_boxes,
                    available_width,
                    text_renderer,
                    float_ctx,
                    parent_x,
                    y,
                    parent.line_height,
                );

                // Visual order first, then alignment: the shift is measured from
                // the line's edge, which reordering does not change.
                apply_bidi_reordering(&mut line_boxes, parent.direction);
                // Alignment is folded into the lines before anyone reads them,
                // so positioning and painting cannot disagree about it. `start`
                // and `end` mean opposite edges depending on direction.
                apply_line_alignment(
                    &mut line_boxes,
                    available_width,
                    parent.text_align.resolve(parent.direction),
                );

                // Position inline children within line boxes
                position_inline_children_in_lines(
                    &mut parent.children[i..run_end],
                    &line_boxes,
                    parent_x,
                    y,
                    available_width,
                );

                // Store line boxes on parent
                if parent.line_boxes.is_none() {
                    parent.line_boxes = Some(line_boxes.clone());
                } else if let Some(ref mut existing) = parent.line_boxes {
                    existing.extend(line_boxes.clone());
                }

                // Advance y past the inline content
                let mut inline_height = 0.0;
                for lb in &line_boxes {
                    let line_bottom = lb.y + lb.height;
                    if line_bottom > inline_height {
                        inline_height = line_bottom;
                    }
                }
                y += inline_height;

                // Only layout inline-block / inline-flex children as independent contexts.
                // For pure inline elements (span, a, img), their positions are already established.
                for j in i..run_end {
                    if !matches!(parent.children[j].display, DisplayType::Inline) {
                        let child_width = parent.children[j].rect.width;
                        compute_layout(&mut parent.children[j], child_width, text_renderer);
                    } else {
                        fn sync_inline_descendant_rects(node: &mut LayoutNode) {
                            let parent_rect = node.rect;
                            for child in &mut node.children {
                                child.rect.x = parent_rect.x;
                                child.rect.y = parent_rect.y;
                                sync_inline_descendant_rects(child);
                            }
                        }
                        sync_inline_descendant_rects(&mut parent.children[j]);
                    }
                }
            }

            i = run_end;
        } else if is_block_child(child) {
            let c = &parent.children[i];
            let is_float = c.float != FloatType::None;
            let clear_type = c.clear;

            // Apply clearance
            let clearance_y = float_ctx.get_clearance(clear_type);
            y = y.max(clearance_y);

            let establishes_bfc = is_float
                || c.overflow != Overflow::Visible
                || matches!(
                    c.display,
                    DisplayType::Flex
                        | DisplayType::Grid
                        | DisplayType::Table
                        | DisplayType::TableCell
                        | DisplayType::InlineTable
                );

            let child_content_height =
                compute_block_height_inner(&parent.children[i], depth + 1, text_renderer);
            let pad_top = c.padding[0];
            let pad_bottom = c.padding[2];
            let border_top = c.border[0];
            let border_bottom = c.border[2];
            let margin_bottom = c.margin[2];
            let margin_left = c.margin[3];
            let margin_right = c.margin[1];
            let border_left = c.border[3];
            let border_right = c.border[1];
            let pad_left = c.padding[3];
            let pad_right = c.padding[1];
            let child_display = c.display;

            let child_height =
                child_content_height + pad_top + pad_bottom + border_top + border_bottom;

            // A specified width is used as specified. CSS does not shrink it to
            // fit the containing block — the box overflows instead, and only
            // `max-width` may cut it down. Clamping it here made a box narrower
            // than the content sized from that same width, which is how a
            // Wikipedia image frame ended up narrower than the image in it.
            let mut child_width = match c.explicit_width {
                Some(ew) => ew,
                None => available_width - margin_left - margin_right,
            };

            if let Some(max_w) = c.max_width {
                child_width = child_width.min(max_w);
            }
            if let Some(min_w) = c.min_width {
                child_width = child_width.max(min_w);
            }

            let mut child_x = parent_x + margin_left;
            let mut child_y = y + c.margin[0];

            if c.margin_auto[3] && c.margin_auto[1] {
                // Horizontal centering via margin: 0 auto
                let free_space = (available_width - child_width).max(0.0);
                child_x = parent_x + free_space / 2.0;
            } else if c.margin_auto[3] {
                // margin-left: auto -> right-aligned
                let free_space = (available_width - child_width - margin_right).max(0.0);
                child_x = parent_x + free_space;
            } else if parent.text_align == crate::css::TextAlign::Center
                && child_width < available_width
                && !is_float
            {
                // Center text alignment for block/replaced children
                let free_space = (available_width - child_width).max(0.0);
                child_x = parent_x + free_space / 2.0;
            }

            if is_float {
                // Floating element: shrink to fit (if width is auto), position horizontally using FloatContext
                let shrink_w =
                    compute_shrink_to_fit_width(&parent.children[i], depth + 1, text_renderer);
                child_width =
                    c.explicit_width
                        .unwrap_or(if shrink_w > 0.0 { shrink_w } else { 200.0 });
                let (cx, cy) = float_ctx.get_float_position(
                    child_y,
                    child_width,
                    parent_x,
                    available_width,
                    c.float == FloatType::Left,
                );
                child_x = cx;
                child_y = cy;
            } else if establishes_bfc {
                // Normal block that establishes a new BFC: narrow its width to fit next to floats
                let (cx, cw) = float_ctx.get_line_constraints(
                    child_y,
                    child_height,
                    parent_x,
                    available_width,
                );
                child_x = cx + margin_left;
                // Only an auto width gives way to a float. A specified width
                // stays as specified and overflows if it must — narrowing it
                // here is what left an image frame narrower than its image.
                if c.explicit_width.is_none() {
                    child_width = (cw - margin_left - margin_right).min(child_width);
                }
            }

            parent.children[i].rect = Rect::new(child_x, child_y, child_width, child_height);

            // Recurse into block child's children.
            //
            // The rect is the child's *border* box: its margins are the space
            // outside it and were taken off `available_width` on the way in.
            // Taking them off again here handed every box with a horizontal
            // margin twice as little room as it has — a tab link inside an
            // `<li>` with `margin: 0 8px` came out 16px narrower than the text
            // it holds, and the underline under it that much too short.
            let inner_width =
                (parent.children[i].rect.width - border_left - border_right - pad_left - pad_right)
                    .max(0.0);
            let inner_x = parent.children[i].rect.x + pad_left + border_left;
            let inner_y = parent.children[i].rect.y + pad_top + border_top;

            let mut new_float_ctx = FloatContext::new();
            let pass_float_ctx = if establishes_bfc {
                &mut new_float_ctx
            } else {
                &mut *float_ctx
            };

            match child_display {
                DisplayType::Flex | DisplayType::InlineFlex => {
                    compute_flex_children(
                        &mut parent.children[i],
                        inner_x,
                        inner_y,
                        inner_width,
                        depth + 1,
                        text_renderer,
                    );
                }
                DisplayType::Grid => {
                    compute_grid_children(
                        &mut parent.children[i],
                        inner_x,
                        inner_y,
                        inner_width,
                        depth + 1,
                        text_renderer,
                    );
                }
                DisplayType::Table | DisplayType::InlineTable => {
                    compute_table_children(
                        &mut parent.children[i],
                        inner_x,
                        inner_y,
                        inner_width,
                        depth + 1,
                        text_renderer,
                    );
                }
                _ => {
                    compute_block_children(
                        &mut parent.children[i],
                        inner_x,
                        inner_y,
                        inner_width,
                        depth + 1,
                        text_renderer,
                        pass_float_ctx,
                    );
                }
            }

            clamp_height(&mut parent.children[i]);

            if is_float {
                // Add to float context
                let rect = parent.children[i].rect;
                if parent.children[i].float == FloatType::Left {
                    float_ctx.left_floats.push(rect);
                } else {
                    float_ctx.right_floats.push(rect);
                }
                // Do NOT advance y
            } else {
                y = parent.children[i].rect.bottom() + margin_bottom;
            }

            i += 1;
        } else {
            // display:none or unclassified  Eskip
            i += 1;
        }
    }

    // Update parent height based on content extent
    // Only overwrite height/width if they haven't been set by a parent flexbox layout pass.
    let content_height = (y - parent_y).max(0.0);
    let computed_total_height = content_height
        + parent.padding[0]
        + parent.border[0]
        + parent.padding[2]
        + parent.border[2];

    // Only set height if it's zero (not already set by flexbox parent)
    if parent.rect.height == 0.0 {
        parent.rect.height = computed_total_height;
    } else if parent.explicit_height.is_none() {
        // Use the larger of computed or existing height.
        //
        // Skipped when a height was declared: that height is the height, and
        // content taller than it overflows rather than pushing the box open —
        // which is the whole reason `overflow` exists. Growing to fit made the
        // `height: 1px` box of the visually-hidden idiom (`width: 1px;
        // height: 1px; overflow: hidden`) 98px tall, so the clip it handed its
        // text was 30px rather than 1px. The declared height itself was
        // already worked out by whoever sized this box; only the growth is
        // wrong.
        parent.rect.height = parent.rect.height.max(computed_total_height);
    }
    clamp_height(parent);

    // If width wasn't set, fill available width
    if parent.rect.width == 0.0 {
        parent.rect.width = available_width;
    }
}

/// Compute shrink-to-fit width for auto-width floats and inline blocks.
/// Give an inline-level box that sizes itself its width and height, before the
/// line it sits on is measured.
///
/// An `inline-block` has no width of its own until something works one out, but
/// inline box collection reads its rect, and line breaking floors an empty one
/// at a single pixel. The box then laid its own content out inside that pixel:
/// a Japanese caption came out one character per line — every CJK character is
/// its own break opportunity — on a line only one pixel tall, which the content
/// after it then overlapped.
///
/// The height is measured on a copy. The real layout cannot run yet, because it
/// needs the box's final position and line breaking has not chosen one — and
/// running it twice on the same node would append its line boxes twice.
fn size_self_sizing_inline_box(
    child: &mut LayoutNode,
    available_width: f32,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    if !matches!(
        child.display,
        DisplayType::InlineBlock | DisplayType::InlineFlex | DisplayType::InlineTable
    ) {
        // A replaced element carries its own intrinsic size, and a plain inline
        // box takes the size of the runs inside it.
        return;
    }
    if child.image_src.is_some() {
        return;
    }

    if child.rect.width <= 0.0 {
        let fit = compute_shrink_to_fit_width(child, depth + 1, text_renderer);
        // Shrink to fit, but never wider than the line it has to sit on.
        let mut width = child.explicit_width.unwrap_or(fit).min(available_width);
        if let Some(min_w) = child.min_width {
            width = width.max(min_w);
        }
        if let Some(max_w) = child.max_width {
            width = width.min(max_w);
        }
        child.rect.width = width.max(0.0);
    }

    if child.rect.height <= 0.0 {
        if let Some(height) = child.explicit_height {
            child.rect.height = height;
        } else if child.rect.width > 0.0 {
            let mut probe = child.clone();
            let probe_width = probe.rect.width;
            compute_layout(&mut probe, probe_width, text_renderer);
            child.rect.height = probe.rect.height;
        }
    }
    clamp_height(child);
}

/// Which of a box's two intrinsic widths to measure.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IntrinsicMode {
    /// The narrowest the box can be without its content spilling: every line
    /// broken at every opportunity the content offers.
    Min,
    /// The widest the box would like to be: lines broken only where the
    /// content itself forces a break.
    Max,
}

/// Measure the max-content width of a box — what `shrink-to-fit` asks for
/// before it is capped by the space available.
fn compute_shrink_to_fit_width(
    node: &LayoutNode,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
) -> f32 {
    measure_intrinsic_width(node, IntrinsicMode::Max, depth, text_renderer)
}

/// Measure one of a box's intrinsic widths, as a **border-box** figure.
///
/// Every branch returns a width that already includes the box's own padding
/// and border, and the walk over children adds only their margins. The two
/// used to disagree: a child measured itself with its padding and the parent
/// added the child's padding again, so a nested box counted its own frame
/// twice and every level of nesting made the overshoot worse.
fn measure_intrinsic_width(
    node: &LayoutNode,
    mode: IntrinsicMode,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
) -> f32 {
    if depth > MAX_LAYOUT_DEPTH {
        return 0.0;
    }
    let frame = node.padding[1] + node.padding[3] + node.border[1] + node.border[3];
    if let Some(w) = node.explicit_width {
        return match node.box_sizing {
            crate::css::BoxSizing::BorderBox => w,
            crate::css::BoxSizing::ContentBox => w + frame,
        };
    }
    if node.image_src.is_some() && node.rect.width > 0.0 {
        return node.rect.width + frame;
    }
    if let Some(ref text) = node.text {
        let transformed = node.text_style.transform.apply(text);
        let font = crate::css::font_stack_or_default(&node.font_family);
        let width = match mode {
            IntrinsicMode::Max => {
                text_renderer
                    .measure_styled(&transformed, node.font_size, font, node.text_style)
                    .0
            }
            // The narrowest line is the widest piece the breaker may not
            // split. Asking the breaker itself which pieces those are keeps
            // this in step with how the text actually wraps — a Japanese
            // caption has no spaces to split on, but breaks between almost
            // every character.
            IntrinsicMode::Min => {
                let mut widest = 0.0f32;
                for token in tokenize_text_for_line_breaking(&transformed) {
                    if let LineBreakToken::Text(piece) = token {
                        let (w, _) = text_renderer.measure_styled(
                            piece,
                            node.font_size,
                            font,
                            node.text_style,
                        );
                        widest = widest.max(w);
                    }
                }
                widest
            }
        };
        return width + frame;
    }
    // Children that share a line add up; children that stack take the widest.
    //
    // A row of flex items stands side by side, and so do inline boxes — both
    // were being measured with `max`, as though every child started its own
    // line. That left a menu bar as wide as its longest label, and the items
    // then shrank to fit inside it: three links in ja.wikipedia.org's header
    // came out 4, 26 and 9 pixels across, their text running down the page.
    let lays_children_in_a_row =
        matches!(node.display, DisplayType::Flex | DisplayType::InlineFlex)
            && matches!(
                node.flex_direction,
                FlexDirection::Row | FlexDirection::RowReverse
            );

    let mut widest = 0.0f32;
    let mut line_run = 0.0f32;
    let mut items = 0usize;
    for child in &node.children {
        let shares_the_line = lays_children_in_a_row || is_inline_child(child);
        let outer = if is_block_child(child) || is_inline_child(child) {
            measure_intrinsic_width(child, mode, depth + 1, text_renderer)
                + child.margin[1]
                + child.margin[3]
        } else {
            continue;
        };

        if shares_the_line {
            // At min-content every break opportunity is taken, so boxes on one
            // line no longer add up — the widest of them is the answer.
            if mode == IntrinsicMode::Min {
                widest = widest.max(outer);
            } else {
                line_run += outer;
                items += 1;
            }
        } else {
            // A block child ends whatever line was being built and stands alone.
            widest = widest.max(line_run).max(outer);
            line_run = 0.0;
            items = 0;
        }
    }
    if lays_children_in_a_row && mode == IntrinsicMode::Max {
        line_run += node.column_gap * items.saturating_sub(1) as f32;
    }
    let content_w = widest.max(line_run);

    content_w + node.padding[1] + node.padding[3] + node.border[1] + node.border[3]
}

/// Compute inner height contribution of a single node (content area only, no padding).
fn compute_block_height_inner(
    node: &LayoutNode,
    depth: usize,
    _text_renderer: &mut crate::render::text::TextRenderer,
) -> f32 {
    if depth > MAX_LAYOUT_DEPTH {
        return 0.0;
    }

    // A declared height is the height. This path only ever measured content, so
    // `height: 40px` on a block box did nothing at all and an empty spacer
    // collapsed to nothing, while the width beside it has always been honoured.
    //
    // Known gap: a box whose content is inline still takes its height from the
    // line boxes it ends up with, which are measured further down and write
    // over this. So a declared height sizes a box its content does not fill,
    // but does not yet cut one whose text overflows it.
    if let Some(height) = node.explicit_height {
        return match node.box_sizing {
            // The caller adds padding and border on top of what this returns,
            // so a border-box height has to give them back.
            crate::css::BoxSizing::BorderBox => {
                (height - node.padding[0] - node.padding[2] - node.border[0] - node.border[2])
                    .max(0.0)
            }
            crate::css::BoxSizing::ContentBox => height,
        };
    }

    // Children that stack add up; children that stand side by side take the
    // tallest. A row of flex items was being summed as though each began a new
    // line, which handed the flex layout a container far taller than its
    // content — and the flex layout then stretched its one line to fill it.
    // ja.wikipedia.org's header came out 141px instead of 96, with its logo
    // and search box floating apart inside it.
    let side_by_side = matches!(node.display, DisplayType::Flex | DisplayType::InlineFlex)
        && matches!(
            node.flex_direction,
            FlexDirection::Row | FlexDirection::RowReverse
        );

    let mut height = 0.0f32;
    // Inline children share a line, so a run of them is as tall as the tallest
    // — not as tall as all of them stacked. Summing gave `<div id="welcome">`
    // the height of its `<a>` plus the text beside it, 69px for a 38px line,
    // and this estimate is a floor the real layout only ever raises.
    let mut inline_run = 0.0f32;
    for child in &node.children {
        if is_inline_child(child) && !side_by_side {
            inline_run = inline_run.max(compute_inline_height(child));
            continue;
        }
        let outer = if is_block_child(child) {
            compute_block_height_inner(child, depth + 1, _text_renderer)
                + child.padding[0]
                + child.padding[2]
                + child.border[0]
                + child.border[2]
        } else if is_inline_child(child) {
            compute_inline_height(child)
        } else {
            continue;
        };
        if side_by_side {
            height = height.max(outer + child.margin[0] + child.margin[2]);
        } else {
            // A block ends whatever run of lines was being built.
            height += inline_run + outer;
            inline_run = 0.0;
        }
    }
    height += inline_run;
    // The content height alone. Every caller adds this box's own padding and
    // border on top — including the recursion above — and adding it here too
    // counted the frame twice, the same way the width measure used to.
    height
}

/// Compute the height of a block node (content + inner children).
/// Legacy wrapper for compatibility.
fn compute_block_height(node: &LayoutNode, depth: usize) -> f32 {
    let mut renderer = crate::render::text::TextRenderer::new();
    compute_block_height_inner(node, depth, &mut renderer)
}

/// Compute the height of an inline node (used as a line box).
/// Uses the estimated font-size * 1.2 as the line-height per CSS spec.
fn compute_inline_height(node: &LayoutNode) -> f32 {
    if let Some(ref text) = node.text {
        if is_collapsible_whitespace(text) {
            return 0.0;
        }
        let line_height = node.font_size * 1.2;
        return line_height + node.padding[0] + node.padding[2];
    }
    if node.image_src.is_some() {
        return node.rect.height + node.padding[0] + node.padding[2];
    }
    if !node.children.is_empty() {
        let mut max_h = 0.0f32;
        for c in &node.children {
            max_h = max_h.max(compute_inline_height(c));
        }
        return max_h + node.padding[0] + node.padding[2];
    }
    0.0
}

// ------ CSS Grid Layout ------

/// Helper: compute the min-content and max-content width of a layout node.
fn measure_item_content_widths(
    node: &LayoutNode,
    text_renderer: &mut crate::render::text::TextRenderer,
) -> (f32, f32) {
    if let Some(w) = node.explicit_width {
        return (w, w);
    }
    if let Some(ref text) = node.text {
        let text = node.text_style.transform.apply(text);
        // Measure the full text line
        let (max_content, _) =
            text_renderer.measure_styled(&text, node.font_size, &node.font_family, node.text_style);
        // Min-content is the longest word
        let mut min_content = 0.0f32;
        for word in text.split_whitespace() {
            let (word_width, _) = text_renderer.measure_styled(
                word,
                node.font_size,
                &node.font_family,
                node.text_style,
            );
            min_content = min_content.max(word_width);
        }
        if min_content == 0.0 {
            min_content = max_content;
        }
        return (min_content, max_content);
    }
    if node.image_src.is_some() && node.rect.width > 0.0 {
        return (node.rect.width, node.rect.width);
    }
    // If it has children, sum or max child widths
    if !node.children.is_empty() {
        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        for child in &node.children {
            let (c_min, c_max) = measure_item_content_widths(child, text_renderer);
            min_w = min_w.max(
                c_min + child.margin[1] + child.margin[3] + child.padding[1] + child.padding[3],
            );
            max_w +=
                c_max + child.margin[1] + child.margin[3] + child.padding[1] + child.padding[3];
        }
        return (min_w, max_w);
    }
    let default_w = node.rect.width.max(20.0);
    (default_w, default_w)
}

/// What one grid track resolves to once the content in it has been measured.
enum TrackSize {
    /// A definite width, taken out of the space before `fr` tracks share the rest.
    Fixed(f32),
    /// A share of whatever is left over.
    Flexible(f32),
}

/// Whether a track wants a share of the leftover space, looking through
/// `minmax()` to the track that actually decides.
fn track_carries_fr(track: &GridTrack) -> bool {
    match track {
        GridTrack::Fr(_) => true,
        GridTrack::MinMax(_, max) => track_carries_fr(max),
        _ => false,
    }
}

/// Size one track against the content measured for its column.
///
/// `minmax(a, b)` is sized as `b` and then floored at `a`, which is the whole
/// of what ja.wikipedia.org asks of it: `minmax(0, 1fr)` is a plain `1fr`, and
/// `minmax(0, 59.25rem)` is a column that may not grow past its maximum.
fn resolve_track_size(
    track: &GridTrack,
    min_content: f32,
    max_content: f32,
    has_fr: bool,
) -> TrackSize {
    match track {
        GridTrack::Fixed(w) => TrackSize::Fixed(*w),
        GridTrack::MinContent => TrackSize::Fixed(min_content.max(10.0)),
        GridTrack::MaxContent => TrackSize::Fixed(max_content.max(10.0)),
        GridTrack::FitContent(limit) => {
            TrackSize::Fixed(max_content.min(*limit).max(min_content).max(10.0))
        }
        GridTrack::Auto => {
            if has_fr {
                TrackSize::Fixed(max_content.max(min_content).max(10.0))
            } else {
                TrackSize::Flexible(1.0)
            }
        }
        GridTrack::Fr(f) => TrackSize::Flexible(*f),
        GridTrack::MinMax(min, max) => {
            match resolve_track_size(max, min_content, max_content, has_fr) {
                // A flexible maximum makes the whole track flexible; the
                // minimum is a floor the leftover share is held to later.
                TrackSize::Flexible(f) => TrackSize::Flexible(f),
                TrackSize::Fixed(w) => {
                    let floor = match resolve_track_size(min, min_content, max_content, has_fr) {
                        TrackSize::Fixed(m) => m,
                        TrackSize::Flexible(_) => 0.0,
                    };
                    TrackSize::Fixed(w.max(floor))
                }
            }
        }
    }
}

/// Where one item sits in the grid: its first row and column, and how many of
/// each it covers.
#[derive(Clone, Copy)]
struct GridPlacement {
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
}

/// Work out where each item goes.
///
/// An item that names an area is placed in it — that is the whole of Vector
/// 2022's skeleton, which puts the sidebar beside the article rather than
/// above it. Anything else falls back to filling cells in order, which is what
/// this engine did for everything before.
fn place_grid_items(parent: &LayoutNode, num_cols: usize) -> Vec<GridPlacement> {
    let areas = &parent.grid_areas;
    let mut next_auto = 0usize;
    parent
        .children
        .iter()
        .map(|child| {
            let named = child.grid_area.as_ref().and_then(|name| {
                let mut first: Option<(usize, usize)> = None;
                let mut last = (0usize, 0usize);
                for (r, row) in areas.iter().enumerate() {
                    for (c, cell) in row.iter().enumerate() {
                        if cell == name {
                            first.get_or_insert((r, c));
                            last = (r, c);
                        }
                    }
                }
                first.map(|(r, c)| GridPlacement {
                    row: r,
                    col: c,
                    row_span: last.0 + 1 - r,
                    col_span: last.1 + 1 - c,
                })
            });
            named.unwrap_or_else(|| {
                let slot = next_auto;
                next_auto += 1;
                GridPlacement {
                    row: slot / num_cols.max(1),
                    col: slot % num_cols.max(1),
                    row_span: 1,
                    col_span: 1,
                }
            })
        })
        .collect()
}

/// Move a box and everything under it down the page.
///
/// Grid rows cannot be sized until the items in them have been laid out, and
/// laying an item out fixes the position of its whole subtree. So the items go
/// down at a provisional place, are measured, and are then moved to the row
/// they belong to. Line boxes are stored relative to their own box and come
/// along without being touched.
fn translate_subtree(node: &mut LayoutNode, dy: f32) {
    if dy == 0.0 {
        return;
    }
    node.rect.y += dy;
    for child in node
        .children
        .iter_mut()
        .chain(node.absolute_children.iter_mut())
    {
        translate_subtree(child, dy);
    }
}

/// Layout grid children according to explicit column tracks.
/// If no explicit columns are defined, falls back to block layout.
fn compute_grid_children(
    parent: &mut LayoutNode,
    parent_x: f32,
    parent_y: f32,
    available_width: f32,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    if depth > MAX_LAYOUT_DEPTH {
        return;
    }
    resolve_percentage_widths(parent, available_width);
    resolve_percentage_heights(parent, definite_content_height(parent));
    resolve_intrinsic_widths(parent, available_width, text_renderer);

    let tracks = if parent.grid_columns.is_empty() {
        vec![crate::css::GridTrack::Fr(1.0)]
    } else {
        parent.grid_columns.clone()
    };

    // The named areas say how many columns there are when there are more of
    // them than the track list mentions.
    let area_cols = parent
        .grid_areas
        .iter()
        .map(|row| row.len())
        .max()
        .unwrap_or(0);
    let num_cols = tracks.len().max(area_cols).max(1);
    let child_count = parent.children.len();
    let placements = place_grid_items(parent, num_cols);

    // Step 1: Compute column widths based on GridTrack types (Fixed, MinContent, MaxContent, FitContent, Auto, Fr)
    let mut col_widths: Vec<f32> = vec![0.0; num_cols];
    let mut fr_total: f32 = 0.0;

    // Collect intrinsic min/max widths for each column from the items placed in it
    let mut col_min_content = vec![0.0f32; num_cols];
    let mut col_max_content = vec![0.0f32; num_cols];

    for idx in 0..child_count {
        // An item covering several columns says nothing about any one of them.
        if placements[idx].col_span != 1 {
            continue;
        }
        let col = placements[idx].col.min(num_cols - 1);
        let (min_w, max_w) = measure_item_content_widths(&parent.children[idx], text_renderer);
        col_min_content[col] = col_min_content[col].max(min_w);
        col_max_content[col] = col_max_content[col].max(max_w);
    }

    let mut non_fr_total: f32 = 0.0;
    let mut fr_indices = Vec::new();

    // If there are fr tracks, `auto` takes its content size; otherwise it
    // shares out the leftover space like `1fr`.
    let has_fr = tracks.iter().any(track_carries_fr);
    for i in 0..num_cols {
        // More columns than tracks: the extra ones share what is left.
        let track = tracks.get(i).unwrap_or(&GridTrack::Auto);
        match resolve_track_size(track, col_min_content[i], col_max_content[i], has_fr) {
            TrackSize::Fixed(w) => {
                col_widths[i] = w;
                non_fr_total += w;
            }
            TrackSize::Flexible(f) => {
                fr_total += f;
                fr_indices.push((i, f));
            }
        }
    }

    // Subtract gaps between columns from available width
    let gap_total = (num_cols as f32 - 1.0) * parent.grid_column_gap;
    let remaining = (available_width - non_fr_total - gap_total).max(0.0);

    // Distribute remaining space among fr tracks
    for &(col_idx, fr_weight) in &fr_indices {
        col_widths[col_idx] = if fr_total > 0.0 {
            (fr_weight / fr_total) * remaining
        } else {
            remaining / fr_indices.len().max(1) as f32
        }
        .max(0.0);
    }

    // Step 2: how many rows there are — from the named areas when there are
    // any, otherwise from how many cells the items filled.
    let num_rows = placements
        .iter()
        .map(|p| p.row + p.row_span)
        .max()
        .unwrap_or(0)
        .max(parent.grid_areas.len());

    // Step 3: lay every item out at its column, all of them starting at the
    // container's top edge, and see how tall each turns out.
    //
    // A row cannot be sized before the items in it are laid out, and laying an
    // item out fixes its whole subtree's position — so they go down at a
    // provisional place and are moved to their row afterwards. Sizing rows at
    // a flat 50px, as this did, is why ja.wikipedia.org's empty sidebar column
    // stood 50px tall and pushed the article down the page.
    let mut item_heights = vec![0.0f32; child_count];
    for idx in 0..child_count {
        let place = placements[idx];
        // Everything to the left of this item's first column, gaps included.
        let x = parent_x
            + col_widths
                .iter()
                .take(place.col.min(num_cols))
                .map(|w| w + parent.grid_column_gap)
                .sum::<f32>();
        // The columns it covers, with the gaps between them but not after.
        let spanned = (place.col + place.col_span).min(num_cols);
        let cell_width = col_widths[place.col.min(num_cols)..spanned]
            .iter()
            .sum::<f32>()
            + (spanned.saturating_sub(place.col + 1)) as f32 * parent.grid_column_gap;

        let parent_align = parent.text_align;
        let child = &mut parent.children[idx];
        if parent_align == crate::css::TextAlign::Center
            && child.text_align == crate::css::TextAlign::Start
        {
            child.text_align = crate::css::TextAlign::Center;
        }

        let item_w = child
            .explicit_width
            .or(child.max_width)
            .unwrap_or(cell_width)
            .min(cell_width);
        let mut item_x = x + child.margin[3];
        if parent_align == crate::css::TextAlign::Center
            || (child.margin_auto[3] && child.margin_auto[1])
        {
            let free = (cell_width - item_w).max(0.0);
            item_x = x + free / 2.0;
        }

        child.rect.x = item_x;
        child.rect.y = parent_y + child.margin[0];
        child.rect.width = item_w;
        // Zero unless the page said otherwise, so the item's own layout is
        // what decides — the row is sized from the answer.
        child.rect.height = child.explicit_height.unwrap_or(0.0);

        let inner_width =
            (item_w - child.border[3] - child.border[1] - child.padding[3] - child.padding[1])
                .max(0.0);
        let inner_x = child.rect.x + child.padding[3] + child.border[3];
        let inner_y = child.rect.y + child.padding[0] + child.border[0];

        match child.display {
            DisplayType::Flex | DisplayType::InlineFlex => {
                compute_flex_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                );
            }
            DisplayType::Grid => {
                compute_grid_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                );
            }
            DisplayType::Table | DisplayType::InlineTable => {
                compute_table_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                );
            }
            _ => {
                compute_block_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                    &mut FloatContext::new(),
                );
            }
        }
        clamp_height(child);
        item_heights[idx] = child.rect.height + child.margin[0] + child.margin[2];
    }

    // Step 4: size the rows. An item in one row sets that row's height; an
    // item across several only has to fit in the rows it covers.
    let mut row_heights = vec![0.0f32; num_rows];
    for idx in 0..child_count {
        let place = placements[idx];
        if place.row_span == 1 && place.row < num_rows {
            row_heights[place.row] = row_heights[place.row].max(item_heights[idx]);
        }
    }
    for idx in 0..child_count {
        let place = placements[idx];
        if place.row_span <= 1 || place.row >= num_rows {
            continue;
        }
        let last = (place.row + place.row_span - 1).min(num_rows - 1);
        let covered: f32 = (place.row..=last).map(|r| row_heights[r]).sum::<f32>()
            + (last - place.row) as f32 * parent.grid_row_gap;
        if item_heights[idx] > covered {
            row_heights[last] += item_heights[idx] - covered;
        }
    }
    // A declared row track is a floor under whatever the content came to.
    for (r, height) in row_heights.iter_mut().enumerate() {
        if let Some(GridTrack::Fixed(h)) = parent.grid_rows.get(r) {
            *height = height.max(*h);
        }
    }

    // Step 5: move each item from the top edge down to its row, and let it
    // fill the rows it covers so its background reaches the cell's edges.
    let row_offset = |row: usize| -> f32 {
        row_heights
            .iter()
            .take(row.min(num_rows))
            .map(|h| h + parent.grid_row_gap)
            .sum::<f32>()
    };
    for idx in 0..child_count {
        let place = placements[idx];
        let dy = row_offset(place.row);
        let last = (place.row + place.row_span).min(num_rows);
        let span_height: f32 = (place.row..last)
            .map(|r| row_heights[r] + parent.grid_row_gap)
            .sum::<f32>()
            - if last > place.row {
                parent.grid_row_gap
            } else {
                0.0
            };
        let child = &mut parent.children[idx];
        translate_subtree(child, dy);
        child.rect.height = child
            .rect
            .height
            .max(span_height - child.margin[0] - child.margin[2]);
    }

    // Step 6: the container is as tall as its rows.
    if num_rows > 0 {
        let total_width: f32 = col_widths.iter().sum::<f32>() + gap_total;
        let total_height: f32 = row_heights.iter().sum::<f32>()
            + (num_rows as f32 - 1.0).max(0.0) * parent.grid_row_gap;
        parent.rect.width = parent.rect.width.max(total_width);
        parent.rect.height = parent.rect.height.max(total_height);
        clamp_height(parent);
    }
}

// ------ Flexbox Layout ------

/// Compute the main-axis size of a flex item's content.
/// Used to resolve flex basis when no explicit value is set.
fn compute_flex_item_content_main_size(
    item: &LayoutNode,
    is_row: bool,
    text_renderer: &mut crate::render::text::TextRenderer,
) -> f32 {
    if item.rect.width > 0.0 && item.rect.height > 0.0 {
        // Item already has dimensions (e.g., from explicit width/height)
        return if is_row {
            item.rect.width
        } else {
            item.rect.height
        };
    }
    if is_row {
        // A row's main axis is horizontal, so the content size is a *width*:
        // shrink-to-fit, the same measure a float takes.
        //
        // This returned the item's *height* before, and the column branch
        // returned nothing at all — the two axes were the wrong way round. It
        // is why every auto-width item in a row came out as wide as it was
        // tall: ja.wikipedia.org's menu items measured 1px across, with their
        // labels wrapping one character per line.
        compute_shrink_to_fit_width(item, 0, text_renderer)
    } else {
        compute_block_height(item, 0)
            + item.padding[0]
            + item.padding[2]
            + item.border[0]
            + item.border[2]
    }
}

/// Compute the cross-axis size of a flex item.
fn compute_flex_cross_size(item: &LayoutNode) -> f32 {
    // The border box either way. Both callers want the size the item occupies
    // across the line — one adds the cross margins to it for packing, the other
    // writes it back as the item's height — and returning the content height in
    // one branch and the border box in the other made the two disagree by the
    // padding.
    if item.rect.height > 0.0 {
        return item.rect.height;
    }
    compute_block_height(item, 0)
        + item.padding[0]
        + item.padding[2]
        + item.border[0]
        + item.border[2]
}

/// Place a flex line's items across the line, per `align-items` / `align-self`.
///
/// `container_cross` is how tall the line is. `moved_after_layout` says whether
/// the items already hold a laid-out subtree — a line aligned before its
/// contents exist can simply be moved, but one aligned afterwards has to take
/// its descendants along.
fn align_items_in_line(
    parent: &mut LayoutNode,
    item_indices: &[usize],
    container_cross: f32,
    moved_after_layout: bool,
) {
    for &i in item_indices {
        let effective_align = match parent.children[i].align_self {
            Some(crate::css::AlignSelf::Auto) | None => match parent.align_items {
                AlignItems::Stretch => crate::css::AlignSelf::Stretch,
                AlignItems::FlexStart => crate::css::AlignSelf::FlexStart,
                AlignItems::FlexEnd => crate::css::AlignSelf::FlexEnd,
                AlignItems::Center => crate::css::AlignSelf::Center,
            },
            Some(s) => s,
        };

        let shift = |child: &mut LayoutNode, offset: f32| {
            if offset <= 0.0 {
                return;
            }
            if moved_after_layout {
                translate_subtree(child, offset);
            } else {
                child.rect.y += offset;
            }
        };

        match effective_align {
            crate::css::AlignSelf::Stretch => {
                let stretch_h =
                    (container_cross - parent.children[i].margin[0] - parent.children[i].margin[2])
                        .max(0.0);
                if matches!(parent.children[i].flex_basis, FlexBasis::Auto)
                    || parent.children[i].rect.height <= 0.0
                {
                    // Only stretch items without explicit height
                } else {
                    let current = parent.children[i].rect.height;
                    parent.children[i].rect.height = stretch_h.max(current);
                }
            }
            crate::css::AlignSelf::FlexStart | crate::css::AlignSelf::Auto => {} // already at top
            crate::css::AlignSelf::FlexEnd => {
                let offset = container_cross
                    - parent.children[i].rect.height
                    - parent.children[i].margin[0]
                    - parent.children[i].margin[2];
                shift(&mut parent.children[i], offset);
            }
            crate::css::AlignSelf::Center => {
                let used = parent.children[i].rect.height
                    + parent.children[i].margin[0]
                    + parent.children[i].margin[2];
                let offset = (container_cross - used) / 2.0;
                shift(&mut parent.children[i], offset);
            }
            crate::css::AlignSelf::Baseline => {
                // Baseline fallback to start for now
            }
        }
    }
}

/// Layout flex children according to CSS Flexbox spec (multi-line support).
fn compute_flex_children(
    parent: &mut LayoutNode,
    parent_x: f32,
    parent_y: f32,
    available_width: f32,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    if depth > MAX_LAYOUT_DEPTH {
        return;
    }
    resolve_percentage_widths(parent, available_width);
    resolve_percentage_heights(parent, definite_content_height(parent));
    resolve_intrinsic_widths(parent, available_width, text_renderer);

    let is_row = matches!(
        parent.flex_direction,
        FlexDirection::Row | FlexDirection::RowReverse
    );
    let is_reverse = matches!(
        parent.flex_direction,
        FlexDirection::RowReverse | FlexDirection::ColumnReverse
    );
    let is_wrap = matches!(parent.flex_wrap, FlexWrap::Wrap | FlexWrap::WrapReverse);
    let is_wrap_reverse = matches!(parent.flex_wrap, FlexWrap::WrapReverse);

    // Gap lookups: main-axis gap and cross-axis gap (between flex lines)
    let main_axis_gap = if is_row {
        parent.column_gap
    } else {
        parent.row_gap
    };
    let cross_axis_gap = if is_row {
        parent.row_gap
    } else {
        parent.column_gap
    };

    if parent.children.is_empty() {
        return;
    }

    // --- Step 1: Resolve flex basis for each item ---
    struct FlexItemState {
        basis: f32,
        main_margin: f32,
    }

    let mut states: Vec<FlexItemState> = Vec::with_capacity(parent.children.len());
    for child in &parent.children {
        let main_margin = if is_row {
            child.margin[3] + child.margin[1] // left + right
        } else {
            child.margin[0] + child.margin[2] // top + bottom
        };

        // A declared size stands in for the basis, but only the one along the
        // main axis: a column's main axis is vertical, so it is the height that
        // says how tall the item is, not the width.
        //
        // Taking the width either way is what stacked Amazon's navigation bar
        // 1565px apart — the width of the page, read as a height. The bar is
        // `flex-flow: column nowrap` with `height: 60px` on each row.
        let explicit_main = if is_row {
            child.explicit_width.map(|w| match child.box_sizing {
                BoxSizing::BorderBox => (w - child.padding[1] - child.padding[3]).max(0.0),
                BoxSizing::ContentBox => w,
            })
        } else {
            child.explicit_height.map(|h| match child.box_sizing {
                BoxSizing::BorderBox => (h - child.padding[0] - child.padding[2]).max(0.0),
                BoxSizing::ContentBox => h,
            })
        };

        let basis = match child.flex_basis {
            FlexBasis::Auto => {
                if let Some(explicit) = explicit_main {
                    explicit
                } else {
                    // Content-based sizing
                    if is_row && child.rect.width > 0.0 {
                        child.rect.width
                    } else if !is_row && child.rect.height > 0.0 {
                        child.rect.height
                    } else {
                        compute_flex_item_content_main_size(child, is_row, text_renderer)
                    }
                }
            }
            FlexBasis::Pixels(p) => p,
            FlexBasis::Percentage(frac) => {
                let available = if is_row {
                    available_width - child.margin[1] - child.margin[3]
                } else {
                    available_width - child.margin[0] - child.margin[2]
                };
                (available * frac).max(0.0)
            }
        };

        states.push(FlexItemState {
            basis: basis.max(0.0),
            main_margin,
        });
    }

    // --- Step 2: Compute cross-size for each item (needed for line packing) ---
    let cross_sizes: Vec<f32> = parent
        .children
        .iter()
        .map(|child| compute_flex_cross_size(child) + child.margin[0] + child.margin[2])
        .collect();

    // --- Step 3: Pack items into flex lines ---
    struct FlexLine {
        item_indices: Vec<usize>,
        cross_size: f32, // Max cross-axis size in this line
        /// Where the line's cross-axis edge was put in step 5.
        ///
        /// Only a wrapped row needs it, and only to move the line afterwards:
        /// `cross_size` is a guess until the items have been laid out, so the
        /// second and later lines start out in the wrong place.
        cross_start: f32,
    }

    // How much room the items are being packed into, along the main axis.
    //
    // A row's is the width it was handed. A column's is its height, which is
    // known ahead of the contents only when it was declared — otherwise the
    // container is as tall as whatever it ends up holding, and there is no
    // free space for `flex-grow` to share out. `None` says exactly that.
    //
    // This used to be `f32::MAX` for every column, standing for "unconstrained"
    // — and then went straight into the free-space subtraction below, so a
    // single `flex-grow: 1` item was handed the whole of `f32::MAX`. On
    // google.com that item is the block below the search box: it took an
    // infinite height, `<body>` took it in turn, and every box after it was
    // laid out at `y = f32::MAX`, where nothing is ever painted and no scroll
    // can reach.
    let container_main_size: Option<f32> = if is_row {
        Some(available_width)
    } else {
        definite_content_height(parent)
    };

    let mut lines: Vec<FlexLine> = Vec::new();
    let mut current_line_items: Vec<usize> = Vec::new();
    let mut current_line_main_used: f32 = 0.0; // Accumulated main-size including gaps
    let mut current_line_cross_size: f32 = 0.0;

    for (i, _child) in parent.children.iter().enumerate() {
        let item_main = states[i].basis + states[i].main_margin;
        let item_cross = cross_sizes[i];

        // How much main space would adding this item consume (including gap if not first)?
        let gap_cost = if current_line_items.is_empty() {
            0.0
        } else {
            main_axis_gap
        };
        let tentative_main = current_line_main_used + gap_cost + item_main;

        // Check if wrapping is needed: only when row direction, container is bounded, and item overflows
        if is_wrap
            && is_row
            && !current_line_items.is_empty()
            && container_main_size.is_some_and(|limit| tentative_main > limit)
        {
            // Flush current line
            lines.push(FlexLine {
                item_indices: std::mem::take(&mut current_line_items),
                cross_size: current_line_cross_size,
                cross_start: 0.0,
            });
            current_line_main_used = 0.0;
            current_line_cross_size = 0.0;

            // If the single item alone exceeds container, it still gets its own line (forced overflow)
        }

        let added_gap = if current_line_items.is_empty() {
            0.0
        } else {
            main_axis_gap
        };
        current_line_items.push(i);
        current_line_main_used += added_gap + item_main;
        current_line_cross_size = current_line_cross_size.max(item_cross);
    }

    // Flush remaining items as the last line
    if !current_line_items.is_empty() {
        lines.push(FlexLine {
            item_indices: current_line_items,
            cross_size: current_line_cross_size,
            cross_start: 0.0,
        });
    }

    // For single-line flex container, expand line cross size to fill parent container if parent has height
    if lines.len() == 1 {
        let parent_inner_cross = if is_row {
            (parent.rect.height
                - parent.padding[0]
                - parent.padding[2]
                - parent.border[0]
                - parent.border[2])
                .max(0.0)
        } else {
            (parent.rect.width
                - parent.padding[3]
                - parent.padding[1]
                - parent.border[3]
                - parent.border[1])
                .max(0.0)
        };
        if parent_inner_cross > lines[0].cross_size {
            lines[0].cross_size = parent_inner_cross;
        }
    }

    // --- Step 4: Per-line flex distribution (grow/shrink within each line) ---
    for line in &mut lines {
        let total_main_in_line: f32 = line
            .item_indices
            .iter()
            .map(|&i| states[i].basis + states[i].main_margin)
            .sum();

        // Gap total within this line
        let gap_count = if line.item_indices.len() > 1 {
            line.item_indices.len() - 1
        } else {
            0
        };
        let gap_total = main_axis_gap * gap_count as f32;

        // With no definite main size there is nothing to be free *of*: the
        // container takes the size of its contents, so the contents are already
        // exactly as big as it is.
        let free_space = match container_main_size {
            Some(size) => size - total_main_in_line - gap_total,
            None => 0.0,
        };

        // Distribute positive free space (flex-grow)
        if free_space > 0.0 {
            let total_grow: f32 = line
                .item_indices
                .iter()
                .map(|&i| parent.children[i].flex_grow)
                .filter(|&g| g > 0.0)
                .sum();

            if total_grow > 0.0 {
                for &i in &line.item_indices {
                    let child = &parent.children[i];
                    if child.flex_grow > 0.0 {
                        let share = free_space * (child.flex_grow / total_grow);
                        states[i].basis += share;
                    }
                }
            }
        }

        // Distribute negative free space (flex-shrink)
        // Skip shrinking for single-item lines: one item cannot share deficit with anyone,
        // so it should overflow the container rather than shrink to fill it.
        if free_space < 0.0 && line.item_indices.len() > 1 {
            let total_shrink_weight: f32 = line
                .item_indices
                .iter()
                .filter(|&&i| parent.children[i].flex_shrink > 0.0)
                .map(|&i| parent.children[i].flex_shrink * states[i].basis)
                .sum();

            if total_shrink_weight > 0.0 {
                for &i in &line.item_indices {
                    let child = &parent.children[i];
                    if child.flex_shrink > 0.0 {
                        let shrink_amount = (-free_space) * (child.flex_shrink * states[i].basis)
                            / total_shrink_weight;
                        states[i].basis = (states[i].basis - shrink_amount).max(0.0);
                    }
                }
            }
        }

        // Clamp to min-width / max-width constraints
        for &i in &line.item_indices {
            let child = &parent.children[i];
            let content_size = states[i].basis + states[i].main_margin;
            if let Some(min_w) = child.min_width {
                if content_size < min_w {
                    states[i].basis = (min_w - states[i].main_margin).max(0.0);
                }
            }
            if let Some(max_w) = child.max_width {
                if content_size > max_w {
                    states[i].basis = (max_w - states[i].main_margin).max(0.0);
                }
            }
        }
    }

    // --- Step 5: Position children by line ---
    // Which way each axis runs depends on the direction. A row's main axis is
    // horizontal and its lines stack downwards; a column's are the other way
    // round. Positioning every item the row way regardless is what laid a
    // column out sideways — its items marched across the page, each one moved
    // along by the height of the one before it.
    let mut current_cross_pos = if is_row { parent_y } else { parent_x };

    for line in &mut lines {
        line.cross_start = current_cross_pos;
        let mut current_main_pos = if !is_row {
            // A column's height is auto, so `column-reverse` has no bottom edge
            // to count back from and starts at the top like any other column.
            parent_y
        } else if is_reverse {
            parent_x + available_width // Start from right for row-reverse
        } else {
            parent_x
        };

        for &item_i in &line.item_indices {
            let child = &mut parent.children[item_i];
            // `basis` is the item's own main size throughout; its margins are
            // added to it wherever the line is measured. Taking them off again
            // here shrank every item that had one by the width of its own
            // margin — a 50px logo beside a 10px gap came out 40 wide.
            let main_content_size = states[item_i].basis.max(0.0);

            if is_row {
                // Row: main=horizontal, cross=vertical
                let cross_content = compute_flex_cross_size(child);
                child.rect.x = current_main_pos + child.margin[3];
                child.rect.y = current_cross_pos + child.margin[0];
                child.rect.width = main_content_size;
                // The box, not the box plus the room around it: a margin is
                // not part of what it measures.
                child.rect.height = cross_content;
            } else {
                // Column: main=vertical, cross=horizontal. The margins that
                // eat into the width are the horizontal ones — the main-axis
                // pair is top and bottom, which take nothing from it.
                let cross_margin = child.margin[1] + child.margin[3];
                let child_width = (available_width - cross_margin).max(0.0);
                child.rect.x = current_cross_pos + child.margin[3];
                child.rect.y = current_main_pos + child.margin[0];
                child.rect.width = child_width;
                child.rect.height = main_content_size;
            }

            let item_main_total = states[item_i].basis + states[item_i].main_margin;
            let step = item_main_total + main_axis_gap;
            if is_reverse {
                current_main_pos -= step;
            } else {
                current_main_pos += step;
            }
        }

        // Advance cross-axis for next line
        let line_cross_step = line.cross_size + cross_axis_gap;
        if is_wrap_reverse && is_row {
            current_cross_pos -= line_cross_step;
        } else {
            current_cross_pos += line_cross_step;
        }
    }

    // --- Step 6: Apply justify-content per line (main-axis distribution) ---
    for line in &lines {
        if is_row {
            let total_items_width: f32 = line
                .item_indices
                .iter()
                .map(|&i| {
                    parent.children[i].rect.width
                        + parent.children[i].margin[3]
                        + parent.children[i].margin[1]
                })
                .sum();
            // Row-only, so the main size is the width and always definite.
            let justify_space =
                (container_main_size.unwrap_or(available_width) - total_items_width).max(0.0);

            if justify_space > 0.0 {
                match parent.justify_content {
                    JustifyContent::FlexStart => {} // already at start
                    JustifyContent::FlexEnd => {
                        for &i in &line.item_indices {
                            parent.children[i].rect.x += justify_space;
                        }
                    }
                    JustifyContent::Center => {
                        let offset = justify_space / 2.0;
                        for &i in &line.item_indices {
                            parent.children[i].rect.x += offset;
                        }
                    }
                    JustifyContent::SpaceBetween => {
                        if line.item_indices.len() > 1 {
                            let gap = justify_space / (line.item_indices.len() - 1) as f32;
                            for (j, &i) in line.item_indices.iter().enumerate() {
                                parent.children[i].rect.x += gap * j as f32;
                            }
                        }
                    }
                    JustifyContent::SpaceAround => {
                        let n = line.item_indices.len();
                        if n > 0 {
                            let gap = justify_space / n as f32;
                            for (j, &i) in line.item_indices.iter().enumerate() {
                                parent.children[i].rect.x += gap * j as f32 + gap / 2.0;
                            }
                        }
                    }
                }
            }
        }
    }

    // --- Step 7: Apply align-items / align-self per line (cross-axis alignment within each line) ---
    //
    // A wrapped container is aligned in step 9b instead, once its items have
    // been laid out and the lines are the height they really are. Aligning
    // against the guess and again against the truth would move things twice.
    if is_row && lines.len() == 1 {
        for line in &lines {
            align_items_in_line(parent, &line.item_indices, line.cross_size, false);
        }
    }

    // --- Step 8: Apply align-content (cross-axis distribution of flex lines) ---
    // Distributes flex lines within the container's cross-axis when there's extra space.
    // For row direction, cross-axis = vertical; for column direction, cross-axis = horizontal.
    // Requires multiple lines and a non-zero parent height to have visible effect.
    if lines.len() > 1 || matches!(parent.align_content, AlignContent::Stretch) {
        let total_content_cross: f32 = {
            let line_cross_sum: f32 = lines.iter().map(|l| l.cross_size).sum();
            if lines.len() > 1 {
                line_cross_sum + cross_axis_gap * (lines.len() - 1) as f32
            } else {
                line_cross_sum
            }
        };

        // Parent's inner cross-size (content area after padding/border/margin)
        let parent_inner_cross = if is_row {
            let total_v =
                parent.padding[0] + parent.border[0] + parent.padding[2] + parent.border[2];
            (parent.rect.height - total_v).max(0.0)
        } else {
            let total_h =
                parent.padding[3] + parent.border[3] + parent.padding[1] + parent.border[1];
            (parent.rect.width - total_h).max(0.0)
        };

        // Excess space: when container is larger than the lines' total extent
        let excess = (parent_inner_cross - total_content_cross).max(0.0);

        if excess > 0.0 || matches!(parent.align_content, AlignContent::Stretch) {
            match parent.align_content {
                AlignContent::Normal => {}    // no-op
                AlignContent::FlexStart => {} // lines already at start
                AlignContent::FlexEnd => {
                    for child in &mut parent.children {
                        if is_row {
                            child.rect.y += excess;
                        } else {
                            child.rect.x += excess;
                        }
                    }
                }
                AlignContent::Center => {
                    let offset = excess / 2.0;
                    for child in &mut parent.children {
                        if is_row {
                            child.rect.y += offset;
                        } else {
                            child.rect.x += offset;
                        }
                    }
                }
                AlignContent::SpaceBetween => {
                    if lines.len() > 1 {
                        let extra_gap = excess / (lines.len() - 1) as f32;
                        let mut accumulated = 0.0;
                        for (_line_idx, line) in lines.iter().enumerate() {
                            let shift = accumulated * extra_gap;
                            for &i in &line.item_indices {
                                if is_row {
                                    parent.children[i].rect.y += shift;
                                } else {
                                    parent.children[i].rect.x += shift;
                                }
                            }
                            accumulated += 1.0;
                        }
                    }
                }
                AlignContent::SpaceAround => {
                    if lines.len() > 1 {
                        let extra_gap = excess / lines.len() as f32;
                        let mut accumulated = 0.5; // Half gap at start
                        for (_line_idx, line) in lines.iter().enumerate() {
                            let shift = accumulated * extra_gap;
                            for &i in &line.item_indices {
                                if is_row {
                                    parent.children[i].rect.y += shift;
                                } else {
                                    parent.children[i].rect.x += shift;
                                }
                            }
                            accumulated += 1.0;
                        }
                    }
                }
                AlignContent::Stretch => {
                    if lines.len() > 0 {
                        let stretch_per_line = excess / lines.len() as f32;
                        for line in &lines {
                            for &i in &line.item_indices {
                                if is_row {
                                    parent.children[i].rect.height += stretch_per_line;
                                } else {
                                    parent.children[i].rect.width += stretch_per_line;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // --- Step 9: Recurse into children ---
    for child in &mut parent.children {
        // The item's own margins are outside its rect and were already
        // accounted for when the line was packed — see the note in
        // `compute_block_children`.
        let inner_width = (child.rect.width
            - child.border[3]
            - child.border[1]
            - child.padding[3]
            - child.padding[1])
            .max(0.0);

        let inner_x = child.rect.x + child.padding[3] + child.border[3];
        let inner_y = child.rect.y + child.padding[0] + child.border[0];

        match child.display {
            DisplayType::Flex | DisplayType::InlineFlex => {
                compute_flex_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                );
            }
            DisplayType::Grid => {
                compute_grid_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                );
            }
            DisplayType::Table | DisplayType::InlineTable => {
                compute_table_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                );
            }
            _ => {
                compute_block_children(
                    child,
                    inner_x,
                    inner_y,
                    inner_width,
                    depth + 1,
                    text_renderer,
                    &mut FloatContext::new(),
                );
            }
        }
        clamp_height(child);
    }

    // --- Step 9b: Re-stack wrapped lines, now that the items have a real height ---
    //
    // A line is as tall as its tallest item, and an item's height is not known
    // until its own contents have been laid out — which only happened in step
    // 9. Until then all there was to go on was `compute_flex_cross_size`, an
    // estimate made from the item's own box.
    //
    // On a search results page the estimate is far too small: every card was
    // measured at a couple of hundred pixels, so each row of results was
    // placed a couple of hundred pixels below the last, and the rows landed on
    // top of each other. Amazon's results overlapped by more than half a card.
    //
    // A single line never needed this — its cross size is the container's, not
    // its items' — so only a wrapped one is touched, and the common case is
    // left exactly as it was.
    if is_row && lines.len() > 1 {
        // The first line keeps its place; the walk from there is the same one
        // step 5 made, only with the sizes it should have had.
        let mut cross_pos = lines[0].cross_start;

        for line in &mut lines {
            line.cross_size = line
                .item_indices
                .iter()
                .map(|&i| {
                    let child = &parent.children[i];
                    child.rect.height + child.margin[0] + child.margin[2]
                })
                .fold(0.0f32, f32::max);

            let delta = cross_pos - line.cross_start;
            if delta != 0.0 {
                for &i in &line.item_indices {
                    // The whole subtree moves: an item's descendants were laid
                    // out at absolute coordinates while it sat in the wrong
                    // place, and they have to come with it.
                    translate_subtree(&mut parent.children[i], delta);
                }
                line.cross_start = cross_pos;
            }

            let step = line.cross_size + cross_axis_gap;
            if is_wrap_reverse {
                cross_pos -= step;
            } else {
                cross_pos += step;
            }
        }

        for line in &lines {
            align_items_in_line(parent, &line.item_indices, line.cross_size, true);
        }
    }

    // --- Step 9c: Re-stack a column whose items were only ever estimated ---
    //
    // A column's main axis is vertical, so an item's main size is its height —
    // and, unless it declared one, that is another guess made before the item
    // had any contents. When the column has no height of its own there is no
    // free space to hand out either, so the guess is the whole answer and
    // every item below the first inherits its error.
    //
    // Amazon's navigation is the case in hand: `#nav-main` was guessed at 984
    // pixels tall and laid out at 39, so everything under it sat 945 pixels too
    // low and the header claimed a thousand pixels of the page.
    //
    // A column with a declared height is left alone: there the sizes came from
    // `flex-grow` and `flex-shrink` sharing out real free space, which is an
    // answer rather than a guess.
    if !is_row && !is_reverse && container_main_size.is_none() {
        let mut main_pos = parent_y;
        for child in &mut parent.children {
            let desired = main_pos + child.margin[0];
            translate_subtree(child, desired - child.rect.y);
            main_pos += child.rect.height + child.margin[0] + child.margin[2] + main_axis_gap;
        }
    }

    // --- Step 10: Update parent height based on all children extent ---
    let mut min_child_y = f32::MAX;
    let mut max_child_bottom = parent_y;
    for child in &parent.children {
        // A child's outer edges are its box less its top margin and plus its
        // bottom one. Adding the top margin instead put the outer edge inside
        // the box, which is the wrong direction.
        let top = child.rect.y - child.margin[0];
        let bottom = child.rect.bottom() + child.margin[2];
        if top < min_child_y {
            min_child_y = top;
        }
        if bottom > max_child_bottom {
            max_child_bottom = bottom;
        }
    }

    // If wrap-reverse caused negative y positions, shift all children up
    if min_child_y < parent_y {
        let shift = parent_y - min_child_y;
        for child in &mut parent.children {
            child.rect.y += shift;
        }
        max_child_bottom += shift;
    }

    // Measured from the container's own content edge rather than from its
    // topmost child: a child pushed down — by alignment, or by a taller one
    // beside it — still stands on the space above it, and a container measured
    // from the child down comes out shorter than what it holds.
    let content_height = (max_child_bottom - parent_y).max(0.0);
    parent.rect.height = content_height
        + parent.padding[0]
        + parent.border[0]
        + parent.padding[2]
        + parent.border[2];
    clamp_height(parent);
}

/// Check if a string contains only collapsible whitespace characters.
fn is_collapsible_whitespace(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c == ' ' || c == '\t' || c == '\n' || c == '\r')
}

/// Build inline boxes from the children of a block container.
///
/// Collects consecutive text nodes and inline elements into [`InlineBox`] entries:
/// - Text nodes with non-whitespace content become [`InlineBox::Text`].
/// - Whitespace-only text nodes become [`InlineBox::Whitespace`] with `collapsible: true`.
/// - Inline element children become [`InlineBox::Element`].
///
/// Dimensions (`width`, `height`, `baseline_offset`) are set to `0.0` here and
/// filled in during line-breaking (Step A3/A4) when text measurement occurs.
/// The styling an inline run inherits from the block container it sits in.
///
/// Text nodes carry no style of their own, so every property a run needs to be
/// measured and painted has to travel down from the nearest styled ancestor.
#[derive(Debug, Clone)]
struct InlineStyleContext {
    color: Option<[u8; 4]>,
    font_size: f32,
    font_family: String,
    dom_id: Option<u32>,
    interaction: InteractionType,
    text_style: crate::css::TextStyleFlags,
}

impl InlineStyleContext {
    /// The context seen by the children of `parent`.
    fn from_parent(parent: &LayoutNode) -> Self {
        Self {
            color: parent.color,
            font_size: if parent.font_size > 0.0 {
                parent.font_size
            } else {
                16.0
            },
            font_family: crate::css::font_stack_or_default(&parent.font_family).to_string(),
            dom_id: parent.dom_node_id,
            interaction: parent.interaction_type,
            text_style: parent.text_style,
        }
    }

    /// Fold `child`'s own declarations over the inherited ones.
    fn inherited_by(&self, child: &LayoutNode) -> Self {
        Self {
            color: child.color.or(self.color),
            font_size: if child.font_size > 0.0 {
                child.font_size
            } else {
                self.font_size
            },
            font_family: if child.font_family.trim().is_empty() {
                self.font_family.clone()
            } else {
                child.font_family.clone()
            },
            dom_id: child.dom_node_id.or(self.dom_id),
            interaction: if child.interaction_type != InteractionType::None {
                child.interaction_type
            } else {
                self.interaction
            },
            text_style: child.text_style.merged_with(self.text_style),
        }
    }
}

fn collect_inline_boxes_recursive(
    child: &LayoutNode,
    child_idx: usize,
    inherited: &InlineStyleContext,
    boxes: &mut Vec<InlineBox>,
) {
    let ctx = inherited.inherited_by(child);
    let InlineStyleContext {
        color,
        font_size,
        ref font_family,
        dom_id,
        interaction,
        text_style,
    } = ctx;

    if child.is_line_break {
        boxes.push(InlineBox::LineBreak);
        return;
    }

    // A replaced box takes room on the line and draws its own content inside
    // itself. Reading its text as a run would lay the control's own value out
    // across the line beside it.
    if child.replaced {
        boxes.push(InlineBox::Element {
            child_index: child_idx,
            width: child.explicit_width.unwrap_or(child.rect.width),
            height: clamped_height(child, child.explicit_height.unwrap_or(child.rect.height)),
            baseline_offset: 0.0,
            dom_node_id: dom_id,
            interaction_type: interaction,
        });
        return;
    }

    if let Some(ref text) = child.text {
        if is_collapsible_whitespace(text) {
            boxes.push(InlineBox::Whitespace {
                collapsible: true,
                width: 0.0,
            });
        } else {
            boxes.push(InlineBox::Text {
                // `text-transform` is applied here, before the run is measured,
                // so wrapping accounts for the transformed text.
                text: text_style.transform.apply(text).into_owned(),
                width: 0.0,
                color,
                font_size,
                font_family: font_family.clone(),
                dom_node_id: dom_id,
                interaction_type: interaction,
                text_style,
            });
        }
    } else if child.image_src.is_some() || matches!(child.display, DisplayType::InlineBlock) {
        let w = child.explicit_width.unwrap_or(child.rect.width);
        let h = clamped_height(child, child.explicit_height.unwrap_or(child.rect.height));
        boxes.push(InlineBox::Element {
            child_index: child_idx,
            width: w,
            height: h,
            baseline_offset: 0.0,
            dom_node_id: dom_id,
            interaction_type: interaction,
        });
    } else if matches!(child.display, DisplayType::Inline) {
        if !child.children.is_empty() {
            for nested in &child.children {
                collect_inline_boxes_recursive(nested, child_idx, &ctx, boxes);
            }
        } else {
            let w = child.explicit_width.unwrap_or(child.rect.width);
            let h = clamped_height(child, child.explicit_height.unwrap_or(child.rect.height));
            boxes.push(InlineBox::Element {
                child_index: child_idx,
                width: w,
                height: h,
                baseline_offset: 0.0,
                dom_node_id: dom_id,
                interaction_type: interaction,
            });
        }
    }
}

/// Build inline boxes from the children of a block container.
fn build_inline_boxes(parent: &LayoutNode, children: &[LayoutNode]) -> Vec<InlineBox> {
    let mut boxes = Vec::new();
    let ctx = InlineStyleContext::from_parent(parent);

    for (idx, child) in children.iter().enumerate() {
        collect_inline_boxes_recursive(child, idx, &ctx, &mut boxes);
    }

    boxes
}

/// Build inline boxes from a specific slice of children (for inline runs within compute_block_children).
/// Like `build_inline_boxes` but indices are relative to the slice start.
fn build_inline_boxes_from_slice(parent: &LayoutNode, children: &[LayoutNode]) -> Vec<InlineBox> {
    let mut boxes = Vec::new();
    let ctx = InlineStyleContext::from_parent(parent);

    for (idx, child) in children.iter().enumerate() {
        collect_inline_boxes_recursive(child, idx, &ctx, &mut boxes);
    }

    boxes
}

/// The width a line box occupies.
fn line_box_width(line: &LineBox) -> f32 {
    line.boxes
        .iter()
        .map(|b| match b {
            InlineBox::Text { width, .. } => *width,
            InlineBox::Element { width, .. } => *width,
            InlineBox::Whitespace { width, .. } => *width,
            InlineBox::LineBreak => 0.0,
        })
        .sum()
}

/// The direction a character forces on the text around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StrongDirection {
    /// Latin, Cyrillic, CJK — anything read left to right.
    Ltr,
    /// Hebrew, Arabic, Syriac, Thaana and the Arabic presentation forms.
    Rtl,
    /// Digits, punctuation, spaces: they take the direction around them.
    Neutral,
}

/// Classify a character's bidirectional strength.
///
/// A range check rather than a full Unicode property table: it covers the
/// right-to-left scripts in the Basic Multilingual Plane, which is what
/// documents actually contain.
fn strong_direction(c: char) -> StrongDirection {
    match c {
        // Hebrew, Arabic, Syriac, Thaana, N'Ko, Samaritan, Mandaic
        '\u{0590}'..='\u{05FF}'
        | '\u{0600}'..='\u{07BF}'
        | '\u{0800}'..='\u{085F}'
        | '\u{FB1D}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}' => StrongDirection::Rtl,
        // Explicit marks
        '\u{200F}' | '\u{061C}' => StrongDirection::Rtl,
        '\u{200E}' => StrongDirection::Ltr,
        c if c.is_alphabetic() => StrongDirection::Ltr,
        _ => StrongDirection::Neutral,
    }
}

/// The embedding level of one inline run.
///
/// Runs whose direction matches the paragraph keep the base level; runs of the
/// opposite direction go one level deeper, which is what makes rule L2 reverse
/// exactly them.
fn run_level(text: Option<&str>, base: u8) -> u8 {
    let Some(text) = text else {
        return base;
    };
    let direction = text
        .chars()
        .map(strong_direction)
        .find(|d| *d != StrongDirection::Neutral);

    match (direction, base % 2) {
        // Neutral runs (spaces, digit-only runs) stay at the base level.
        (None, _) => base,
        (Some(StrongDirection::Ltr), 0) | (Some(StrongDirection::Rtl), 1) => base,
        _ => base + 1,
    }
}

/// Reorder a line's inline boxes from logical order into visual order.
///
/// This is rule L2 of the Unicode bidirectional algorithm: from the highest
/// embedding level down to the lowest odd level, reverse every contiguous run
/// of boxes at or above that level. Applied at run granularity rather than per
/// character, which is the granularity line breaking already produced — a
/// single run's own glyphs are ordered by the shaper.
fn reorder_line_visually(boxes: &mut Vec<InlineBox>, base_level: u8) {
    let levels: Vec<u8> = boxes
        .iter()
        .map(|b| match b {
            InlineBox::Text { text, .. } => run_level(Some(text), base_level),
            _ => base_level,
        })
        .collect();

    let Some(&max_level) = levels.iter().max() else {
        return;
    };
    // Nothing to do for an all-left-to-right line, which is the common case.
    if max_level == 0 {
        return;
    }
    let lowest_odd = levels
        .iter()
        .copied()
        .filter(|l| l % 2 == 1)
        .min()
        .unwrap_or(max_level + 1);

    let mut order: Vec<usize> = (0..boxes.len()).collect();
    let mut level = max_level;
    while level >= lowest_odd {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= level {
                let start = i;
                while i < order.len() && levels[order[i]] >= level {
                    i += 1;
                }
                order[start..i].reverse();
            } else {
                i += 1;
            }
        }
        if level == 0 {
            break;
        }
        level -= 1;
    }

    let mut reordered: Vec<Option<InlineBox>> = boxes.drain(..).map(Some).collect();
    for index in order {
        if let Some(item) = reordered[index].take() {
            boxes.push(item);
        }
    }
}

/// Put every line of a block into visual order for its base direction.
fn apply_bidi_reordering(line_boxes: &mut [LineBox], direction: crate::css::Direction) {
    let base_level = direction.base_level();
    for line in line_boxes.iter_mut() {
        reorder_line_visually(&mut line.boxes, base_level);
    }
}

/// Fold `text-align` into each line's own x offset.
///
/// The shift has to live on the line rather than being applied by one consumer,
/// because two of them read the same line boxes: the pass that positions inline
/// child elements, and the text collection that paints the runs. Applying it in
/// only one of those is why `text-align: right` moved a nested `<img>` but left
/// the text where it was.
fn apply_line_alignment(
    line_boxes: &mut [LineBox],
    available_width: f32,
    text_align: crate::css::TextAlign,
) {
    use crate::css::TextAlign;
    if matches!(text_align, TextAlign::Left | TextAlign::Justify) {
        return;
    }
    for line in line_boxes.iter_mut() {
        let free = (available_width - line_box_width(line)).max(0.0);
        line.x += match text_align {
            TextAlign::Center => free / 2.0,
            TextAlign::Right => free,
            _ => 0.0,
        };
    }
}

/// Collect rect positions from line boxes back into LayoutNode children.
///
/// Walks the line boxes and for each inline box updates the corresponding
/// LayoutNode child's `rect` to reflect its position within the line.
/// Text nodes get positioned at the line top with line-height extent.
/// Inline elements are baseline-aligned.
fn position_inline_children_in_lines(
    children: &mut [LayoutNode],
    line_boxes: &[LineBox],
    parent_x: f32,
    line_area_y: f32,
    _available_width: f32,
) {
    // First pass: collect positions for all children based on inline box data.
    // We track a child_idx that walks through the children slice matching
    // text/whitespace children to their corresponding InlineBox entries.
    // Element boxes carry explicit child_index for direct mapping.

    // Build a position map: child_index -> (x, y, width, height)
    let mut positions: Vec<(usize, f32, f32, f32, f32)> = Vec::new();
    let mut text_child_idx: usize = 0;

    for line in line_boxes {
        let _baseline_y = line.baseline_y;
        let line_top = line.y;

        // `line.x` already carries the alignment shift; see apply_line_alignment.
        let mut x_offset = parent_x
            + line.x
            + if children.is_empty() {
                0.0
            } else {
                children[0].margin[3]
            };

        for box_item in &line.boxes {
            match box_item {
                InlineBox::Text {
                    width, font_size, ..
                } => {
                    // Map this text box to the corresponding text child. A
                    // replaced box has text of its own but puts an element on
                    // the line rather than a run, so it is not a candidate —
                    // matching one here handed a field the size of somebody
                    // else's words.
                    while text_child_idx < children.len() {
                        if children[text_child_idx].text.is_some()
                            && !children[text_child_idx].replaced
                        {
                            let line_h = *font_size * 1.2;
                            positions.push((
                                text_child_idx,
                                x_offset,
                                line_top + line_area_y,
                                *width,
                                line_h,
                            ));
                            text_child_idx += 1;
                            break;
                        } else {
                            // Skip non-text children (inline elements) for text mapping
                            text_child_idx += 1;
                        }
                    }
                    x_offset += *width;
                }
                InlineBox::Element {
                    child_index,
                    width,
                    height,
                    ..
                } => {
                    if *child_index < children.len() {
                        let elem_y = line_top + line_area_y;
                        positions.push((
                            *child_index,
                            x_offset,
                            elem_y,
                            (*width).max(1.0),
                            (*height).max(1.0),
                        ));
                    }
                    x_offset += *width;
                }
                InlineBox::Whitespace { width, .. } => {
                    // Whitespace maps to text-only children that have whitespace text
                    while text_child_idx < children.len() {
                        if let Some(ref t) = children[text_child_idx].text {
                            if is_collapsible_whitespace(t) {
                                positions.push((
                                    text_child_idx,
                                    x_offset,
                                    line_top + line_area_y,
                                    *width,
                                    0.0,
                                ));
                                text_child_idx += 1;
                                break;
                            }
                        }
                        text_child_idx += 1;
                    }
                    x_offset += *width;
                }
                InlineBox::LineBreak => {}
            }
        }
    }

    // Apply collected positions to children (mutable access, no borrow conflict)
    for &(idx, px, py, pw, ph) in &positions {
        if idx < children.len() {
            children[idx].rect.x = px;
            children[idx].rect.y = py;
            if pw > 0.0 {
                children[idx].rect.width = pw;
            }
            if ph > 0.0 {
                children[idx].rect.height = ph;
            }
        }
    }
}

/// The layout rect of a DOM node, if it has one.
///
/// Absolutely positioned boxes are searched too: they were lifted out of the
/// normal flow, so a caller looking for an element by id would otherwise miss
/// anything positioned.
pub fn find_layout_rect_by_dom_id(node: &LayoutNode, dom_id: u32) -> Option<Rect> {
    find_layout_box_by_dom_id(node, dom_id).map(|found| found.rect)
}

/// The box one DOM node was laid out into.
///
/// [`find_layout_rect_by_dom_id`] answers with the rectangle alone, which is
/// all most callers want. Anything drawing a frame *around* the box needs its
/// `border-radius` as well — a square ring around a capsule reads as a bug.
pub fn find_layout_box_by_dom_id(node: &LayoutNode, dom_id: u32) -> Option<&LayoutNode> {
    if node.dom_node_id == Some(dom_id) {
        return Some(node);
    }
    for child in node.children.iter().chain(node.absolute_children.iter()) {
        if let Some(found) = find_layout_box_by_dom_id(child, dom_id) {
            return Some(found);
        }
    }
    None
}

/// Every `<select>` box in the tree, for drawing its drop arrow.
pub fn collect_select_boxes(node: &LayoutNode) -> Vec<Rect> {
    let mut out = Vec::new();
    collect_select_boxes_inner(node, &mut out);
    out
}

fn collect_select_boxes_inner(node: &LayoutNode, out: &mut Vec<Rect>) {
    if matches!(node.display, DisplayType::None) {
        return;
    }
    if node.interaction_type == InteractionType::Select
        && node.visibility.is_painted()
        && node.rect.width > 0.0
        && node.rect.height > 0.0
    {
        out.push(node.rect);
    }
    for child in node.children.iter().chain(node.absolute_children.iter()) {
        collect_select_boxes_inner(child, out);
    }
}

/// The `<option>` elements of a `<select>`, as (dom id, label, selected).
///
/// Options nested in an `<optgroup>` are included; the group label itself is
/// not selectable and is left out.
pub fn select_options<N, F>(select: &N, get_node: F) -> Vec<(u32, String, bool)>
where
    N: LayoutDomNode,
    F: Copy + Fn(u32) -> Option<N>,
{
    let mut options = Vec::new();
    collect_select_options(select, get_node, &mut options, 0);
    options
}

fn collect_select_options<N, F>(
    node: &N,
    get_node: F,
    out: &mut Vec<(u32, String, bool)>,
    depth: usize,
) where
    N: LayoutDomNode,
    F: Copy + Fn(u32) -> Option<N>,
{
    // `<select>` nesting is at most select > optgroup > option; the guard is
    // only here so malformed markup cannot recurse forever.
    if depth > 4 {
        return;
    }
    for child_id in node.children_ids() {
        let Some(child) = get_node(child_id) else {
            continue;
        };
        match child.tag_name().to_lowercase().as_str() {
            "option" => {
                // An option's label is its child text node — `text_content`
                // answers for text nodes only, so the element itself has none.
                let label = child
                    .get_attr("label")
                    .unwrap_or_else(|| descendant_text(&child, get_node, 0));
                let selected = child.get_attr("selected").is_some();
                out.push((child_id, label.trim().to_string(), selected));
            }
            "optgroup" => collect_select_options(&child, get_node, out, depth + 1),
            _ => {}
        }
    }
}

/// Concatenate the text of a node's descendants.
fn descendant_text<N, F>(node: &N, get_node: F, depth: usize) -> String
where
    N: LayoutDomNode,
    F: Copy + Fn(u32) -> Option<N>,
{
    if depth > 8 {
        return String::new();
    }
    let mut text = node.text_content().unwrap_or_default().to_string();
    for child_id in node.children_ids() {
        if let Some(child) = get_node(child_id) {
            text.push_str(&descendant_text(&child, get_node, depth + 1));
        }
    }
    text
}

/// The label a closed `<select>` shows.
///
/// The explicitly selected option, or the first one — which is what a browser
/// shows for a `<select>` with no `selected` attribute anywhere.
pub fn selected_option_label(options: &[(u32, String, bool)]) -> Option<String> {
    options
        .iter()
        .find(|(_, _, selected)| *selected)
        .or_else(|| options.first())
        .map(|(_, label, _)| label.clone())
}

/// Put a list item's marker at the front of its content.
///
/// The marker is an ordinary inline text box, so it is measured, coloured and
/// painted by the same machinery as the item's own words — nothing downstream
/// has to know it is a marker.
///
/// Where it ends up is the difference between the two `list-style-position`
/// values. `inside` is done here and needs nothing else: the marker is the
/// first thing on the line and the text follows it. `outside` is finished after
/// layout by [`place_list_markers`], which pulls the first line left by exactly
/// the width of the marker and the gap after it, so the marker lands in the
/// space the list's padding left for it and the item's text starts on the
/// content edge like every wrapped line below it.
fn attach_list_marker(item: &mut LayoutNode, style: &ComputedValues, ordinal: i32) {
    let kind = style.list_style_type.unwrap_or_default();
    let Some(text) = kind.marker_text(ordinal) else {
        return;
    };

    let font_size = item.font_size;
    let font_family = item.font_family.clone();
    let color = item.color;
    let text_style = item.text_style;
    let dom_node_id = item.dom_node_id;
    let outside =
        style.list_style_position.unwrap_or_default() == crate::css::ListStylePosition::Outside;
    let item = marker_host(item);

    let mut marker =
        LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Inline);
    marker.text = Some(text);
    marker.color = color;
    marker.font_size = font_size;
    marker.font_family = font_family.clone();
    marker.dom_node_id = dom_node_id;

    // The gap is its own box rather than a space in the marker's text: a
    // trailing space would be collapsed away, and the width of the two
    // together is what the outside pass has to measure.
    let mut gap = LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Inline);
    gap.text = Some(" ".to_string());
    gap.font_size = font_size;
    gap.font_family = font_family.clone();

    // An item whose own text was flattened onto it needs that text in a box of
    // its own first, or the marker would have nothing to sit in front of.
    if let Some(own_text) = item.text.take() {
        let mut text_box =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Inline);
        text_box.text = Some(own_text);
        text_box.color = color;
        text_box.font_size = font_size;
        text_box.font_family = font_family;
        text_box.text_style = text_style;
        text_box.dom_node_id = dom_node_id;
        item.children.insert(0, text_box);
    }

    item.children.insert(0, gap);
    item.children.insert(0, marker);
    item.outside_marker = outside;
}

/// The box whose first line the marker belongs on.
///
/// Usually the item itself. An item built out of blocks — a `<li>` holding a
/// `<p>` — has no line of its own for the marker to join, and putting it there
/// anyway would make a line above the paragraph and push the whole item down by
/// its height. The marker goes on the first line of the first block instead,
/// which is where a reader expects to see it and where the item's text begins.
fn marker_host(item: &mut LayoutNode) -> &mut LayoutNode {
    let descend = item.children.first().is_some_and(|first| {
        matches!(first.display, DisplayType::Block)
            && first.position == PositionType::Static
            && first.float == FloatType::None
            && first.text.is_none()
    });
    if descend {
        // Recursing rather than looping: the first block may itself be built
        // out of blocks, and the line the marker wants is the first one that
        // actually exists.
        return marker_host(item.children.first_mut().expect("checked above"));
    }
    item
}

/// Pull every outside marker out of its item's text and into the margin.
///
/// Run after the lines are laid out, because that is when the marker's width is
/// known — it is a measured text box like any other, and nothing before
/// line breaking knows how wide a bullet or a two-digit number comes out.
///
/// Only the first line moves. The lines below it are the item's text wrapping,
/// and they line up under the content edge rather than under the marker.
pub fn place_list_markers(node: &mut LayoutNode) {
    if node.outside_marker
        && let Some(lines) = node.line_boxes.as_mut()
        && let Some(first) = lines.first_mut()
    {
        // The marker and its gap are the first two boxes on the line, in the
        // order they were put there.
        let lead: f32 = first.boxes.iter().take(2).map(inline_box_width).sum();
        first.x -= lead;
    }
    for child in node.children.iter_mut() {
        place_list_markers(child);
    }
    for child in node.absolute_children.iter_mut() {
        place_list_markers(child);
    }
}

/// Work out where every inline box on the page is actually drawn.
///
/// Run after the lines are laid out, because that is what an inline box's
/// position is. Only boxes that paint something are measured — for the rest
/// there would be nothing to do with the answer.
pub fn place_inline_fragments(node: &mut LayoutNode) {
    if node.line_boxes.is_some() {
        let base_x = node.rect.x + node.padding[3] + node.border[3];
        let base_y = node.rect.y + node.padding[0] + node.border[0];

        // The lines are borrowed while they are read and the boxes are what
        // gets written, so every answer is worked out before any is stored.
        // A box is named by the path to it rather than by a reference, which
        // is what lets the two halves happen one after the other.
        let mut paths = Vec::new();
        let mut measured: Vec<(Vec<usize>, Vec<Rect>)> = Vec::new();
        {
            let lines = node.line_boxes.as_ref().expect("checked above");
            collect_painting_inlines(node, &mut Vec::new(), &mut paths);
            for path in paths {
                let Some(inline) = box_at_path(node, &path) else {
                    continue;
                };
                let mut ids = rustc_hash::FxHashSet::default();
                subtree_dom_ids(inline, &mut ids);
                if ids.is_empty() {
                    continue;
                }
                let rects = fragments_in_lines(lines, base_x, base_y, &ids);
                if !rects.is_empty() {
                    measured.push((path, rects));
                }
            }
        }
        for (path, rects) in measured {
            if let Some(inline) = box_at_path_mut(node, &path) {
                inline.inline_fragments = rects;
            }
        }
    }

    for child in node.children.iter_mut() {
        place_inline_fragments(child);
    }
    for child in node.absolute_children.iter_mut() {
        place_inline_fragments(child);
    }
}

/// The paths to the inline boxes inside this one that have something to paint.
///
/// The walk stops at a box with lines of its own: what is inside that one
/// belongs to its lines, not to the ones being measured here.
fn collect_painting_inlines(node: &LayoutNode, path: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
    for (i, child) in node.children.iter().enumerate() {
        if child.line_boxes.is_some() || !matches!(child.display, DisplayType::Inline) {
            continue;
        }
        let paints = child.background_color.is_some()
            || child.background_image.is_some()
            || child.mask_image.is_some()
            || (0..4).any(|side| child.border[side] > 0.0 && child.border_style[side].is_visible());
        path.push(i);
        // A box with a rect of its own is painted from that rect, the ordinary
        // way; this is only for the ones that have none.
        if paints && child.rect.width < 2.0 {
            out.push(path.clone());
        }
        collect_painting_inlines(child, path, out);
        path.pop();
    }
}

fn box_at_path<'a>(node: &'a LayoutNode, path: &[usize]) -> Option<&'a LayoutNode> {
    let mut current = node;
    for &step in path {
        current = current.children.get(step)?;
    }
    Some(current)
}

fn box_at_path_mut<'a>(node: &'a mut LayoutNode, path: &[usize]) -> Option<&'a mut LayoutNode> {
    let mut current = node;
    for &step in path {
        current = current.children.get_mut(step)?;
    }
    Some(current)
}

/// Every DOM node the runs of this box could be attributed to.
///
/// A run carries the id of the innermost element it came from, so a `<span>`
/// holding a `<b>` never sees its own id on the run — it has to recognise its
/// descendants' ids as its own.
fn subtree_dom_ids(node: &LayoutNode, out: &mut rustc_hash::FxHashSet<u32>) {
    if let Some(id) = node.dom_node_id {
        out.insert(id);
    }
    for child in &node.children {
        subtree_dom_ids(child, out);
    }
}

/// The runs belonging to one box, gathered into a rectangle per line.
///
/// A space between two of its words carries no element of its own, so it is
/// held back rather than ending the run — a highlight over "two words" is one
/// mark, not two with a gap where the space was. A space that turns out to be
/// the last thing before somebody else's text is left outside.
fn fragments_in_lines(
    lines: &[LineBox],
    base_x: f32,
    base_y: f32,
    ids: &rustc_hash::FxHashSet<u32>,
) -> Vec<Rect> {
    let mut rects = Vec::new();
    for line in lines {
        let mut x = base_x + line.x;
        let mut start: Option<f32> = None;
        let mut run_end = x;

        for item in &line.boxes {
            let width = inline_box_width(item);
            match inline_box_dom_id(item) {
                Some(id) if ids.contains(&id) => {
                    if start.is_none() {
                        start = Some(x);
                    }
                    run_end = x + width;
                }
                Some(_) => {
                    if let Some(from) = start.take() {
                        push_fragment(
                            &mut rects,
                            from,
                            base_y + line.y,
                            run_end - from,
                            line.height,
                        );
                    }
                }
                // Whitespace and line breaks belong to nobody; they neither
                // start a run nor end one.
                None => {}
            }
            x += width;
        }
        if let Some(from) = start {
            push_fragment(
                &mut rects,
                from,
                base_y + line.y,
                run_end - from,
                line.height,
            );
        }
    }
    rects
}

/// Keep a fragment if there is anything of it to see.
fn push_fragment(rects: &mut Vec<Rect>, x: f32, y: f32, width: f32, height: f32) {
    if width > 0.0 && height > 0.0 {
        rects.push(Rect::new(x, y, width, height));
    }
}

/// Which element a run on a line came from.
fn inline_box_dom_id(item: &InlineBox) -> Option<u32> {
    match item {
        InlineBox::Text { dom_node_id, .. } => *dom_node_id,
        InlineBox::Element { dom_node_id, .. } => *dom_node_id,
        InlineBox::Whitespace { .. } | InlineBox::LineBreak => None,
    }
}

/// How much room one inline box takes along the line.
fn inline_box_width(box_item: &InlineBox) -> f32 {
    match box_item {
        InlineBox::Text { width, .. } => *width,
        InlineBox::Element { width, .. } => *width,
        InlineBox::Whitespace { width, .. } => *width,
        InlineBox::LineBreak => 0.0,
    }
}

/// A control that is either on or off: a checkbox or a radio button.
///
/// Both are drawn rather than written — a tick and a dot are shapes, and
/// spelling them with characters leaves them at the mercy of whether the
/// system font covers that code point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToggleState {
    pub kind: ToggleKind,
    pub checked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleKind {
    /// One box, on or off by itself.
    Checkbox,
    /// One of a set, where turning this one on turns the others off.
    Radio,
}

/// Every checkbox and radio button in the tree, with the box to draw it in.
pub fn collect_toggle_boxes(node: &LayoutNode) -> Vec<(Rect, ToggleState)> {
    let mut out = Vec::new();
    collect_toggle_boxes_inner(node, &mut out);
    out
}

fn collect_toggle_boxes_inner(node: &LayoutNode, out: &mut Vec<(Rect, ToggleState)>) {
    if matches!(node.display, DisplayType::None) {
        return;
    }
    if let Some(state) = node.toggle
        && node.visibility.is_painted()
        && node.rect.width > 0.0
        && node.rect.height > 0.0
    {
        out.push((node.rect, state));
    }
    for child in node.children.iter().chain(node.absolute_children.iter()) {
        collect_toggle_boxes_inner(child, out);
    }
}

/// The colour a field's placeholder is drawn in.
///
/// Grey rather than the field's own colour: the text is a prompt, not something
/// the reader typed, and a page that has not styled `::placeholder` still
/// expects the two to look different.
const PLACEHOLDER_COLOR: [u8; 4] = [117, 117, 117, 255];

/// How big a checkbox or radio button is when the page does not say.
const TOGGLE_SIZE: f32 = 13.0;

/// What a password is drawn as, one per character typed.
///
/// The bullet browsers use, rather than an asterisk: it is what the reader
/// expects to see, and it does not look like a wildcard.
const PASSWORD_BULLET: &str = "\u{2022}";

/// Whether this element is a password field, whose value must never be drawn.
fn is_password_field<N: LayoutDomNode>(node: &N) -> bool {
    node.tag_name().to_ascii_lowercase() == "input"
        && node
            .get_attr("type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("password"))
}

/// Which kind of toggle an `<input type>` names, if it names one.
fn toggle_kind(input_type: &str) -> Option<ToggleKind> {
    match input_type.trim().to_ascii_lowercase().as_str() {
        "checkbox" => Some(ToggleKind::Checkbox),
        "radio" => Some(ToggleKind::Radio),
        _ => None,
    }
}

/// Apply the intrinsic text and default size of a form control.
///
/// Shared by both layout-building paths so the controls cannot drift apart
/// between them.
fn apply_form_control_defaults<N, F>(tag: &str, node: &N, layout_node: &mut LayoutNode, get_node: F)
where
    N: LayoutDomNode,
    F: Copy + Fn(u32) -> Option<N>,
{
    if matches!(tag, "input" | "textarea" | "select") {
        layout_node.replaced = true;
    }
    // A checkbox or a radio is a small square of its own, and has no text: the
    // `value` on one is what gets submitted, not what is drawn.
    if tag == "input"
        && let Some(kind) = node.get_attr("type").and_then(|t| toggle_kind(&t))
    {
        layout_node.toggle = Some(ToggleState {
            kind,
            checked: node.get_attr("checked").is_some(),
        });
        if layout_node.explicit_width.is_none() {
            layout_node.explicit_width = Some(TOGGLE_SIZE);
            layout_node.rect.width = TOGGLE_SIZE;
        }
        if layout_node.explicit_height.is_none() {
            layout_node.explicit_height = Some(TOGGLE_SIZE);
            layout_node.rect.height = TOGGLE_SIZE;
        }
        return;
    }

    match tag {
        "input" | "textarea" => {
            // A value is the reader's own text; a placeholder is the page
            // telling them what to put there, and is drawn muted so the two are
            // not mistaken for each other.
            let value = node.get_attr("value").filter(|v| !v.is_empty());
            let placeholder = node.get_attr("placeholder").filter(|p| !p.is_empty());
            // A password is the one value that must not be drawn. It was, in
            // full, on every sign-in page — which is what the field's whole
            // purpose is to prevent.
            let value = value.map(|v| {
                if is_password_field(node) {
                    PASSWORD_BULLET.repeat(v.chars().count())
                } else {
                    v
                }
            });
            match (value, placeholder) {
                (Some(value), _) => layout_node.text = Some(value),
                (None, Some(hint)) => {
                    layout_node.text = Some(hint);
                    layout_node.color = Some(PLACEHOLDER_COLOR);
                }
                (None, None) => {}
            }
            if layout_node.explicit_width.is_none() {
                let default_w = if tag == "textarea" { 240.0 } else { 160.0 };
                layout_node.explicit_width = Some(default_w);
                layout_node.rect.width = default_w;
            }
            if layout_node.explicit_height.is_none() {
                let default_h = if tag == "textarea" { 36.0 } else { 24.0 };
                layout_node.explicit_height = Some(default_h);
                layout_node.rect.height = default_h;
            }
        }
        "select" => {
            // The control shows one option; the rest are data. `<option>` is
            // `display: none` in the UA sheet, so nothing else paints them.
            let options = select_options(node, get_node);
            if let Some(label) = selected_option_label(&options) {
                if !label.is_empty() {
                    layout_node.text = Some(label);
                }
            }
            if layout_node.explicit_height.is_none() {
                layout_node.explicit_height = Some(24.0);
                layout_node.rect.height = 24.0;
            }
            // A browser sizes a select to its widest option so the box does not
            // resize as the choice changes. We size to the selected label —
            // shrink-to-fit measures that — with a floor so a short or empty
            // option still looks like a control.
            if layout_node.explicit_width.is_none() {
                layout_node.min_width = Some(layout_node.min_width.unwrap_or(0.0).max(64.0));
            }
        }
        "button" => {
            if layout_node.explicit_height.is_none() {
                layout_node.explicit_height = Some(24.0);
                layout_node.rect.height = 24.0;
            }
        }
        "br" => layout_node.is_line_break = true,
        _ => {}
    }
}

/// The CSS default size of an embedded document.
const FRAME_DEFAULT_SIZE: (f32, f32) = (300.0, 150.0);

/// Set up an `<iframe>`, `<object>` or `<embed>` as embedded content.
///
/// All three are replaced elements of a fixed size that hold something the
/// parent document does not own. An `<object>` or `<embed>` pointing at a
/// picture is a picture — that is what the elements were for before `<img>`
/// took over — so it goes through the image pipeline; anything else is treated
/// as a document and gets a browsing context of its own.
fn apply_frame_defaults<N: LayoutDomNode>(
    tag: &str,
    node: &N,
    layout_node: &mut LayoutNode,
    child_styles: &ComputedValues,
) {
    let source = match tag {
        "iframe" => node.get_attr("src"),
        // `<object>` names its resource with `data`, `<embed>` with `src`.
        "object" => node.get_attr("data"),
        "embed" => node.get_attr("src"),
        _ => return,
    };

    let declared_type = node.get_attr("type").unwrap_or_default();
    let source = source.filter(|src| !src.trim().is_empty());
    if let Some(src) = source {
        if tag != "iframe" && looks_like_an_image(&src, &declared_type) {
            layout_node.image_src = Some(src);
        } else {
            layout_node.frame_src = Some(src);
        }
    }

    let attr_px = |name: &str| {
        node.get_attr(name)
            .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
    };
    let width = child_styles
        .width
        .or_else(|| attr_px("width"))
        .unwrap_or(FRAME_DEFAULT_SIZE.0);
    let height = child_styles
        .height
        .or_else(|| attr_px("height"))
        .unwrap_or(FRAME_DEFAULT_SIZE.1);

    layout_node.rect.width = width;
    layout_node.rect.height = height;
    layout_node.explicit_width = Some(width);
    layout_node.explicit_height = Some(height);
}

/// Whether an `<object>` or `<embed>` is pointing at a picture.
fn looks_like_an_image(src: &str, declared_type: &str) -> bool {
    if declared_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("image/")
    {
        return true;
    }
    let path = src
        .split(['?', '#'])
        .next()
        .unwrap_or(src)
        .to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".ico",
    ]
    .iter()
    .any(|extension| path.ends_with(extension))
}

/// Give a `<canvas>` the size it declares.
///
/// The `width` and `height` attributes are the size of the bitmap, and — unless
/// CSS says otherwise — the size of the box as well. Their defaults, 300 by
/// 150, are the ones the HTML spec names.
fn apply_canvas_defaults<N: LayoutDomNode>(
    tag: &str,
    node: &N,
    layout_node: &mut LayoutNode,
    child_styles: &ComputedValues,
) {
    if tag != "canvas" {
        return;
    }
    layout_node.is_canvas = true;

    let attr_px = |name: &str| {
        node.get_attr(name)
            .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
    };
    let width = child_styles
        .width
        .or_else(|| attr_px("width"))
        .unwrap_or(300.0);
    let height = child_styles
        .height
        .or_else(|| attr_px("height"))
        .unwrap_or(150.0);

    layout_node.rect.width = width;
    layout_node.rect.height = height;
    layout_node.explicit_width = Some(width);
    layout_node.explicit_height = Some(height);
}

/// The CSS default width and height of a `<video>`, and of an `<audio>` control.
const VIDEO_DEFAULT_SIZE: (f32, f32) = (300.0, 150.0);
const AUDIO_CONTROL_SIZE: (f32, f32) = (300.0, 54.0);

/// Apply the size and the poster frame of a `<video>` or `<audio>`.
///
/// Nothing here decodes a stream. What a media element contributes to the page
/// is a box of a known size, the poster frame if the markup names one, and the
/// controls the reader expects to see — and those are the parts a layout engine
/// is answerable for. Playback is a separate problem, and a page that reserves
/// the right space for a player it cannot run still reads correctly.
fn apply_media_defaults<N: LayoutDomNode>(
    tag: &str,
    node: &N,
    layout_node: &mut LayoutNode,
    child_styles: &ComputedValues,
) {
    let kind = match tag {
        "video" => MediaKind::Video,
        "audio" => MediaKind::Audio,
        _ => return,
    };
    layout_node.media = Some(kind);
    layout_node.media_controls = node.get_attr("controls").is_some();

    // An `<audio>` with no controls has nothing to show, so it takes no space —
    // which is what browsers do rather than leaving a blank strip in the flow.
    if kind == MediaKind::Audio && !layout_node.media_controls {
        layout_node.display = DisplayType::None;
        return;
    }

    // The poster goes through the ordinary image pipeline: it is fetched,
    // cached and painted exactly like an `<img>`.
    if kind == MediaKind::Video {
        if let Some(poster) = node.get_attr("poster")
            && !poster.trim().is_empty()
        {
            layout_node.image_src = Some(poster);
        }
    }

    let (default_w, default_h) = match kind {
        MediaKind::Video => VIDEO_DEFAULT_SIZE,
        MediaKind::Audio => AUDIO_CONTROL_SIZE,
    };
    let attr_px = |name: &str| {
        node.get_attr(name)
            .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
    };
    let width = child_styles
        .width
        .or_else(|| attr_px("width"))
        .unwrap_or(default_w);
    let height = child_styles
        .height
        .or_else(|| attr_px("height"))
        .unwrap_or(default_h);

    layout_node.rect.width = width;
    layout_node.rect.height = height;
    layout_node.explicit_width = Some(width);
    layout_node.explicit_height = Some(height);
}

/// Break inline boxes into line boxes based on available width.
///
fn is_cjk_char(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{2EFF}' | // CJK Radicals Supplement
        '\u{3000}'..='\u{303F}' | // CJK Symbols and Punctuation
        '\u{3040}'..='\u{309F}' | // Hiragana
        '\u{30A0}'..='\u{30FF}' | // Katakana
        '\u{31F0}'..='\u{31FF}' | // Katakana Phonetic Extensions
        '\u{3200}'..='\u{32FF}' | // Enclosed CJK Letters and Months
        '\u{3400}'..='\u{4DBF}' | // CJK Unified Ideographs Extension A
        '\u{4E00}'..='\u{9FFF}' | // CJK Unified Ideographs
        '\u{F900}'..='\u{FAFF}' | // CJK Compatibility Ideographs
        '\u{FF00}'..='\u{FFEF}'   // Halfwidth and Fullwidth Forms
    )
}

/// Characters that may not begin a line (行頭禁則).
///
/// Closing brackets, the sentence punctuation, the small kana and the
/// prolonged sound mark all belong to the text before them; a line that starts
/// with one reads as broken. Latin closers are included because Japanese text
/// mixes them freely.
fn forbidden_at_line_start(c: char) -> bool {
    matches!(
        c,
        // Japanese punctuation and closers
        '、' | '。' | '，' | '．' | '・' | '：' | '；' | '？' | '！'
        | '）' | '］' | '｝' | '〕' | '〉' | '》' | '」' | '』' | '】' | '〙' | '〗' | '〟'
        | '’' | '”' | '｠' | '»'
        // Iteration marks and the prolonged sound mark
        | 'ー' | '〜' | '～' | 'ゝ' | 'ゞ' | 'ヽ' | 'ヾ' | '々' | '〆' | 'ゕ' | 'ゖ'
        // Small kana
        | 'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ' | 'っ' | 'ゃ' | 'ゅ' | 'ょ' | 'ゎ'
        | 'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ッ' | 'ャ' | 'ュ' | 'ョ' | 'ヮ' | 'ヵ' | 'ヶ'
        // Ellipsis and dashes
        | '…' | '‥' | '―' | '–' | '‐'
        // Latin closers and trailing punctuation
        | ')' | ']' | '}' | ',' | '.' | ':' | ';' | '?' | '!' | '%' | '°' | '′' | '″' | '℃'
    )
}

/// Characters that may not end a line (行末禁則).
///
/// Opening brackets and currency signs bind to what follows them.
fn forbidden_at_line_end(c: char) -> bool {
    matches!(
        c,
        '（' | '［'
            | '｛'
            | '〔'
            | '〈'
            | '《'
            | '「'
            | '『'
            | '【'
            | '〘'
            | '〖'
            | '〝'
            | '‘'
            | '“'
            | '｟'
            | '«'
            | '('
            | '['
            | '{'
            | '$'
            | '£'
            | '¥'
            | '＄'
            | '￥'
    )
}

/// How many characters a run of unbreakable text may grow to before the line
/// breaker is allowed to split it anyway.
///
/// Kinsoku forbids a break, but a long enough run of forbidden characters
/// would otherwise produce a token no line can hold. Browsers give up in the
/// same way rather than overflow indefinitely.
const MAX_UNBREAKABLE_CHARS: usize = 24;

enum LineBreakToken<'a> {
    Text(&'a str),
    Space,
}

/// Split text into the units line breaking may separate.
///
/// Latin words break at whitespace. CJK has no word spaces, so a break is
/// allowed between any two CJK characters — except where the Japanese line
/// breaking rules (禁則処理) forbid it, which is what the merging pass below
/// enforces: a character that may not start a line is glued to the text before
/// it, and one that may not end a line to the text after it.
fn tokenize_text_for_line_breaking(text: &str) -> Vec<LineBreakToken<'_>> {
    /// A token as a byte range, or the whitespace between two of them.
    enum Raw {
        Range(usize, usize),
        Space,
    }

    let mut raw: Vec<Raw> = Vec::new();
    let mut word_start = None;
    let mut char_indices = text.char_indices().peekable();

    while let Some((idx, c)) = char_indices.next() {
        if c.is_whitespace() {
            if let Some(start) = word_start.take() {
                raw.push(Raw::Range(start, idx));
            }
            raw.push(Raw::Space);
        } else if is_cjk_char(c) {
            if let Some(start) = word_start.take() {
                raw.push(Raw::Range(start, idx));
            }
            let next_idx = char_indices
                .peek()
                .map(|(n_idx, _)| *n_idx)
                .unwrap_or(text.len());
            raw.push(Raw::Range(idx, next_idx));
        } else if word_start.is_none() {
            word_start = Some(idx);
        }
    }
    if let Some(start) = word_start {
        raw.push(Raw::Range(start, text.len()));
    }

    // Merge adjacent tokens the rules forbid breaking between. Whitespace is
    // never merged across: an authored space is a break opportunity the author
    // asked for.
    let mut merged: Vec<Raw> = Vec::new();
    for token in raw {
        let Raw::Range(start, end) = token else {
            merged.push(Raw::Space);
            continue;
        };

        let attaches = match merged.last() {
            Some(Raw::Range(prev_start, prev_end)) if *prev_end == start => {
                let first = text[start..end].chars().next();
                let prev_last = text[*prev_start..*prev_end].chars().next_back();
                let forbidden = first.is_some_and(forbidden_at_line_start)
                    || prev_last.is_some_and(forbidden_at_line_end);
                forbidden && text[*prev_start..*prev_end].chars().count() < MAX_UNBREAKABLE_CHARS
            }
            _ => false,
        };

        if attaches {
            if let Some(Raw::Range(_, prev_end)) = merged.last_mut() {
                *prev_end = end;
            }
        } else {
            merged.push(Raw::Range(start, end));
        }
    }

    merged
        .into_iter()
        .map(|token| match token {
            Raw::Range(start, end) => LineBreakToken::Text(&text[start..end]),
            Raw::Space => LineBreakToken::Space,
        })
        .collect()
}

/// Text is measured using the `TextRenderer`, and lines wrap at word / CJK character boundaries.
/// Whitespace at line boundaries is collapsed.
///
/// Baseline alignment:
/// - The line's reference font is the largest one on it, and that font's own
///   ascent and descent say where the baseline sits — not a fixed fraction of
///   the size. The fraction was 0.8 for every face; a real one is nearer
///   0.875 for a Latin sans and higher again for a Japanese face, so text sat
///   over a pixel high in its line at body size.
/// - The line is `line_height` tall, and the difference between that and what
///   the glyphs need is split evenly above and below them — CSS half-leading.
/// - Smaller text shares the same baseline; its shorter ascender means it sits
///   visually above the shared baseline, which matches CSS inline alignment.
/// - Inline elements get `baseline_offset = element_height * 0.7` (typical vertical-align baseline).
pub fn break_into_lines(
    inline_boxes: Vec<InlineBox>,
    available_width: f32,
    text_renderer: &mut crate::render::text::TextRenderer,
    float_ctx: &mut FloatContext,
    parent_x: f32,
    parent_global_y: f32,
    line_height: f32,
) -> Vec<LineBox> {
    let mut line_boxes = Vec::new();
    let mut current_line_boxes: Vec<InlineBox> = Vec::new();
    let mut current_line_width: f32 = 0.0;
    let mut current_line_max_font_size: f32 = 0.0;
    let mut line_y: f32 = 0.0;

    // Determine the constraints for the first line
    let (mut current_line_x_offset, mut current_available_width) =
        float_ctx.get_line_constraints(parent_global_y + line_y, 20.0, parent_x, available_width);

    // Helper to flush the current line into a LineBox.
    //
    // Takes the renderer rather than capturing it: measuring the line's font
    // needs it mutably, and so does the wrapping loop below.
    let flush_line = |line_boxes: &mut Vec<LineBox>,
                      boxes: &mut Vec<InlineBox>,
                      width: &mut f32,
                      max_font_size: &mut f32,
                      line_y: &mut f32,
                      current_line_x_offset: f32,
                      text_renderer: &mut crate::render::text::TextRenderer| {
        // Remove trailing collapsible whitespace before flushing
        while let Some(InlineBox::Whitespace {
            collapsible: true, ..
        }) = boxes.last()
        {
            boxes.pop();
        }

        // A line with nothing on it that takes room is a zero-height line box,
        // and CSS says so explicitly: no text, no preserved white space, no
        // inline box with a size of its own. Giving it the strut's height
        // instead is what made `<div id="siteNotice"><!-- CentralNotice --></div>`
        // and every other empty wrapper stand a line tall and push the page
        // down. A forced break still counts — that is what `<br>` is for.
        let carries_nothing = boxes.iter().all(|b| match b {
            InlineBox::Text { text, .. } => text.trim().is_empty(),
            InlineBox::Element { width, height, .. } => *width <= 0.0 && *height <= 0.0,
            InlineBox::Whitespace { collapsible, width } => *collapsible || *width <= 0.0,
            InlineBox::LineBreak => false,
        });
        if boxes.is_empty() || carries_nothing {
            boxes.clear();
            *width = 0.0;
            *max_font_size = 0.0;
            return;
        }

        let mut max_elem_height = 0.0f32;
        for b in boxes.iter() {
            if let InlineBox::Element { height, .. } = b {
                max_elem_height = max_elem_height.max(*height);
            }
        }

        // The largest text on the line sets the baseline, and its own font
        // says where that baseline falls.
        let mut ref_font = 0.0f32;
        let mut ref_family = crate::css::DEFAULT_FONT_FAMILY.to_string();
        // The whole line, not just the reference run: a Japanese word beside
        // Latin text is drawn in a different face, and that face is what makes
        // the line as tall as it has to be. A prefix is enough to tell the
        // scripts apart.
        let mut line_text = String::new();
        for b in boxes.iter() {
            if let InlineBox::Text {
                font_size,
                font_family,
                text,
                ..
            } = b
            {
                if line_text.len() < 64 {
                    line_text.push_str(text);
                }
                if *font_size > ref_font {
                    ref_font = *font_size;
                    ref_family = font_family.clone();
                }
            }
        }
        if ref_font <= 0.0 {
            ref_font = if *max_font_size > 0.0 {
                *max_font_size
            } else {
                16.0
            };
        }

        let (ascent, descent, _) = text_renderer.line_metrics(
            ref_font,
            crate::css::font_stack_or_default(&ref_family),
            &line_text,
        );
        // The glyphs need `ascent + descent`; the line is `line-height` tall.
        // The difference is leading, split evenly above and below — so raising
        // `line-height` pushes the text down as much as it pushes the next
        // line away, which is what keeps a paragraph looking centred in its
        // leading rather than riding the top of every line.
        let content_height = ascent + descent;
        let font_height = (ref_font * line_height).max(content_height);
        let half_leading = (font_height - content_height) / 2.0;

        let height = font_height.max(max_elem_height);
        let ascender = if max_elem_height > font_height {
            max_elem_height
        } else {
            half_leading + ascent
        };
        let baseline_y = *line_y + ascender;

        line_boxes.push(LineBox {
            y: *line_y,
            x: (current_line_x_offset - parent_x).max(0.0),
            baseline_y,
            height,
            boxes: std::mem::take(boxes),
        });

        *width = 0.0;
        *max_font_size = 0.0;
        *line_y += height;
    };

    for box_item in inline_boxes {
        match &box_item {
            InlineBox::Text {
                text,
                width: _,
                color,
                font_size,
                font_family,
                dom_node_id,
                interaction_type,
                text_style,
            } => {
                let tokens = tokenize_text_for_line_breaking(text);
                let family = crate::css::font_stack_or_default(font_family);

                for token in tokens {
                    match token {
                        LineBreakToken::Space => {
                            if !current_line_boxes.is_empty() {
                                let (sw, _) = text_renderer.measure_styled(
                                    " ",
                                    *font_size,
                                    family,
                                    *text_style,
                                );
                                current_line_boxes.push(InlineBox::Whitespace {
                                    collapsible: true,
                                    width: sw,
                                });
                                current_line_width += sw;
                            }
                        }
                        LineBreakToken::Text(word) => {
                            let (word_width, _) =
                                text_renderer.measure_styled(word, *font_size, family, *text_style);

                            let tentative = current_line_width + word_width;

                            if tentative > current_available_width && !current_line_boxes.is_empty()
                            {
                                // Flush current line and start a new one
                                flush_line(
                                    &mut line_boxes,
                                    &mut current_line_boxes,
                                    &mut current_line_width,
                                    &mut current_line_max_font_size,
                                    &mut line_y,
                                    current_line_x_offset,
                                    text_renderer,
                                );
                                let constraints = float_ctx.get_line_constraints(
                                    parent_global_y + line_y,
                                    20.0,
                                    parent_x,
                                    available_width,
                                );
                                current_line_x_offset = constraints.0;
                                current_available_width = constraints.1;
                            }

                            current_line_boxes.push(InlineBox::Text {
                                text: word.to_string(),
                                width: word_width,
                                color: *color,
                                font_size: *font_size,
                                font_family: font_family.clone(),
                                dom_node_id: *dom_node_id,
                                interaction_type: *interaction_type,
                                text_style: *text_style,
                            });

                            current_line_width += word_width;
                            if *font_size > current_line_max_font_size {
                                current_line_max_font_size = *font_size;
                            }
                        }
                    }
                }
            }
            InlineBox::Element {
                child_index,
                width,
                height,
                baseline_offset: _,
                dom_node_id,
                interaction_type,
            } => {
                // No floor here. An inline box with no size of its own adds
                // nothing to the line, which is what lets a line carrying only
                // empty inlines be dropped as CSS says it should. Rounding it
                // up to a pixel made every empty `<span>` hold a line open.
                // The floor that keeps a real element visible is applied where
                // the element is positioned, further down.
                let est_width = *width;
                let est_height = *height;

                if (current_line_width + est_width > available_width)
                    && !current_line_boxes.is_empty()
                {
                    flush_line(
                        &mut line_boxes,
                        &mut current_line_boxes,
                        &mut current_line_width,
                        &mut current_line_max_font_size,
                        &mut line_y,
                        current_line_x_offset,
                        text_renderer,
                    );
                }

                // baseline_offset = distance from bottom of element to shared baseline.
                // For typical inline elements (img, span), 0.7 of element height is standard.
                let elem_baseline_offset = est_height * 0.7;

                current_line_boxes.push(InlineBox::Element {
                    child_index: *child_index,
                    width: est_width,
                    height: est_height,
                    baseline_offset: elem_baseline_offset,
                    dom_node_id: *dom_node_id,
                    interaction_type: *interaction_type,
                });
                current_line_width += est_width;
            }
            InlineBox::Whitespace { collapsible, width } => {
                if *collapsible {
                    // Skip collapsible whitespace at the start of a line
                    if current_line_boxes.is_empty() {
                        continue;
                    }
                    // At the end of a line it will be trimmed during flush
                    // Add as a single space-width marker
                    let last = current_line_boxes.last();
                    // If the last item is already whitespace, skip (collapse consecutive)
                    if matches!(last, Some(InlineBox::Whitespace { .. })) {
                        continue;
                    }

                    // Estimate space width from max font size on this line
                    let fs = if current_line_max_font_size > 0.0 {
                        current_line_max_font_size
                    } else {
                        16.0
                    };
                    // Standalone whitespace between inline elements belongs to no
                    // run, so there is no family to inherit here.
                    let (sw, _) = text_renderer.measure(" ", fs, crate::css::DEFAULT_FONT_FAMILY);

                    if current_line_width + sw > available_width {
                        // Flush line; trailing whitespace will be trimmed
                        flush_line(
                            &mut line_boxes,
                            &mut current_line_boxes,
                            &mut current_line_width,
                            &mut current_line_max_font_size,
                            &mut line_y,
                            current_line_x_offset,
                            text_renderer,
                        );
                        let constraints = float_ctx.get_line_constraints(
                            parent_global_y + line_y,
                            20.0,
                            parent_x,
                            available_width,
                        );
                        current_line_x_offset = constraints.0;
                        current_available_width = constraints.1;
                        continue;
                    }

                    current_line_boxes.push(InlineBox::Whitespace {
                        collapsible: true,
                        width: sw,
                    });
                    current_line_width += sw;
                } else {
                    // Non-collapsible whitespace (e.g., space between words we inserted)
                    // Already handled in the text path above, so just use the pre-set width
                    let sw = (*width).max(1.0);
                    current_line_boxes.push(InlineBox::Whitespace {
                        collapsible: false,
                        width: sw,
                    });
                    current_line_width += sw;
                }
            }
            InlineBox::LineBreak => {
                flush_line(
                    &mut line_boxes,
                    &mut current_line_boxes,
                    &mut current_line_width,
                    &mut current_line_max_font_size,
                    &mut line_y,
                    current_line_x_offset,
                    text_renderer,
                );
                let constraints = float_ctx.get_line_constraints(
                    parent_global_y + line_y,
                    20.0,
                    parent_x,
                    available_width,
                );
                current_line_x_offset = constraints.0;
                current_available_width = constraints.1;
            }
        }
    }

    // Flush remaining content
    if !current_line_boxes.is_empty() {
        flush_line(
            &mut line_boxes,
            &mut current_line_boxes,
            &mut current_line_width,
            &mut current_line_max_font_size,
            &mut line_y,
            current_line_x_offset,
            text_renderer,
        );
    }

    line_boxes
}

/// The style a text node takes from the box it sits in.
///
/// Only the properties that decide how text is drawn are carried across;
/// everything else stays at its initial value, since a text node has no box of
/// its own to apply them to.
/// A block box the layout invented, with no element of its own behind it.
///
/// An anonymous box has no rules to match, so CSS gives it the inherited
/// properties of its parent and the initial value of everything else.
/// Building one from nothing left it at the initial value of *both*, which
/// went wrong in two ways at once.
///
/// It came out `visible` inside a `visibility: hidden` subtree. The line boxes
/// live on the anonymous block, and text is collected from whoever owns the
/// line — so hiding the real parent hid nothing. ja.wikipedia.org's collapsed
/// menus painted all their links across the article this way, which is what a
/// screenshot beside Chrome showed.
///
/// And it came out at the default `line-height`, so text inside an anonymous
/// box was set tighter than the page asked for while text beside it was not.
fn anonymous_block(parent: &LayoutNode) -> LayoutNode {
    let mut node = LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
    node.visibility = parent.visibility;
    node.font_size = parent.font_size;
    node.font_family = parent.font_family.clone();
    node.line_height = parent.line_height;
    node.color = parent.color;
    node.text_style = parent.text_style;
    node.text_align = parent.text_align;
    node.direction = parent.direction;
    node.cursor = parent.cursor;
    node
}

/// Break an inline box around any block-level boxes inside it.
///
/// CSS 2.1 §9.2.1.1: a block-level box inside an inline box splits it. The
/// pieces of inline content on either side stay inline, and the block box
/// becomes block-level in the flow — a *sibling* of those pieces, not a child
/// of the inline box.
///
/// Without this the block child kept its place inside an inline box that has
/// no block layout to give it, so it was never sized or positioned and
/// contributed nothing to any height. It is a small-looking rule that decides
/// whether whole pages appear: accounts.google.com wraps its sign-in form in
/// `<span><section>…`, and the email field came out `x0 y0 160x0` behind the
/// header. Custom elements make it common — `<c-wiz>` is an unknown tag, so it
/// is `display: inline` by default, and Google builds page skeletons out of
/// them.
///
/// Returns the boxes to put where the inline box would have gone, in document
/// order. An inline box with nothing block-level in it comes back as itself.
fn split_inline_around_blocks(mut inline_box: LayoutNode) -> Vec<LayoutNode> {
    if !inline_box.children.iter().any(is_block_child) {
        return vec![inline_box];
    }

    // Taking the children first leaves a shallow box to copy per piece, rather
    // than cloning the whole subtree once for every run.
    let children = std::mem::take(&mut inline_box.children);
    let template = inline_box;

    let mut out: Vec<LayoutNode> = Vec::new();
    let mut run: Vec<LayoutNode> = Vec::new();
    let mut flush = |run: &mut Vec<LayoutNode>, out: &mut Vec<LayoutNode>| {
        if run.is_empty() {
            return;
        }
        // An empty piece is worth nothing: the spec makes anonymous inline
        // boxes on either side whether or not there is content in them, and a
        // box with no content in it has no effect on anything.
        if run
            .iter()
            .all(|c| c.text.as_deref().is_some_and(is_collapsible_whitespace))
        {
            run.clear();
            return;
        }
        let mut piece = template.clone();
        piece.children = std::mem::take(run);
        out.push(piece);
    };

    for child in children {
        if is_block_child(&child) {
            flush(&mut run, &mut out);
            out.push(child);
        } else {
            run.push(child);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn inherited_text_style(parent: &LayoutNode) -> ComputedValues {
    ComputedValues {
        font_size: parent.font_size,
        font_family: parent.font_family.clone(),
        color: parent.color,
        text_style: parent.text_style,
        text_align: parent.text_align,
        direction: parent.direction,
        visibility: parent.visibility,
        cursor: parent.cursor,
        ..ComputedValues::default()
    }
}

/// Attach the boxes `::before` and `::after` generate to their element.
///
/// The pseudo-element's style was computed alongside its element's and stored
/// under a key derived from it, so no extra map has to be carried around to
/// find it here.
///
/// An element whose own text was flattened onto it — the shortcut for a box
/// with nothing but text in it — has that text moved into a child first.
/// Generated content is a sibling of the element's content, and there has to
/// be something for it to be a sibling of.
fn attach_generated_content<N: LayoutDomNode>(
    parent: &mut LayoutNode,
    dom_id: u32,
    styles: &FxHashMap<u32, ComputedValues>,
    node: &N,
) {
    let generated: Vec<(crate::css::PseudoKind, LayoutNode)> = crate::css::PseudoKind::all()
        .into_iter()
        .filter_map(|kind| {
            let style = styles.get(&crate::css::pseudo_style_key(dom_id, kind))?;
            let text = style.content.resolve(&|name| node.get_attr(name));
            Some((kind, generated_box(style, text)))
        })
        .collect();

    if generated.is_empty() {
        return;
    }

    if let Some(own_text) = parent.text.take() {
        let mut text_box =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Inline);
        text_box.text = Some(own_text);
        text_box.color = parent.color;
        text_box.font_size = parent.font_size;
        text_box.font_family = parent.font_family.clone();
        text_box.line_height = parent.line_height;
        text_box.visibility = parent.visibility;
        text_box.text_style = parent.text_style;
        text_box.dom_node_id = parent.dom_node_id;
        parent.children.insert(0, text_box);
    }

    for (kind, box_node) in generated {
        match kind {
            crate::css::PseudoKind::Before => parent.children.insert(0, box_node),
            crate::css::PseudoKind::After => parent.children.push(box_node),
        }
    }
}

/// Build the box for one `::before` or `::after`.
fn generated_box(style: &ComputedValues, text: String) -> LayoutNode {
    let mut node = LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), style.display);
    // `content: ""` generates a box with no text, which pages use as a shape:
    // it needs its background and size, not a text run.
    node.text = (!text.is_empty()).then_some(text);
    node.color = style.color;
    node.font_size = style.font_size;
    node.font_family = style.font_family.clone();
    node.text_style = style.text_style;
    node.padding = style.padding;
    node.margin = style.margin;
    node.border = style.used_border_width();
    node.border_color = resolved_border_colors(style);
    node.border_style = style.border_style;
    node.border_radius = style.border_radius;
    node.background_color = style.background_color;
    node.background_image = style.background_image.clone();
    node.mask_image = style.mask_image.clone();
    node.mask_size = style.mask_size;
    node.mask_position = style.mask_position;
    node.mask_repeat = style.mask_repeat;
    node.background_size = style.background_size;
    node.background_position = style.background_position;
    node.background_repeat = style.background_repeat;
    node.explicit_width = style.explicit_width;
    node.explicit_height = style.explicit_height;
    node.min_width = style.min_width;
    node.max_width = style.max_width;
    node.width_percent = style.width_percent;
    node.min_width_percent = style.min_width_percent;
    node.max_width_percent = style.max_width_percent;
    node.height_percent = style.height_percent;
    node.min_height_percent = style.min_height_percent;
    node.max_height_percent = style.max_height_percent;
    node.width_intrinsic = style.width_intrinsic;
    node.line_height = style.line_height;
    node.min_height = style.min_height;
    node.max_height = style.max_height;
    if let Some(width) = style.width {
        node.explicit_width = Some(width);
        node.rect.width = width;
    }
    if let Some(height) = style.height {
        node.explicit_height = Some(height);
        node.rect.height = height;
    }
    node.visibility = style.visibility;
    node.text_align = style.text_align;
    node.direction = style.direction;
    node.position = style.position;
    // Without its insets an absolutely positioned pseudo-element sits at its
    // containing block's top-left corner whatever it asked for: the 2px
    // underline under ja.wikipedia.org's selected tab is `bottom: 0; left: 0`,
    // and was landing on top of the tab's text.
    node.offsets = [
        style.offset_top,
        style.offset_right,
        style.offset_bottom,
        style.offset_left,
    ];
    node.offset_percents = style.offset_percent;
    node.z_index = style.z_index;
    node.transform = style.transform.clone();
    node.transform_origin = style.transform_origin;
    node.filter = style.filter.clone();
    node
}

/// Copy an `<img>`'s source and declared size onto its layout box.
///
/// The presentational `width`/`height` attributes are a floor that CSS
/// overrides, which is the order the two appear in below. The chosen source
/// comes from `srcset` when there is one — taking the first candidate meant
/// taking whichever the author listed first, regardless of how big the image is
/// drawn.
fn apply_img_attributes<N: LayoutDomNode>(
    layout_node: &mut LayoutNode,
    node: &N,
    child_styles: &ComputedValues,
) {
    let attr_px = |name: &str| {
        node.get_attr(name)
            .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
    };
    // The slot to pick a source for: whatever the markup or the CSS says the
    // image will be drawn at. Zero means "not known yet", and the selection
    // falls back to density candidates.
    let slot_width = child_styles
        .width
        .or_else(|| attr_px("width"))
        .unwrap_or(0.0);

    // `loading="lazy"` is the only value that defers; `eager` and anything
    // unrecognised load straight away, as the HTML spec says.
    layout_node.lazy_image = node
        .get_attr("loading")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("lazy"));

    layout_node.image_src = node.get_attr("src").or_else(|| {
        node.get_attr("srcset").and_then(|attribute| {
            let candidates = crate::html::srcset::parse(&attribute);
            crate::html::srcset::select(&candidates, slot_width, 1.0).map(str::to_string)
        })
    });

    if let Some(w) = attr_px("width") {
        layout_node.rect.width = w;
        if layout_node.explicit_width.is_none() {
            layout_node.explicit_width = Some(w);
        }
    }
    if let Some(h) = attr_px("height") {
        layout_node.rect.height = h;
        if layout_node.explicit_height.is_none() {
            layout_node.explicit_height = Some(h);
        }
    }
    if let Some(w) = child_styles.width {
        layout_node.rect.width = w;
        layout_node.explicit_width = Some(w);
    }
    if let Some(h) = child_styles.height {
        layout_node.rect.height = h;
        layout_node.explicit_height = Some(h);
    }
}

/// Give every image the size of the picture it holds.
///
/// An `<img>` with no width or height in its markup or its CSS was laid out as
/// an empty box: it reserved no space, so whatever followed was placed on top
/// of it, and the painter — finding a box too small to be real — fell back to
/// drawing the picture at its natural size over the text below. The image was
/// visible, but the page was laid out as though it were not there.
///
/// The natural size is only knowable once the image has been decoded, which is
/// after the first layout, so this runs as its own pass and the page is laid
/// out again. Where one dimension is given, the other is derived from it so the
/// aspect ratio holds, which is what a browser does and what stops a
/// `width: 100%` image from being square.
pub fn apply_intrinsic_image_sizes(
    node: &mut LayoutNode,
    natural_size: &impl Fn(&str) -> Option<(f32, f32)>,
) {
    if let Some(src) = node.image_src.clone() {
        if let Some((natural_w, natural_h)) = natural_size(&src) {
            if natural_w > 0.0 && natural_h > 0.0 {
                let (width, height) = match (node.explicit_width, node.explicit_height) {
                    (Some(w), Some(h)) => (Some(w), Some(h)),
                    (Some(w), None) => (Some(w), Some(w * natural_h / natural_w)),
                    (None, Some(h)) => (Some(h * natural_w / natural_h), Some(h)),
                    (None, None) => (Some(natural_w), Some(natural_h)),
                };
                if let Some(w) = width {
                    node.explicit_width = Some(w);
                    node.rect.width = w;
                }
                if let Some(h) = height {
                    node.explicit_height = Some(h);
                    node.rect.height = h;
                }
            }
        }
    }

    for child in node
        .children
        .iter_mut()
        .chain(node.absolute_children.iter_mut())
    {
        apply_intrinsic_image_sizes(child, natural_size);
    }
}

/// The size of the area the page can be scrolled over.
///
/// This is the furthest right and bottom edge any painted box reaches, which is
/// not the root's own size: a box with a specified width wider than its
/// container overflows it, and that overflow is what a scrollbar exists to
/// reach. A subtree under a non-`visible` `overflow` is skipped past its
/// clipper — content the clipper hides is not reachable by scrolling the page,
/// it is reachable by scrolling *that box*.
pub fn content_extent(root: &LayoutNode) -> (f32, f32) {
    fn walk(node: &LayoutNode, max_x: &mut f32, max_y: &mut f32) {
        if matches!(node.display, DisplayType::None) {
            return;
        }

        // A fixed box is glued to the window, so scrolling never brings any
        // more of it into view and it adds nothing to scroll over. Amazon
        // parks its cart flyout just off the right edge; counting it gave the
        // page 220px of horizontal scroll leading to a panel that would not
        // have moved anyway.
        if node.position == PositionType::Fixed {
            return;
        }

        *max_x = max_x.max(node.rect.right());
        *max_y = max_y.max(node.rect.bottom());

        // Text can run past the box that holds it (an unbreakable word, say),
        // and the line boxes are where the painted geometry actually lives.
        if let Some(lines) = &node.line_boxes {
            for line in lines {
                *max_x = max_x.max(line.x + line.width());
                *max_y = max_y.max(line.y + line.height);
            }
        }

        // Anything the clipper hides cannot be scrolled to from the page.
        if node.overflow != Overflow::Visible {
            return;
        }

        for child in node.children.iter().chain(node.absolute_children.iter()) {
            walk(child, max_x, max_y);
        }
    }

    let mut max_x = 0.0f32;
    let mut max_y = 0.0f32;
    walk(root, &mut max_x, &mut max_y);
    (max_x, max_y)
}

/// Flatten the layout tree into renderable rectangles with colors.
///
/// Collects all nodes that have a background color, plus leaf text nodes
/// that have computed dimensions. Used to bridge layout tree to renderer.
/// Delegates to [`collect_render_rects_with_clipping`] with an empty clip stack.
pub fn collect_render_rects(node: &LayoutNode) -> Vec<(Rect, Option<[u8; 4]>)> {
    let mut clip_stack = Vec::new();
    let mut rects = Vec::new();
    collect_render_rects_with_clipping(node, &mut clip_stack, &mut rects);
    rects
}

/// Clip-aware variant of [`collect_render_rects`].
///
/// Walks the layout tree and collects (Rect, Option<[u8; 4]>) tuples.
/// When a node's `overflow` is not `Visible`, its content box is pushed onto
/// `clip_stack` so all descendant rects are clipped to that region.
pub fn collect_render_rects_with_clipping(
    node: &LayoutNode,
    clip_stack: &mut Vec<Rect>,
    out: &mut Vec<(Rect, Option<[u8; 4]>)>,
) {
    // Push a clip region if this node clips its children
    let pushed_clip = match node.overflow {
        Overflow::Visible => false,
        _ => {
            clip_stack.push(node.content_box());
            true
        }
    };

    // Recurse into children (their rects may be clipped by this node's overflow)
    for child in &node.children {
        collect_render_rects_with_clipping(child, clip_stack, out);
    }

    // Also collect from absolutely positioned children (rendered on top)
    for abs_child in &node.absolute_children {
        collect_render_rects_with_clipping(abs_child, clip_stack, out);
    }

    // Pop the clip region we pushed
    if pushed_clip {
        clip_stack.pop();
    }

    // Collect this node's own rect(s), clipped by the current clip stack.
    // `visibility: hidden` suppresses only this node's own paint — descendants
    // that set `visibility: visible` still show through.
    if node.background_color.is_some() && node.visibility.is_painted() {
        add_clipped_rect(node.rect, node.background_color, clip_stack, out);
    }
}

/// Add a rect to the output, intersecting it with every clip region on the stack.
/// If the rect falls entirely outside any clip region, it is skipped.
fn add_clipped_rect(
    rect: Rect,
    color: Option<[u8; 4]>,
    clip_stack: &[Rect],
    out: &mut Vec<(Rect, Option<[u8; 4]>)>,
) {
    let mut current = rect;
    for clip in clip_stack {
        match current.intersect(clip) {
            Some(intersection) => current = intersection,
            None => return, // Fully outside clip region
        }
    }
    out.push((current, color));
}

/// Resolve every side's `currentColor` border colour against the element's own
/// `color`, so the painter never has to consult the cascade again.
fn resolved_border_colors(styles: &crate::css::ComputedValues) -> [[u8; 4]; 4] {
    [
        styles.resolved_border_color(0),
        styles.resolved_border_color(1),
        styles.resolved_border_color(2),
        styles.resolved_border_color(3),
    ]
}

/// Information about background, borders, and visual decorations of a layout node.
#[derive(Clone, Debug)]
pub struct VisualDecoration {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub background_color: Option<[u8; 4]>,
    /// `background-image` URL, still relative to the document base.
    pub background_image: Option<String>,
    pub background_size: crate::css::BackgroundSize,
    pub background_position: crate::css::BackgroundPosition,
    pub background_repeat: crate::css::BackgroundRepeat,
    /// `mask-image` and how it is laid over the box. When there is one, the
    /// background colour is painted through it instead of across the box.
    pub mask_image: Option<String>,
    pub mask_size: crate::css::BackgroundSize,
    pub mask_position: crate::css::BackgroundPosition,
    pub mask_repeat: crate::css::BackgroundRepeat,
    pub border_width: [f32; 4],
    /// Per-side border colour: [top, right, bottom, left].
    pub border_color: [[u8; 4]; 4],
    /// Per-side border style: [top, right, bottom, left].
    pub border_style: [crate::css::BorderStyle; 4],
    pub border_radius: f32,
}

// ------ Paint order ------

/// One thing to paint, in the order CSS says to paint it.
#[derive(Clone, Debug)]
pub enum PaintItem {
    /// The background colour, background image and borders of a single box.
    Decoration(VisualDecoration),
    Text(TextInfo),
    Image(ImageInfo),
}

/// One thing to paint, together with the clip in force where it is painted.
#[derive(Clone, Debug)]
pub struct DisplayItem {
    pub item: PaintItem,
    /// The intersection of every `overflow` clip between the root and this
    /// item, in layout coordinates. `None` means nothing clips it.
    pub clip: Option<Rect>,
    /// The `filter` this item is painted through.
    ///
    /// Every item of one filtered subtree holds the same allocation, which is
    /// how the painter recognises a group: it draws the run into a buffer of
    /// its own, filters that, and composites the result. The area to filter is
    /// the union of the group's own [`paint_bounds`], so nothing here has to be
    /// kept in step when an ancestor moves the subtree afterwards.
    pub filter: Option<std::rc::Rc<crate::css::Filter>>,
}

/// The smallest rectangle containing both.
pub fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect::new(x, y, right - x, bottom - y)
}

/// The area a paint item can touch, in layout coordinates.
///
/// Text is given room on every side: the position it carries is a baseline
/// origin, and glyphs reach above and below it.
pub fn paint_bounds(item: &PaintItem) -> Rect {
    match item {
        PaintItem::Decoration(d) => Rect::new(d.x, d.y, d.width, d.height),
        PaintItem::Text(t) => Rect::new(
            t.x - t.font_size,
            t.y - t.font_size,
            t.width + t.font_size * 2.0,
            t.font_size * 3.0,
        ),
        PaintItem::Image(i) => Rect::new(i.x, i.y, i.width.max(1.0), i.height.max(1.0)),
    }
}

/// The rectangle an `overflow` value other than `visible` clips its descendants
/// to — the padding box, so a scroll container's own padding still shows
/// content, but its border and margin never do.
fn overflow_clip_rect(node: &LayoutNode) -> Rect {
    Rect::new(
        node.rect.x + node.margin[3] + node.border[3],
        node.rect.y + node.margin[0] + node.border[0],
        (node.rect.width - node.margin[3] - node.margin[1] - node.border[3] - node.border[1])
            .max(0.0),
        (node.rect.height - node.margin[0] - node.margin[2] - node.border[0] - node.border[2])
            .max(0.0),
    )
}

/// The clip a node's descendants inherit.
fn descendant_clip(node: &LayoutNode, inherited: Option<Rect>) -> Option<Rect> {
    if node.overflow == Overflow::Visible {
        return inherited;
    }
    let own = overflow_clip_rect(node);
    match inherited {
        // Two clippers both apply, so only their overlap survives. An empty
        // overlap means nothing inside can be seen at all.
        Some(outer) => outer
            .intersect(&own)
            .or(Some(Rect::new(0.0, 0.0, 0.0, 0.0))),
        None => Some(own),
    }
}

/// Whether this box starts a new stacking context.
///
/// Only the positioned-with-a-z-index case is modelled; `opacity`, `transform`,
/// `filter` and friends also do so in a real browser, but none of them are
/// implemented here yet.
fn establishes_stacking_context(node: &LayoutNode) -> bool {
    (node.position != PositionType::Static && node.z_index.is_some())
        || !node.transform.is_none()
        // A filter turns the subtree into one picture before it is composited,
        // so nothing outside it can paint in between.
        || !node.filter.is_none()
}

/// Whether this box takes part in the positioned layers rather than the
/// in-flow ones.
fn is_positioned(node: &LayoutNode) -> bool {
    node.position != PositionType::Static
}

/// The boxes a stacking context walk descends into: normal flow first, then
/// the absolutely positioned boxes lifted out of it.
fn child_boxes(node: &LayoutNode) -> impl Iterator<Item = &LayoutNode> {
    node.children.iter().chain(node.absolute_children.iter())
}

/// The seven layers of CSS 2.1 Appendix E, gathered before being flattened.
#[derive(Default)]
struct StackingLayers<'a> {
    /// Layer 2: child stacking contexts with a negative z-index, each with the
    /// clip it inherited from where it sits in the tree, and the box it is laid
    /// out inside (which is what a sticky box may not travel out of).
    negative: Vec<PositionedBox<'a>>,
    /// Layer 3: backgrounds and borders of in-flow, non-inline descendants.
    block_backgrounds: Vec<DisplayItem>,
    /// Layer 4: non-positioned floats, each painted as a unit.
    floats: Vec<DisplayItem>,
    /// Layer 5a: the backgrounds and borders of in-flow inline boxes.
    ///
    /// Held apart from the text because of how inline layout stores it: a
    /// container emits the whole of its line boxes at once, before the walk
    /// reaches the inline boxes inside it. Appending an inline box's
    /// background to the same list therefore put it *over* the words it is
    /// meant to sit behind — ja.wikipedia.org's main-page headings came out as
    /// empty pale boxes with the title hidden underneath.
    inline_backgrounds: Vec<DisplayItem>,
    /// Layer 5b: in-flow inline content — text, replaced elements.
    inline_content: Vec<DisplayItem>,
    /// Layer 6: positioned descendants that left z-index at `auto`.
    auto_positioned: Vec<PositionedBox<'a>>,
    /// Layer 7: child stacking contexts with a positive z-index.
    positive: Vec<PositionedBox<'a>>,
}

/// A positioned box waiting to be painted in its own layer, with the clip and
/// the containing block that were in force where it sits in the tree.
struct PositionedBox<'a> {
    node: &'a LayoutNode,
    clip: Option<Rect>,
    containing: Rect,
}

/// Build the page's paint order.
///
/// Implements the CSS 2.1 Appendix E algorithm. Within each stacking context
/// boxes are painted in seven layers: the context's own background and border,
/// then negative-z children, block backgrounds, floats, inline content,
/// positioned boxes with `z-index: auto`, and finally positive-z children.
///
/// This is what makes a `z-index` local to its context — a child of a
/// positioned ancestor cannot paint above that ancestor's sibling, however
/// large its z-index. It is also what puts a positioned box's background above
/// earlier text instead of below all of it.
///
/// One simplification: a positioned box that left `z-index` at `auto` does not
/// strictly establish a stacking context, so a descendant's z-index should be
/// able to escape it. We paint its subtree as a unit instead. The difference
/// only shows when such a descendant needs to sort against boxes outside the
/// ancestor, which is rare in practice.
pub fn build_display_list(root: &LayoutNode) -> Vec<DisplayItem> {
    build_display_list_with_scroll(root, (0.0, 0.0), (root.rect.width, root.rect.height))
}

/// Build the paint order for a page scrolled to `scroll`.
///
/// Identical to [`build_display_list`] except that `position: sticky` boxes are
/// offset by however far the page has scrolled past them. Sticky is the one
/// thing whose painted position depends on the scroll offset rather than only
/// on layout, which is why the scroll position has to reach this far in.
pub fn build_display_list_with_scroll(
    root: &LayoutNode,
    scroll: (f32, f32),
    viewport: (f32, f32),
) -> Vec<DisplayItem> {
    let mut out = Vec::new();
    let view = StickyView { scroll, viewport };
    paint_stacking_context_in(root, None, root.rect, &view, &mut out);
    out
}

/// What a sticky box sticks to: the page's scroll offset and the window onto it.
#[derive(Clone, Copy)]
struct StickyView {
    scroll: (f32, f32),
    viewport: (f32, f32),
}

/// How far a `position: sticky` box is pushed from where it sits in flow.
///
/// The box holds its place until the scroll would carry it past its inset, then
/// it travels with the scroll — but never out of its containing block, so it is
/// pushed off the top by its own section rather than following the scroll
/// forever. Insets are measured against the viewport, since the page is the
/// only scroll container implemented; a box inside an `overflow: auto` element
/// sticks to the page rather than to that element.
fn sticky_offset(node: &LayoutNode, containing: Rect, view: &StickyView) -> (f32, f32) {
    let mut dx = 0.0f32;
    let mut dy = 0.0f32;

    // Vertical: `top` wins over `bottom` when both are given, as in CSS.
    if let Some(top) = node.offsets[0] {
        let from_viewport_top = node.rect.y - view.scroll.1;
        if from_viewport_top < top {
            dy = top - from_viewport_top;
        }
    } else if let Some(bottom) = node.offsets[2] {
        let from_viewport_top = node.rect.bottom() - view.scroll.1;
        let limit = view.viewport.1 - bottom;
        if from_viewport_top > limit {
            dy = limit - from_viewport_top;
        }
    }

    if let Some(left) = node.offsets[3] {
        let from_viewport_left = node.rect.x - view.scroll.0;
        if from_viewport_left < left {
            dx = left - from_viewport_left;
        }
    } else if let Some(right) = node.offsets[1] {
        let from_viewport_left = node.rect.right() - view.scroll.0;
        let limit = view.viewport.0 - right;
        if from_viewport_left > limit {
            dx = limit - from_viewport_left;
        }
    }

    // The box cannot leave the block it sticks within.
    let dy_max = containing.bottom() - node.rect.bottom();
    let dy_min = containing.y - node.rect.y;
    let dx_max = containing.right() - node.rect.right();
    let dx_min = containing.x - node.rect.x;

    (
        dx.clamp(dx_min.min(0.0), dx_max.max(0.0)),
        dy.clamp(dy_min.min(0.0), dy_max.max(0.0)),
    )
}

/// Move an already-collected paint item, and its clip, by (dx, dy).
///
/// Public because an embedded document is laid out in its own coordinates and
/// has to be carried to the box that holds it.
pub fn offset_display_item(entry: &mut DisplayItem, dx: f32, dy: f32) {
    translate_display_item(entry, dx, dy);
}

/// Move an already-collected paint item, and its clip, by (dx, dy).
fn translate_display_item(entry: &mut DisplayItem, dx: f32, dy: f32) {
    match &mut entry.item {
        PaintItem::Decoration(d) => {
            d.x += dx;
            d.y += dy;
        }
        PaintItem::Text(t) => {
            t.x += dx;
            t.y += dy;
        }
        PaintItem::Image(i) => {
            i.x += dx;
            i.y += dy;
        }
    }
    if let Some(clip) = &mut entry.clip {
        clip.x += dx;
        clip.y += dy;
    }
}

fn paint_stacking_context(root: &LayoutNode, clip: Option<Rect>, out: &mut Vec<DisplayItem>) {
    let view = StickyView {
        scroll: (0.0, 0.0),
        viewport: (root.rect.width, root.rect.height),
    };
    paint_stacking_context_in(root, clip, root.rect, &view, out);
}

fn paint_stacking_context_in(
    root: &LayoutNode,
    clip: Option<Rect>,
    containing: Rect,
    view: &StickyView,
    out: &mut Vec<DisplayItem>,
) {
    // Two things can move a box after it has been laid out: a scroll that has
    // carried a sticky box past its inset, and a `transform`. Both move the
    // whole subtree as one — the text has to travel with the background it
    // sits on — so both are done by painting the subtree and then moving what
    // came out.
    let (dx, dy) = match root.position {
        PositionType::Sticky => sticky_offset(root, containing, view),
        // A fixed box was laid out against the viewport at the top of the
        // document, and the whole list is moved by `-scroll` when it is
        // painted. Moving it the other way by the same amount is what holds it
        // still: the two cancel, and the box lands where the viewport is.
        PositionType::Fixed => view.scroll,
        _ => (0.0, 0.0),
    };
    let matrix = paint_matrix(root);

    if dx == 0.0 && dy == 0.0 && matrix.is_identity() && root.filter.is_none() {
        paint_stacking_context_inner(root, clip, view, out);
        return;
    }

    let start = out.len();
    paint_stacking_context_inner(root, clip, view, out);
    // One allocation for the whole subtree: the painter groups by which one an
    // item points at, so every item painted through this filter has to share it.
    let filter = (!root.filter.is_none()).then(|| std::rc::Rc::new(root.filter.clone()));
    for entry in &mut out[start..] {
        if !matrix.is_identity() {
            transform_display_item(entry, &matrix);
        }
        if dx != 0.0 || dy != 0.0 {
            translate_display_item(entry, dx, dy);
        }
        // A descendant that filters itself has already claimed its items. Its
        // result is not filtered again by this box — nesting one filtered layer
        // inside another would need a second offscreen pass, and the inner
        // effect is the one the author is usually after.
        if entry.filter.is_none() {
            entry.filter.clone_from(&filter);
        }
    }
}

/// The transform to paint this box's subtree through, in page coordinates.
///
/// `Transform::resolve` works in the box's own coordinates, so it is bracketed
/// by a move to the box and back. A rotation or a skew comes back as the
/// identity: this compositor paints axis-aligned rectangles and upright glyphs,
/// so it cannot carry one out, and painting the box where it was laid out is
/// closer to the truth than not painting it at all.
fn paint_matrix(node: &LayoutNode) -> crate::css::Matrix {
    use crate::css::Matrix;

    if node.transform.is_none() {
        return Matrix::IDENTITY;
    }
    let local = node
        .transform
        .resolve(node.rect.width, node.rect.height, node.transform_origin);
    if !local.is_axis_aligned() {
        return Matrix::IDENTITY;
    }

    let to_box = Matrix {
        e: -node.rect.x,
        f: -node.rect.y,
        ..Matrix::IDENTITY
    };
    let back = Matrix {
        e: node.rect.x,
        f: node.rect.y,
        ..Matrix::IDENTITY
    };
    to_box.then(&local).then(&back)
}

/// Move an already-collected paint item through `matrix`.
///
/// Only translation and scale reach here, so an item's box stays a box: its
/// corner moves and its extent scales. Text scales with it, font size and all,
/// which is what makes a scaled heading come out as one rather than as the
/// same letters in a bigger box.
fn transform_display_item(entry: &mut DisplayItem, matrix: &crate::css::Matrix) {
    let (sx, sy) = (matrix.a, matrix.d);
    match &mut entry.item {
        PaintItem::Decoration(d) => {
            let (x, y) = matrix.apply(d.x, d.y);
            d.x = x;
            d.y = y;
            d.width *= sx;
            d.height *= sy;
            for width in d.border_width.iter_mut() {
                *width *= sy.abs().max(sx.abs());
            }
            d.border_radius *= sy.abs().max(sx.abs());
        }
        PaintItem::Text(t) => {
            let (x, y) = matrix.apply(t.x, t.y);
            t.x = x;
            t.y = y;
            t.width *= sx;
            t.font_size *= sy;
        }
        PaintItem::Image(i) => {
            let (x, y) = matrix.apply(i.x, i.y);
            i.x = x;
            i.y = y;
            i.width *= sx;
            i.height *= sy;
        }
    }
    if let Some(clip) = &mut entry.clip {
        let (x, y) = matrix.apply(clip.x, clip.y);
        *clip = Rect::new(x, y, clip.width * sx, clip.height * sy);
    }
}

fn paint_stacking_context_inner(
    root: &LayoutNode,
    clip: Option<Rect>,
    view: &StickyView,
    out: &mut Vec<DisplayItem>,
) {
    if matches!(root.display, DisplayType::None) {
        return;
    }

    // Layer 1: the context root's own background and borders. Its own overflow
    // does not clip these — a scroll container still paints its own background
    // and border — but an ancestor's clip does.
    out.extend(
        collect_own_decorations(root)
            .into_iter()
            .map(PaintItem::Decoration)
            .map(|item| DisplayItem {
                item,
                clip,
                filter: None,
            }),
    );

    let inner = descendant_clip(root, clip);

    let mut layers = StackingLayers::default();
    // The root's own content belongs to the in-flow content of this context.
    layers
        .inline_content
        .extend(
            collect_own_text(root)
                .into_iter()
                .map(PaintItem::Text)
                .map(|item| DisplayItem {
                    item,
                    clip: inner,
                    filter: None,
                }),
        );
    layers
        .inline_content
        .extend(
            collect_own_image(root)
                .map(PaintItem::Image)
                .map(|item| DisplayItem {
                    item,
                    clip: inner,
                    filter: None,
                }),
        );

    for child in child_boxes(root) {
        collect_into_layers(
            child,
            text_flattened_into_parent(root, child),
            inner,
            root.rect,
            view,
            &mut layers,
        );
    }

    // Lowest z-index first, document order breaking ties — `sort_by_key` is
    // stable, so equal keys keep the order they were collected in.
    layers.negative.sort_by_key(|b| b.node.z_index.unwrap_or(0));
    layers.positive.sort_by_key(|b| b.node.z_index.unwrap_or(0));

    let paint = |b: PositionedBox, out: &mut Vec<DisplayItem>| {
        paint_stacking_context_in(b.node, b.clip, b.containing, view, out);
    };

    for b in layers.negative {
        paint(b, out);
    }
    out.extend(layers.block_backgrounds);
    out.extend(layers.floats);
    out.extend(layers.inline_backgrounds);
    out.extend(layers.inline_content);
    for b in layers.auto_positioned {
        paint(b, out);
    }
    for b in layers.positive {
        paint(b, out);
    }
}

/// Sort a non-root box of the current stacking context into its layer, and
/// recurse into the parts of its subtree that belong to the same context.
///
/// `text_already_painted` marks a box whose text an ancestor's line boxes have
/// already emitted. The walk still descends — an inline `<span>` background and
/// an inline `<img>` inside it have to paint — but its text must not be emitted
/// twice.
fn collect_into_layers<'a>(
    node: &'a LayoutNode,
    text_already_painted: bool,
    clip: Option<Rect>,
    containing: Rect,
    view: &StickyView,
    layers: &mut StackingLayers<'a>,
) {
    if matches!(node.display, DisplayType::None) {
        return;
    }

    // A transformed or filtered box paints as a unit in the positioned layers,
    // as CSS says — and that is also the only path that applies either effect,
    // since it is the subtree walk that carries them.
    // An inline box whose text an ancestor's line boxes have already taken is
    // a special case. CSS lifts a positioned inline box into its own layer
    // *with its text*; here the text belongs to the container's lines and
    // cannot come along, so lifting only the background paints it over the
    // words it is supposed to sit behind. ja.wikipedia.org's main-page
    // headings are exactly this — `position: relative` spans with a pale
    // background — and came out as empty coloured boxes.
    //
    // Keeping such a box with its line is the closer of the two wrong
    // answers, and is what CSS does for an unpositioned inline anyway.
    let inline_text_lives_on_the_line =
        text_already_painted && matches!(node.display, DisplayType::Inline);

    if (is_positioned(node) || !node.transform.is_none() || !node.filter.is_none())
        && !inline_text_lives_on_the_line
    {
        // Painted later in its own layer; the clip it inherited travels with it.
        let z = if establishes_stacking_context(node) {
            node.z_index.unwrap_or(0)
        } else {
            0
        };
        let entry = PositionedBox {
            node,
            clip,
            containing,
        };
        if z < 0 {
            layers.negative.push(entry);
        } else if z > 0 {
            layers.positive.push(entry);
        } else {
            layers.auto_positioned.push(entry);
        }
        return;
    }

    // A float paints its background and its content together, above the block
    // backgrounds but below the in-flow inline content that wraps around it.
    if node.float != FloatType::None {
        let mut float_items = Vec::new();
        paint_stacking_context_in(node, clip, containing, view, &mut float_items);
        layers.floats.extend(float_items);
        return;
    }

    let is_inline_level = matches!(
        node.display,
        DisplayType::Inline | DisplayType::InlineBlock | DisplayType::InlineFlex
    );
    let decoration = collect_own_decorations(node)
        .into_iter()
        .map(PaintItem::Decoration)
        .map(|item| DisplayItem {
            item,
            clip,
            filter: None,
        });
    if is_inline_level {
        layers.inline_backgrounds.extend(decoration);
    } else {
        layers.block_backgrounds.extend(decoration);
    }

    // This box's own overflow clips its content as well as its descendants'.
    let inner = descendant_clip(node, clip);

    // A box with its own line boxes owns those runs outright — it is a block
    // container, so no ancestor's line boxes can have contained them.
    if !text_already_painted || node.line_boxes.is_some() {
        layers
            .inline_content
            .extend(
                collect_own_text(node)
                    .into_iter()
                    .map(PaintItem::Text)
                    .map(|item| DisplayItem {
                        item,
                        clip: inner,
                        filter: None,
                    }),
            );
    }
    layers
        .inline_content
        .extend(
            collect_own_image(node)
                .map(PaintItem::Image)
                .map(|item| DisplayItem {
                    item,
                    clip: inner,
                    filter: None,
                }),
        );

    for child in child_boxes(node) {
        // Suppression is inherited: inline layout flattens a whole inline
        // subtree, not just its top node.
        let child_flattened = if node.line_boxes.is_some() {
            text_flattened_into_parent(node, child)
        } else {
            text_already_painted
        };
        collect_into_layers(child, child_flattened, inner, node.rect, view, layers);
    }
}

/// Collect all background and border decorations from the layout tree.
pub fn collect_decorations(node: &LayoutNode) -> Vec<VisualDecoration> {
    let mut decorations = Vec::new();
    collect_decorations_internal(node, &mut decorations);
    decorations
}

/// This box's own backgrounds and borders, wherever they are painted.
///
/// One entry for an ordinary box. An inline box has no rect of its own — it
/// lives in the lines of the block that contains it — so it gets one entry per
/// line it appears on. See [`LayoutNode::inline_fragments`].
pub fn collect_own_decorations(node: &LayoutNode) -> Vec<VisualDecoration> {
    if node.inline_fragments.is_empty() {
        return collect_own_decoration(node).into_iter().collect();
    }
    let Some(shape) = decoration_of(node, node.rect) else {
        return Vec::new();
    };
    node.inline_fragments
        .iter()
        .map(|fragment| VisualDecoration {
            x: fragment.x,
            y: fragment.y,
            width: fragment.width,
            height: fragment.height,
            ..shape.clone()
        })
        .collect()
}

/// This box's own background and borders, if it paints any.
pub fn collect_own_decoration(node: &LayoutNode) -> Option<VisualDecoration> {
    let has_bg = node.background_color.is_some()
        || node.background_image.is_some()
        || node.mask_image.is_some();
    // `node.border` is already the *used* width, so a side with no style is 0.
    let has_border = (0..4).any(|i| node.border[i] > 0.0 && node.border_style[i].is_visible());
    if !(has_bg || has_border)
        || !node.visibility.is_painted()
        || node.rect.width < 2.0
        || node.rect.height < 2.0
    {
        return None;
    }

    decoration_of(node, node.rect)
}

/// What this box paints, in a given rectangle.
///
/// Split out so that an inline box's fragments and an ordinary box's rect are
/// described the same way — they differ only in where they are.
fn decoration_of(node: &LayoutNode, rect: Rect) -> Option<VisualDecoration> {
    if !node.visibility.is_painted() {
        return None;
    }
    Some(VisualDecoration {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        background_color: node.background_color,
        background_image: node.background_image.clone(),
        background_size: node.background_size,
        background_position: node.background_position,
        background_repeat: node.background_repeat,
        mask_image: node.mask_image.clone(),
        mask_size: node.mask_size,
        mask_position: node.mask_position,
        mask_repeat: node.mask_repeat,
        border_width: node.border,
        border_color: node.border_color,
        border_style: node.border_style,
        border_radius: node.border_radius,
    })
}

fn collect_decorations_internal(node: &LayoutNode, out: &mut Vec<VisualDecoration>) {
    out.extend(collect_own_decorations(node));

    for child in &node.children {
        collect_decorations_internal(child, out);
    }
    for abs_child in &node.absolute_children {
        collect_decorations_internal(abs_child, out);
    }
}

/// Information about a text node for rasterization.
#[derive(Clone, Debug)]
pub struct TextInfo {
    /// X position in layout space (pixels from left).
    pub x: f32,
    /// Y position in layout space (pixels from top).
    pub y: f32,
    /// Available width for text wrapping.
    pub width: f32,
    /// Text content to render.
    pub text: String,
    /// RGBA color (0-255 range).
    pub color: [u8; 4],
    /// Font size in pixels.
    pub font_size: f32,
    /// The `font-family` fallback chain, in CSS list form.
    pub font_family: String,
    /// Bold / italic / decoration flags for this run.
    pub text_style: crate::css::TextStyleFlags,
}

/// Collect all text nodes from the layout tree for rendering.
///
/// When a node has `line_boxes` (inline layout was computed), walks through
/// each LineBox's inline boxes and extracts TextInfo from `InlineBox::Text`
/// entries with positions derived from the parent rect origin, line y offset,
/// and accumulated horizontal offset within the line.
///
/// When `line_boxes` is None, falls back to the recursive tree walk for
/// block-level text nodes.
pub fn collect_text_nodes(node: &LayoutNode) -> Vec<TextInfo> {
    let mut texts = collect_own_text(node);

    for child in text_recursion_children(node) {
        texts.extend(collect_text_nodes(child));
    }

    // Also collect from absolutely positioned children
    for abs_child in &node.absolute_children {
        texts.extend(collect_text_nodes(abs_child));
    }

    texts
}

/// Whether `parent`'s line boxes have already flattened `child`'s text into
/// positioned runs.
///
/// Inline layout copies the text of an inline subtree into its container's line
/// boxes. The original nodes stay in the tree, but their text has already been
/// painted — from the line box, at the position line breaking gave it. Painting
/// it again from the child stacks a second copy on top, at whatever stale rect
/// the child was left with.
fn text_flattened_into_parent(parent: &LayoutNode, child: &LayoutNode) -> bool {
    // A replaced box is never flattened: its text is its content, painted
    // inside it, and the line around it only knows how much room it takes.
    !child.replaced
        && parent.line_boxes.is_some()
        && (matches!(
            child.display,
            DisplayType::Inline | DisplayType::InlineBlock
        ) || child.text.is_some())
}

/// The children whose text this node's own line boxes have *not* already
/// accounted for.
fn text_recursion_children(node: &LayoutNode) -> impl Iterator<Item = &LayoutNode> {
    node.children
        .iter()
        .filter(move |child| !text_flattened_into_parent(node, child))
}

/// The text belonging to this box itself — the runs in its own line boxes, or
/// its own block-level text — without descending into child boxes.
pub fn collect_own_text(node: &LayoutNode) -> Vec<TextInfo> {
    let mut texts = Vec::new();

    // `visibility: hidden` still occupies its layout box, so the subtree keeps
    // its geometry — only the text inside it goes uncollected. A descendant
    // that sets `visibility: visible` is a separate node and paints normally,
    // so the recursion below still has to run.
    let paint_own_text = node.visibility.is_painted();

    // If this node has inline layout (line_boxes), walk them instead of recursing
    // into children for text collection — the line boxes hold the authoritative
    // positions and word-split text fragments.
    if let Some(ref line_boxes) = node.line_boxes {
        let base_x = node.rect.x + node.padding[3] + node.border[3];
        let base_y = node.rect.y + node.padding[0] + node.border[0];

        for line in line_boxes {
            let line_y = base_y + line.y;
            let mut x_offset = base_x + line.x;

            for box_item in &line.boxes {
                match box_item {
                    InlineBox::Text {
                        text,
                        width,
                        color,
                        font_size,
                        font_family,
                        text_style,
                        ..
                    } => {
                        if paint_own_text && !text.trim().is_empty() {
                            // Use CSS `color` (foreground), default to black
                            let text_color = color.unwrap_or(node.color.unwrap_or([0, 0, 0, 255]));

                            texts.push(TextInfo {
                                x: x_offset,
                                y: line_y,
                                width: *width,
                                text: text.clone(),
                                color: text_color,
                                font_size: *font_size,
                                font_family: crate::css::font_stack_or_default(font_family)
                                    .to_string(),
                                text_style: text_style.merged_with(node.text_style),
                            });
                        }
                        x_offset += *width;
                    }
                    InlineBox::Element { width, .. } => {
                        // Inline elements are just spacing in the line — skip for text
                        x_offset += *width;
                    }
                    InlineBox::Whitespace { width, .. } => {
                        // Whitespace is just horizontal spacing — skip
                        x_offset += *width;
                    }
                    InlineBox::LineBreak => {}
                }
            }
        }
    } else if let Some(ref text) = node.text {
        // Fallback: no inline layout was computed, use the block-level approach.
        if paint_own_text
            && !text.trim().is_empty()
            && node.rect.width > 0.0
            && node.rect.height > 0.0
        {
            // Use CSS `color` (foreground) as text color, default to black
            let color = node.color.unwrap_or([0, 0, 0, 255]);

            // Text starts inside the box, not on its border. A field with 8px
            // of padding drew its value tight against the frame without this.
            let inset_x = node.padding[3] + node.border[3];
            let mut inset_y = node.padding[0] + node.border[0];

            // A control's one line of text sits in the middle of it. Anything
            // else starts at the top of its content, as a block does.
            if node.replaced {
                let inner = node.rect.height
                    - node.padding[0]
                    - node.padding[2]
                    - node.border[0]
                    - node.border[2];
                let line = node.font_size * 1.2;
                inset_y += ((inner - line) / 2.0).max(0.0);
            }

            texts.push(TextInfo {
                x: node.rect.x + inset_x,
                y: node.rect.y + inset_y,
                width: (node.rect.width - inset_x - node.padding[1] - node.border[1]).max(0.0),
                text: node.text_style.transform.apply(text).into_owned(),
                color,
                font_size: node.font_size,
                font_family: crate::css::font_stack_or_default(&node.font_family).to_string(),
                text_style: node.text_style,
            });
        }
    }

    texts
}

/// Information about an image that needs to be rendered.
#[derive(Clone, Debug)]
pub struct ImageInfo {
    /// X position in layout space (pixels from left).
    pub x: f32,
    /// Y position in layout space (pixels from top).
    pub y: f32,
    /// Width of the image display area.
    pub width: f32,
    /// Height of the image display area.
    pub height: f32,
    /// The source URL of the image.
    pub src: String,
    /// Whether the markup asked for this one to wait until it is scrolled near.
    pub lazy: bool,
}

/// An embedded document's box: which element it is, where it is, and what it
/// should be showing.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameBox {
    pub dom_node_id: u32,
    pub src: String,
    /// The border box of the embedding element.
    pub rect: Rect,
    /// The area the embedded document is laid out and painted in — inside the
    /// element's border and padding.
    pub content: Rect,
}

/// Collect the embedded documents of a laid-out page, in paint order.
pub fn collect_frame_boxes(node: &LayoutNode) -> Vec<FrameBox> {
    let mut out = Vec::new();
    collect_frame_boxes_inner(node, &mut out);
    out
}

fn collect_frame_boxes_inner(node: &LayoutNode, out: &mut Vec<FrameBox>) {
    if matches!(node.display, DisplayType::None) {
        return;
    }
    if let Some(src) = &node.frame_src
        && node.visibility.is_painted()
        && let Some(dom_node_id) = node.dom_node_id
    {
        out.push(FrameBox {
            dom_node_id,
            src: src.clone(),
            rect: node.rect,
            content: content_box(node),
        });
    }
    for child in node.children.iter().chain(node.absolute_children.iter()) {
        collect_frame_boxes_inner(child, out);
    }
}

/// The part of a box inside its border and padding.
fn content_box(node: &LayoutNode) -> Rect {
    Rect::new(
        node.rect.x + node.border[3] + node.padding[3],
        node.rect.y + node.border[0] + node.padding[0],
        (node.rect.width - node.border[1] - node.border[3] - node.padding[1] - node.padding[3])
            .max(0.0),
        (node.rect.height - node.border[0] - node.border[2] - node.padding[0] - node.padding[2])
            .max(0.0),
    )
}

/// A `<canvas>` box: which element it is, and where it is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasBox {
    pub dom_node_id: u32,
    pub rect: Rect,
}

/// Collect the canvases of a laid-out page, in paint order.
pub fn collect_canvas_boxes(node: &LayoutNode) -> Vec<CanvasBox> {
    let mut out = Vec::new();
    collect_canvas_boxes_inner(node, &mut out);
    out
}

fn collect_canvas_boxes_inner(node: &LayoutNode, out: &mut Vec<CanvasBox>) {
    if matches!(node.display, DisplayType::None) {
        return;
    }
    if node.is_canvas
        && node.visibility.is_painted()
        && let Some(dom_node_id) = node.dom_node_id
    {
        out.push(CanvasBox {
            dom_node_id,
            rect: node.rect,
        });
    }
    for child in node.children.iter().chain(node.absolute_children.iter()) {
        collect_canvas_boxes_inner(child, out);
    }
}

/// The kind of media element a box stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
}

/// A media element's box, for the painter that draws its chrome.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaBox {
    pub rect: Rect,
    pub kind: MediaKind,
    pub controls: bool,
    /// Whether a poster frame is being painted underneath, in which case the
    /// chrome must not black the box out.
    pub has_poster: bool,
}

/// Collect the media elements of a laid-out page, in paint order.
pub fn collect_media_boxes(node: &LayoutNode) -> Vec<MediaBox> {
    let mut out = Vec::new();
    collect_media_boxes_inner(node, &mut out);
    out
}

fn collect_media_boxes_inner(node: &LayoutNode, out: &mut Vec<MediaBox>) {
    if matches!(node.display, DisplayType::None) {
        return;
    }
    if let Some(kind) = node.media
        && node.visibility.is_painted()
    {
        out.push(MediaBox {
            rect: node.rect,
            kind,
            controls: node.media_controls,
            has_poster: node.image_src.is_some(),
        });
    }
    for child in node.children.iter().chain(node.absolute_children.iter()) {
        collect_media_boxes_inner(child, out);
    }
}

/// Collect all image nodes from the layout tree for rendering.
///
/// Walks the tree and extracts nodes that have an image_src with valid
/// dimensions. Each entry contains position, size, and image URL.
pub fn collect_image_nodes(node: &LayoutNode) -> Vec<ImageInfo> {
    let mut images = Vec::new();
    collect_image_nodes_inner(node, &mut images);
    images
}

/// The image this box replaces, if it is a replaced element that paints one.
pub fn collect_own_image(node: &LayoutNode) -> Option<ImageInfo> {
    if matches!(node.display, DisplayType::None) || !node.visibility.is_painted() {
        return None;
    }
    node.image_src.as_ref().map(|src| ImageInfo {
        x: node.rect.x,
        y: node.rect.y,
        width: node.rect.width,
        height: node.rect.height,
        src: src.clone(),
        lazy: node.lazy_image,
    })
}

fn collect_image_nodes_inner(node: &LayoutNode, images: &mut Vec<ImageInfo>) {
    if matches!(node.display, DisplayType::None) {
        return;
    }

    images.extend(collect_own_image(node));

    for child in &node.children {
        collect_image_nodes_inner(child, images);
    }

    for abs_child in &node.absolute_children {
        collect_image_nodes_inner(abs_child, images);
    }
}

/// Given a LineBox, return (line_top, baseline_y, line_bottom, line_height).
///
/// Returns the top edge of the line box, the baseline position for text
/// alignment, the bottom edge including descenders, and the total height.
pub fn line_box_metrics(line: &LineBox) -> (f32, f32, f32, f32) {
    let line_top = line.y;
    let baseline_y = line.baseline_y;
    let line_bottom = line.y + line.height;
    let line_height = line.height;
    (line_top, baseline_y, line_bottom, line_height)
}

/// Hit-test the layout tree for the CSS `cursor` in effect at a position.
///
/// Returns the innermost box's `cursor`. Because `cursor` inherits, a value set
/// on an ancestor has already been pushed down onto that box, so there is no
/// need to walk back up. `Auto` means the caller should fall back to the
/// element's role (link, text input, …).
pub fn hit_test_cursor(root: &LayoutNode, x: f32, y: f32) -> crate::css::Cursor {
    if !root.rect.contains(x, y) {
        return crate::css::Cursor::Auto;
    }

    // Absolutely positioned children paint on top, so they win the hit test.
    for abs_child in root.absolute_children.iter().rev() {
        if abs_child.rect.contains(x, y) {
            return hit_test_cursor(abs_child, x, y);
        }
    }

    for child in root.children.iter().rev() {
        if child.rect.contains(x, y) {
            let inner = hit_test_cursor(child, x, y);
            if inner != crate::css::Cursor::Auto {
                return inner;
            }
        }
    }

    root.cursor
}

/// Hit-test the layout tree for interactive elements at a given position.
///
/// Walks the tree in depth-first order (children first, since they render on top).
/// Also checks inline line boxes for text links and inline controls.
/// Returns the `InteractionType` of the topmost interactive element containing the point,
/// or `None` if no interactive element is found.
pub fn hit_test_interactive(root: &LayoutNode, x: f32, y: f32) -> Option<InteractionType> {
    if !root.rect.contains(x, y) {
        return None;
    }

    // Check absolutely positioned children first (they render on top of normal flow)
    for abs_child in root.absolute_children.iter().rev() {
        if let Some(found) = hit_test_interactive(abs_child, x, y) {
            return Some(found);
        }
    }

    // Check inline line_boxes for interactive elements (e.g. text links, inline buttons)
    if let Some(ref line_boxes) = root.line_boxes {
        let base_x = root.rect.x + root.padding[3] + root.border[3];
        let base_y = root.rect.y + root.padding[0] + root.border[0];

        for line in line_boxes {
            let line_top = base_y + line.y;
            let line_bottom = line_top + line.height;
            if y >= line_top && y <= line_bottom {
                let mut x_offset = base_x + line.x;
                for box_item in &line.boxes {
                    match box_item {
                        InlineBox::Text {
                            width,
                            interaction_type,
                            ..
                        } => {
                            if x >= x_offset && x <= x_offset + *width {
                                if *interaction_type != InteractionType::None {
                                    return Some(*interaction_type);
                                }
                            }
                            x_offset += *width;
                        }
                        InlineBox::Element {
                            width,
                            interaction_type,
                            ..
                        } => {
                            if x >= x_offset && x <= x_offset + *width {
                                if *interaction_type != InteractionType::None {
                                    return Some(*interaction_type);
                                }
                            }
                            x_offset += *width;
                        }
                        InlineBox::Whitespace { width, .. } => {
                            x_offset += *width;
                        }
                        InlineBox::LineBreak => {}
                    }
                }
            }
        }
    }

    // Check children (topmost/rendered-last wins)
    for child in root.children.iter().rev() {
        if child.rect.contains(x, y) {
            if let Some(found) = hit_test_interactive(child, x, y) {
                return Some(found);
            }
        }
    }

    // Check this node itself
    if root.interaction_type != InteractionType::None {
        return Some(root.interaction_type);
    }
    None
}

/// Hit-test the layout tree at a position and return all DOM node IDs along
/// the hit path (from root ancestor to deepest matching node).
///
/// Used for `:hover` evaluation and click event handling — the returned path
/// includes all ancestors of the element under the cursor.
pub fn hit_test_dom_path(root: &LayoutNode, x: f32, y: f32) -> Vec<u32> {
    let mut path = Vec::new();
    hit_test_dom_path_inner(root, x, y, &mut path);
    // Path is collected in root-to-leaf order (push before recurse).
    path
}

fn hit_test_dom_path_inner(node: &LayoutNode, x: f32, y: f32, path: &mut Vec<u32>) {
    if !node.rect.contains(x, y) {
        return;
    }

    // Record this node's DOM ID if it has one
    if let Some(id) = node.dom_node_id {
        if !path.contains(&id) {
            path.push(id);
        }
    }

    // Check absolute children first (they render on top of normal flow).
    let mut found = false;
    for abs_child in node.absolute_children.iter().rev() {
        if !found && abs_child.rect.contains(x, y) {
            hit_test_dom_path_inner(abs_child, x, y, path);
            found = true;
        }
    }

    // Check line_boxes for matching inline text/element DOM ID
    if !found {
        if let Some(ref line_boxes) = node.line_boxes {
            let base_x = node.rect.x + node.padding[3] + node.border[3];
            let base_y = node.rect.y + node.padding[0] + node.border[0];

            for line in line_boxes {
                let line_top = base_y + line.y;
                let line_bottom = line_top + line.height;
                if y >= line_top && y <= line_bottom {
                    let mut x_offset = base_x + line.x;
                    for box_item in &line.boxes {
                        match box_item {
                            InlineBox::Text {
                                width, dom_node_id, ..
                            } => {
                                if x >= x_offset && x <= x_offset + *width {
                                    if let Some(id) = dom_node_id {
                                        if !path.contains(id) {
                                            path.push(*id);
                                        }
                                        found = true;
                                        break;
                                    }
                                }
                                x_offset += *width;
                            }
                            InlineBox::Element {
                                child_index,
                                width,
                                dom_node_id,
                                ..
                            } => {
                                if x >= x_offset && x <= x_offset + *width {
                                    if let Some(id) = dom_node_id {
                                        // An element on a line still has a box
                                        // of its own, and things live inside
                                        // it: an inline-block button holds the
                                        // `<input type=submit>` that actually
                                        // sends the form, laid out over the
                                        // label. Stopping at the line would
                                        // leave every one of them unclickable,
                                        // so the element's own box is walked
                                        // into rather than merely named.
                                        match node
                                            .children
                                            .get(*child_index)
                                            .filter(|child| child.rect.contains(x, y))
                                        {
                                            Some(child) => {
                                                hit_test_dom_path_inner(child, x, y, path)
                                            }
                                            None => {
                                                if !path.contains(id) {
                                                    path.push(*id);
                                                }
                                            }
                                        }
                                        found = true;
                                        break;
                                    }
                                }
                                x_offset += *width;
                            }
                            InlineBox::Whitespace { width, .. } => {
                                x_offset += *width;
                            }
                            InlineBox::LineBreak => {}
                        }
                    }
                    if found {
                        break;
                    }
                }
            }
        }
    }

    // If no absolute child or inline child matched, try normal-flow children (last = on top).
    if !found {
        for child in node.children.iter().rev() {
            if child.rect.contains(x, y) {
                hit_test_dom_path_inner(child, x, y, path);
                break;
            }
        }
    }
}

#[cfg(test)]
mod scroll_and_sticky_tests {
    use super::*;

    /// A root box with one child at the given rect.
    fn root_with_child(child: LayoutNode) -> LayoutNode {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.background_color = Some([255, 255, 255, 255]);
        root.add_child(child);
        root
    }

    #[test]
    fn the_content_extent_reaches_past_the_root_box() {
        // A box wider than its container overflows it, and that overflow is
        // what a horizontal scrollbar exists to reach.
        let child = LayoutNode::new(Rect::new(0.0, 0.0, 2000.0, 100.0));
        let root = root_with_child(child);

        let (width, height) = content_extent(&root);
        assert_eq!(width, 2000.0);
        assert_eq!(height, 600.0, "the root itself is still counted");
    }

    #[test]
    fn a_clipped_subtree_does_not_extend_the_scroll_range() {
        // Content an `overflow: hidden` box hides is not reachable by scrolling
        // the page — otherwise every clipped carousel would give the window a
        // scrollbar leading to blank space.
        let mut clipper = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 100.0));
        clipper.overflow = Overflow::Hidden;
        clipper.add_child(LayoutNode::new(Rect::new(0.0, 0.0, 5000.0, 100.0)));

        let root = root_with_child(clipper);
        assert_eq!(content_extent(&root).0, 800.0);
    }

    /// A sticky box `top: 0` inside a tall section.
    /// A filtered box with a child, so a display list has a run to group.
    fn filtered_page(value: &str) -> LayoutNode {
        let mut child = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 20.0));
        child.background_color = Some([0, 0, 255, 255]);

        let mut filtered = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 50.0));
        filtered.background_color = Some([255, 0, 0, 255]);
        filtered.filter = crate::css::Filter::parse(value, crate::css::LengthContext::default());
        filtered.add_child(child);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(filtered);
        root
    }

    #[test]
    fn a_filter_reaches_every_item_of_its_subtree() {
        let list = build_display_list(&filtered_page("blur(2px)"));
        let filtered: Vec<_> = list.iter().filter(|e| e.filter.is_some()).collect();
        assert_eq!(
            filtered.len(),
            2,
            "the box and its child are both painted through it"
        );
        assert!(
            std::rc::Rc::ptr_eq(
                filtered[0].filter.as_ref().unwrap(),
                filtered[1].filter.as_ref().unwrap()
            ),
            "and share one allocation, so the painter can group them"
        );
    }

    #[test]
    fn an_unfiltered_page_stamps_nothing() {
        let list = build_display_list(&filtered_page("none"));
        assert!(!list.is_empty());
        assert!(list.iter().all(|entry| entry.filter.is_none()));
    }

    #[test]
    fn a_filtered_box_is_laid_out_where_it_would_be_unfiltered() {
        let plain = build_display_list(&filtered_page("none"));
        let blurred = build_display_list(&filtered_page("blur(4px)"));
        let boxes = |list: Vec<DisplayItem>| -> Vec<(f32, f32, f32, f32)> {
            list.into_iter()
                .filter_map(|entry| match entry.item {
                    PaintItem::Decoration(d) => Some((d.x, d.y, d.width, d.height)),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(boxes(plain), boxes(blurred));
    }

    #[test]
    fn the_innermost_filter_claims_an_item() {
        let mut inner = LayoutNode::new(Rect::new(0.0, 0.0, 50.0, 50.0));
        inner.background_color = Some([0, 255, 0, 255]);
        inner.filter = crate::css::Filter::parse("invert(1)", crate::css::LengthContext::default());

        let mut outer = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        outer.background_color = Some([255, 0, 0, 255]);
        outer.filter = crate::css::Filter::parse("blur(1px)", crate::css::LengthContext::default());
        outer.add_child(inner);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(outer);

        let list = build_display_list(&root);
        let green = list
            .iter()
            .find(|entry| {
                matches!(&entry.item, PaintItem::Decoration(d)
                    if d.background_color == Some([0, 255, 0, 255]))
            })
            .expect("the inner box paints");
        assert_eq!(
            green.filter.as_ref().unwrap().functions(),
            &[crate::css::FilterFn::Invert(1.0)]
        );
    }

    #[test]
    fn paint_bounds_gives_text_room_above_and_below_its_baseline() {
        let text = PaintItem::Text(TextInfo {
            text: "hi".to_string(),
            font_size: 10.0,
            x: 100.0,
            y: 100.0,
            width: 20.0,
            color: [0, 0, 0, 255],
            font_family: String::new(),
            text_style: crate::css::TextStyleFlags::default(),
        });
        let bounds = paint_bounds(&text);
        assert_eq!(bounds.x, 90.0);
        assert_eq!(bounds.y, 90.0);
        assert_eq!(bounds.height, 30.0);
    }

    fn sticky_page() -> LayoutNode {
        let mut section = LayoutNode::new(Rect::new(0.0, 100.0, 800.0, 1000.0));
        let mut header = LayoutNode::new(Rect::new(0.0, 100.0, 800.0, 40.0));
        header.position = PositionType::Sticky;
        header.offsets = [Some(0.0), None, None, None];
        header.background_color = Some([200, 0, 0, 255]);
        section.add_child(header);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 1200.0));
        root.add_child(section);
        root
    }

    /// Where the sticky header's background is painted at this scroll offset.
    fn header_y(root: &LayoutNode, scroll_y: f32) -> f32 {
        build_display_list_with_scroll(root, (0.0, scroll_y), (800.0, 600.0))
            .into_iter()
            .find_map(|entry| match entry.item {
                PaintItem::Decoration(d) if d.background_color == Some([200, 0, 0, 255]) => {
                    Some(d.y)
                }
                _ => None,
            })
            .expect("the sticky header paints a background")
    }

    #[test]
    fn a_sticky_box_stays_put_until_the_scroll_reaches_it() {
        let root = sticky_page();
        assert_eq!(header_y(&root, 0.0), 100.0);
        assert_eq!(
            header_y(&root, 50.0),
            100.0,
            "still below the top inset, so it scrolls away normally"
        );
    }

    #[test]
    fn a_sticky_box_follows_the_scroll_once_it_would_leave() {
        let root = sticky_page();
        // Scrolled 300px: the header would be at -200, so it is pushed back to
        // the viewport top, which in layout coordinates is the scroll offset.
        assert_eq!(header_y(&root, 300.0), 300.0);
        assert_eq!(header_y(&root, 700.0), 700.0);
    }

    #[test]
    fn a_sticky_box_is_pushed_out_by_the_end_of_its_containing_block() {
        // Its section ends at y=1100, so a header 40px tall can travel no
        // further than y=1060 however far the page scrolls.
        let root = sticky_page();
        assert_eq!(header_y(&root, 5000.0), 1060.0);
    }

    #[test]
    fn a_sticky_box_carries_its_text_with_it() {
        // The whole subtree moves as one; text left behind would land outside
        // the box that is supposed to contain it.
        let mut root = sticky_page();
        let mut text = LayoutNode::new(Rect::new(8.0, 108.0, 200.0, 20.0));
        text.text = Some("Section title".to_string());
        root.children[0].children[0].add_child(text);

        let list = build_display_list_with_scroll(&root, (0.0, 300.0), (800.0, 600.0));
        let text_y = list
            .into_iter()
            .find_map(|entry| match entry.item {
                PaintItem::Text(t) => Some(t.y),
                _ => None,
            })
            .expect("the header's text is painted");
        assert_eq!(text_y, 308.0, "moved by the same 200px as its box");
    }

    #[test]
    fn a_left_sticky_box_follows_horizontal_scrolling() {
        let mut cell = LayoutNode::new(Rect::new(0.0, 0.0, 120.0, 30.0));
        cell.position = PositionType::Sticky;
        cell.offsets = [None, None, None, Some(0.0)];
        cell.background_color = Some([0, 0, 200, 255]);

        let mut row = LayoutNode::new(Rect::new(0.0, 0.0, 3000.0, 30.0));
        row.add_child(cell);
        let root = root_with_child(row);

        let x = build_display_list_with_scroll(&root, (500.0, 0.0), (800.0, 600.0))
            .into_iter()
            .find_map(|entry| match entry.item {
                PaintItem::Decoration(d) if d.background_color == Some([0, 0, 200, 255]) => {
                    Some(d.x)
                }
                _ => None,
            })
            .expect("the sticky cell paints a background");
        assert_eq!(x, 500.0, "the frozen column tracks the horizontal scroll");
    }

    #[test]
    fn an_unscrolled_page_paints_exactly_as_before() {
        // `build_display_list` is the old entry point and many callers still
        // use it; sticky support must not have moved anything on a page that
        // is not scrolled.
        let root = sticky_page();
        let plain = build_display_list(&root);
        let scrolled = build_display_list_with_scroll(&root, (0.0, 0.0), (800.0, 600.0));
        assert_eq!(plain.len(), scrolled.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grid_min_content_max_content_layout() {
        let mut grid =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Grid);
        grid.grid_columns = vec![
            GridTrack::MinContent,
            GridTrack::Fr(1.0),
            GridTrack::Fixed(100.0),
        ];

        let mut item1 = LayoutNode::new(Rect::new(0.0, 0.0, 50.0, 20.0));
        item1.explicit_width = Some(80.0);
        let item2 = LayoutNode::new(Rect::new(0.0, 0.0, 10.0, 20.0));
        let item3 = LayoutNode::new(Rect::new(0.0, 0.0, 10.0, 20.0));

        grid.add_child(item1);
        grid.add_child(item2);
        grid.add_child(item3);

        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut grid, 500.0, &mut renderer);

        // Column 0 is min-content = 80.0
        // Column 2 is fixed = 100.0
        // Column 1 is 1fr = 500 - 80 - 100 = 320.0
        assert_eq!(grid.children[0].rect.width, 80.0);
        assert_eq!(grid.children[0].rect.x, 0.0);
        assert_eq!(grid.children[1].rect.width, 320.0);
        assert_eq!(grid.children[1].rect.x, 80.0);
        assert_eq!(grid.children[2].rect.width, 100.0);
        assert_eq!(grid.children[2].rect.x, 400.0);
    }

    #[test]
    fn test_grid_nested_flex_layout() {
        let mut grid =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Grid);
        grid.grid_columns = vec![GridTrack::Fixed(200.0), GridTrack::Fr(1.0)];

        let mut flex_item =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Flex);
        let mut f1 = LayoutNode::new(Rect::new(0.0, 0.0, 50.0, 30.0));
        f1.flex_grow = 1.0;
        let mut f2 = LayoutNode::new(Rect::new(0.0, 0.0, 50.0, 30.0));
        f2.flex_grow = 1.0;
        flex_item.add_child(f1);
        flex_item.add_child(f2);

        let other_item = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 50.0));

        grid.add_child(flex_item);
        grid.add_child(other_item);

        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut grid, 600.0, &mut renderer);

        assert_eq!(grid.children[0].rect.width, 200.0);
        assert_eq!(grid.children[1].rect.width, 400.0);
        // Inside flex item, the two items share 200px -> 100px each
        assert_eq!(grid.children[0].children[0].rect.width, 100.0);
        assert_eq!(grid.children[0].children[1].rect.width, 100.0);
    }

    #[test]
    fn test_align_self_overrides_align_items() {
        let mut flex =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 400.0, 100.0), DisplayType::Flex);
        flex.align_items = AlignItems::FlexStart;

        let mut item1 = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 40.0));
        item1.align_self = Some(crate::css::AlignSelf::FlexEnd);

        let item2 = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 40.0));

        flex.add_child(item1);
        flex.add_child(item2);

        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut flex, 400.0, &mut renderer);

        // Item 1 align-self: flex-end -> y offset = 100 - 40 = 60
        assert_eq!(flex.children[0].rect.y, 60.0);
        // Item 2 align-items: flex-start -> y offset = 0
        assert_eq!(flex.children[1].rect.y, 0.0);
    }

    #[test]
    fn test_table_2x2_basic_layout() {
        let mut table =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Table);
        table.explicit_width = Some(400.0);

        let mut row1 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableRow);
        let mut cell1 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        cell1.padding = [5.0; 4];
        let mut cell2 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        cell2.padding = [5.0; 4];
        row1.add_child(cell1);
        row1.add_child(cell2);

        let mut row2 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableRow);
        let mut cell3 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        cell3.padding = [5.0; 4];
        let mut cell4 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        cell4.padding = [5.0; 4];
        row2.add_child(cell3);
        row2.add_child(cell4);

        table.add_child(row1);
        table.add_child(row2);

        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut table, 800.0, &mut renderer);

        assert_eq!(table.rect.width, 400.0);
        // Each column should be 200.0 wide
        assert_eq!(table.children[0].children[0].rect.width, 200.0);
        assert_eq!(table.children[0].children[1].rect.width, 200.0);
        assert_eq!(table.children[0].children[0].rect.x, 0.0);
        assert_eq!(table.children[0].children[1].rect.x, 200.0);

        // Row 2 starts below row 1
        let row1_h = table.children[0].rect.height;
        assert!(row1_h > 0.0);
        assert_eq!(table.children[1].rect.y, row1_h);
        assert_eq!(table.children[1].children[0].rect.x, 0.0);
        assert_eq!(table.children[1].children[1].rect.x, 200.0);
    }

    #[test]
    fn test_table_with_thead_tbody() {
        let mut table =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Table);
        table.explicit_width = Some(600.0);

        let mut thead = LayoutNode::new_with_display(
            Rect::new(0.0, 0.0, 0.0, 0.0),
            DisplayType::TableHeaderGroup,
        );
        let mut head_row =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableRow);
        let th1 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        let th2 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        let th3 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        head_row.add_child(th1);
        head_row.add_child(th2);
        head_row.add_child(th3);
        thead.add_child(head_row);

        let mut tbody =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableRowGroup);
        let mut body_row =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableRow);
        let td1 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        let td2 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        let td3 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::TableCell);
        body_row.add_child(td1);
        body_row.add_child(td2);
        body_row.add_child(td3);
        tbody.add_child(body_row);

        table.add_child(thead);
        table.add_child(tbody);

        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut table, 800.0, &mut renderer);

        assert_eq!(table.rect.width, 600.0);
        // 3 columns: 200.0 each
        assert_eq!(table.children[0].children[0].children[0].rect.width, 200.0);
        assert_eq!(table.children[0].children[0].children[1].rect.width, 200.0);
        assert_eq!(table.children[0].children[0].children[2].rect.width, 200.0);

        let thead_h = table.children[0].rect.height;
        assert_eq!(table.children[1].children[0].rect.y, thead_h);
    }

    #[test]
    fn test_float_left_and_clear() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut float_node =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        float_node.float = FloatType::Left;
        float_node.explicit_width = Some(200.0);
        float_node.padding = [10.0; 4];

        let mut clear_node =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        clear_node.clear = ClearType::Left;
        clear_node.padding = [10.0; 4];

        root.add_child(float_node);
        root.add_child(clear_node);

        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut root, 800.0, &mut renderer);

        // The float sits at the top and is its own padding tall — 10px above
        // and 10px below nothing. It used to come out 40 because the height
        // measure added the box's padding and the caller added it again; the
        // numbers here were written down as the bug rather than as the rule.
        assert_eq!(root.children[0].rect.y, 0.0);
        assert_eq!(root.children[0].rect.height, 20.0);

        // And the box that clears it starts below it.
        assert_eq!(root.children[1].rect.y, 20.0);
    }

    use super::*;

    /// Helper to run compute_layout with a fresh TextRenderer for tests.
    fn test_compute_layout(root: &mut LayoutNode, page_width: f32) {
        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(root, page_width, &mut renderer);
    }

    #[test]
    fn rect_contains() {
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        assert!(rect.contains(50.0, 50.0));
        assert!(!rect.contains(101.0, 101.0));
    }

    #[test]
    fn layout_node_add_child() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        root.add_child(LayoutNode::new(Rect::new(10.0, 10.0, 80.0, 80.0)));
        assert_eq!(root.children.len(), 1);
    }

    #[test]
    fn rect_right_and_bottom() {
        let rect = Rect::new(10.0, 20.0, 100.0, 50.0);
        assert_eq!(rect.right(), 110.0);
        assert_eq!(rect.bottom(), 70.0);
    }

    #[test]
    fn rect_union() {
        let a = Rect::new(0.0, 0.0, 100.0, 100.0);
        let b = Rect::new(50.0, 50.0, 100.0, 100.0);
        let u = a.union(&b);
        assert_eq!(u.x, 0.0);
        assert_eq!(u.y, 0.0);
        assert_eq!(u.width, 150.0);
        assert_eq!(u.height, 150.0);
    }

    #[test]
    fn rect_intersect_overlap() {
        let a = Rect::new(0.0, 0.0, 100.0, 100.0);
        let b = Rect::new(50.0, 50.0, 100.0, 100.0);
        let inter = a.intersect(&b);
        assert!(inter.is_some());
        let inter = inter.unwrap();
        assert_eq!(inter.x, 50.0);
        assert_eq!(inter.y, 50.0);
        assert_eq!(inter.width, 50.0);
        assert_eq!(inter.height, 50.0);
    }

    #[test]
    fn rect_intersect_no_overlap() {
        let a = Rect::new(0.0, 0.0, 10.0, 10.0);
        let b = Rect::new(20.0, 20.0, 10.0, 10.0);
        assert!(a.intersect(&b).is_none());
    }

    #[test]
    fn rect_area() {
        let rect = Rect::new(0.0, 0.0, 10.0, 20.0);
        assert_eq!(rect.area(), 200.0);
    }

    #[test]
    fn layout_node_content_box() {
        let mut node = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        node.padding = [10.0; 4];
        node.border = [5.0; 4];
        node.margin = [0.0; 4];
        let cb = node.content_box();
        assert_eq!(cb.x, 15.0);
        assert_eq!(cb.y, 15.0);
        assert_eq!(cb.width, 70.0);
        assert_eq!(cb.height, 70.0);
    }

    #[test]
    fn layout_node_with_display() {
        let node =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 100.0, 100.0), DisplayType::Inline);
        assert_eq!(node.display, DisplayType::Inline);
    }

    #[test]
    fn compute_block_layout_stacking() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];

        let child1 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        root.add_child(child1);
        let child2 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);
        // child1 should start below root padding
        assert!(root.children[0].rect.y >= 10.0);
        // child2 should be below child1
        assert!(root.children[1].rect.y >= root.children[0].rect.y);
    }

    #[test]
    fn collect_render_rects_returns_colored_nodes() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(10.0, 10.0, 780.0, 50.0));
        child1.background_color = Some([255, 0, 0, 255]);

        let child2 = LayoutNode::new(Rect::new(10.0, 70.0, 780.0, 50.0));

        root.add_child(child1);
        root.add_child(child2);

        let rects = collect_render_rects(&root);
        // Should only include the colored child (child1)
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].1, Some([255, 0, 0, 255]));
    }

    #[test]
    fn collect_render_rects_recurses() {
        let mut grandchild = LayoutNode::new(Rect::new(20.0, 20.0, 100.0, 100.0));
        grandchild.background_color = Some([0, 0, 255, 255]);

        let mut child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 200.0));
        child.add_child(grandchild);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(child);

        let rects = collect_render_rects(&root);
        // Should find the grandchild through recursion
        assert!(!rects.is_empty());
        assert_eq!(rects[0].1, Some([0, 0, 255, 255]));
    }

    // ------ Flexbox Layout Tests ------

    #[test]
    fn test_flex_row_basic() {
        // Two flex items should be positioned side by side (horizontally)
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_direction = FlexDirection::Row;
        root.padding = [0.0; 4];

        let child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        let child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Both children have basis=0 and no grow ↁEboth get full container width split evenly via shrink
        // Actually with no grow, no basis, the free_space = 800 - 0 = 800 > 0 but total_grow = 0
        // So no distribution happens, items stay at 0 width. Let's verify horizontal positioning:
        assert!(root.children[0].rect.x <= root.children[1].rect.x);
        // Children start at parent_x (padding=0)
        assert_eq!(root.children[0].rect.x, 0.0);
    }

    #[test]
    fn test_flex_row_with_grow() {
        // Two flex items with flex-grow: 1 should split free space evenly
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_direction = FlexDirection::Row;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child1.flex_grow = 1.0;
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child2.flex_grow = 1.0;

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Each should get ~400px width (half of 800)
        assert!((root.children[0].rect.width - 400.0).abs() < 1.0);
        assert!((root.children[1].rect.width - 400.0).abs() < 1.0);
        // Second child should be to the right of first
        assert!(root.children[1].rect.x >= root.children[0].rect.x);
    }

    #[test]
    fn test_flex_grow_weighted() {
        // grow:2 and grow:1 ↁE2:1 ratio of free space
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 900.0, 0.0));
        root.display = DisplayType::Flex;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child1.flex_grow = 2.0;
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child2.flex_grow = 1.0;

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 900.0);

        // 2:1 ratio ↁEchild1 gets 600px, child2 gets 300px
        assert!((root.children[0].rect.width - 600.0).abs() < 1.0);
        assert!((root.children[1].rect.width - 300.0).abs() < 1.0);
    }

    #[test]
    fn test_flex_column_direction() {
        // Column direction: children stacked vertically, full width
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_direction = FlexDirection::Column;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 100.0));
        child1.flex_basis = FlexBasis::Pixels(100.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(50.0);

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Children should have full width
        assert!((root.children[0].rect.width - 800.0).abs() < 1.0);
        // child1 should be at top, child2 below
        assert_eq!(root.children[0].rect.y, 0.0);
        assert!(root.children[1].rect.y >= root.children[0].rect.y);
    }

    #[test]
    fn test_justify_space_between() {
        // Three items: first at x=0, last at right edge, middle evenly spaced
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 600.0, 0.0));
        root.display = DisplayType::Flex;
        root.justify_content = JustifyContent::SpaceBetween;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child1.flex_basis = FlexBasis::Pixels(0.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child2.flex_basis = FlexBasis::Pixels(0.0);
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child3.flex_basis = FlexBasis::Pixels(0.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);

        test_compute_layout(&mut root, 600.0);

        // All items have 0 basis + no grow ↁEall at width 0
        // Space between: 600px / 2 gaps = 300px per gap
        assert!((root.children[0].rect.x - 0.0).abs() < 1.0);
        assert!((root.children[1].rect.x - 300.0).abs() < 1.0);
        assert!((root.children[2].rect.x - 600.0).abs() < 1.0);
    }

    #[test]
    fn test_justify_center() {
        // Single item should be centered
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.justify_content = JustifyContent::Center;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 0.0));
        child1.flex_basis = FlexBasis::Pixels(200.0);

        root.add_child(child1);

        test_compute_layout(&mut root, 800.0);

        // Item should be centered: (800 - 200) / 2 = 300 offset
        assert!((root.children[0].rect.x - 300.0).abs() < 1.0);
    }

    #[test]
    fn test_flex_shrink_overflow() {
        // Total basis (600+400=1000) exceeds container (800) ↁEshrink proportionally
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child1.flex_basis = FlexBasis::Pixels(600.0);
        child1.flex_shrink = 1.0;
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child2.flex_basis = FlexBasis::Pixels(400.0);
        child2.flex_shrink = 1.0;

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Overflow = 200px. Shrink weight: 1*600=600 and 1*400=400, total=1000
        // child1 shrinks by: 200 * 600/1000 = 120 ↁEwidth = 480
        // child2 shrinks by: 200 * 400/1000 = 80 ↁEwidth = 320
        assert!((root.children[0].rect.width - 480.0).abs() < 2.0);
        assert!((root.children[1].rect.width - 320.0).abs() < 2.0);
    }

    #[test]
    fn test_flex_with_basis_and_grow() {
        // basis: 100 + 100 = 200, container: 800 ↁEfree_space = 600, split by grow 1:1
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child1.flex_basis = FlexBasis::Pixels(100.0);
        child1.flex_grow = 1.0;
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child2.flex_basis = FlexBasis::Pixels(100.0);
        child2.flex_grow = 1.0;

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Each gets: 100 + (600/2) = 400px
        assert!((root.children[0].rect.width - 400.0).abs() < 1.0);
        assert!((root.children[1].rect.width - 400.0).abs() < 1.0);
    }

    // ---- Flexbox Part 2: Multi-line wrap, gap, align-content ----

    #[test]
    fn test_flex_no_wrap_unchanged() {
        // Regression: single-line flexbox behavior unchanged when nowrap
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::NoWrap;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 100.0));
        child1.flex_basis = FlexBasis::Pixels(300.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 80.0));
        child2.flex_basis = FlexBasis::Pixels(200.0);

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Both on same line, side by side
        assert_eq!(root.children[0].rect.x, 0.0);
        assert!(root.children[1].rect.x > root.children[0].rect.x);
        // Both at same y (within tolerance for cross-size differences)
        assert!((root.children[0].rect.y - root.children[1].rect.y).abs() < 1.0);
    }

    #[test]
    fn test_flex_wrap_basic() {
        // Three items, each ~300px basis in 800px container ↁEthird wraps to second line
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(300.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 60.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 40.0));
        child3.flex_basis = FlexBasis::Pixels(300.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);

        test_compute_layout(&mut root, 800.0);

        // First two items on line 1 (y ≁E0)
        assert!((root.children[0].rect.y - 0.0).abs() < 1.0);
        assert!((root.children[1].rect.y - 0.0).abs() < 1.0);
        // Third item wraps to line 2 (y > first line items height)
        assert!(root.children[2].rect.y > root.children[0].rect.y);
        // Third item starts at x=0 on the new line
        assert!((root.children[2].rect.x - 0.0).abs() < 1.0);
    }

    #[test]
    fn test_flex_wrap_two_lines_grow() {
        // Two items per line, flex-grow distributes within each line independently
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 200.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.padding = [0.0; 4];

        // Line 1: two items with basis 500 total, grow=1 each ↁEfill 800
        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(200.0);
        child1.flex_grow = 1.0;
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);
        child2.flex_grow = 1.0;

        // Line 2: two items with basis 700 total, grow=1 each ↁEfill 800
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 350.0, 50.0));
        child3.flex_basis = FlexBasis::Pixels(350.0);
        child3.flex_grow = 1.0;
        let mut child4 = LayoutNode::new(Rect::new(0.0, 0.0, 350.0, 50.0));
        child4.flex_basis = FlexBasis::Pixels(350.0);
        child4.flex_grow = 1.0;

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);
        root.add_child(child4);

        test_compute_layout(&mut root, 800.0);

        // Line 1: basis total = 500, free = 300. Each grows by 150 ↁEwidths: 350, 450
        assert!((root.children[0].rect.width - 350.0).abs() < 2.0);
        assert!((root.children[1].rect.width - 450.0).abs() < 2.0);
        // Line 2: basis total = 700, free = 100. Each grows by 50 ↁEwidths: 400, 400
        assert!((root.children[2].rect.width - 400.0).abs() < 2.0);
        assert!((root.children[3].rect.width - 400.0).abs() < 2.0);
        // Items on line 2 have larger y
        assert!(root.children[2].rect.y > root.children[0].rect.y);
    }

    #[test]
    fn test_flex_wrap_reverse() {
        // wrap-reverse: first line appears at bottom of content area
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::WrapReverse;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(300.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 60.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 40.0));
        child3.flex_basis = FlexBasis::Pixels(300.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);

        test_compute_layout(&mut root, 800.0);

        // With wrap-reverse, the first line is placed at the bottom, but our implementation
        // shifts all children up so y >= 0. The key: child3 (on line 2 in normal order) should
        // appear ABOVE child1 and child2 visually because wrap-reverse reverses line stacking.
        // After shift correction, all y >= 0.
        assert!(root.children[0].rect.y >= 0.0);
        assert!(root.children[1].rect.y >= 0.0);
        // First two items are on the same (reversed) line
        assert!((root.children[0].rect.y - root.children[1].rect.y).abs() < 1.0);
        // Third item wraps, and in wrap-reverse should be above them
        assert!(root.children[2].rect.y < root.children[0].rect.y);
    }

    #[test]
    fn test_gap_column_axis() {
        // column_gap adds space between items on the main axis (row direction)
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.column_gap = 20.0; // 20px gap between columns
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(200.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(200.0);

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // child1 starts at x=0, child2 should start at x=200+20=220
        assert!((root.children[0].rect.x - 0.0).abs() < 1.0);
        assert!((root.children[1].rect.x - 220.0).abs() < 2.0);
    }

    #[test]
    fn test_gap_row_axis() {
        // row_gap adds space between flex lines (cross-axis in row direction)
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.row_gap = 16.0;
        root.padding = [0.0; 4];

        // First line: two items that fit
        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(400.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 60.0));
        child2.flex_basis = FlexBasis::Pixels(400.0);

        // Third item wraps to line 2
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 40.0));
        child3.flex_basis = FlexBasis::Pixels(300.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);

        test_compute_layout(&mut root, 800.0);

        // Line 1 items at y=0
        assert!((root.children[0].rect.y - 0.0).abs() < 1.0);
        assert!((root.children[1].rect.y - 0.0).abs() < 1.0);
        // Line 2 item should start at y = max(line1 cross_size) + row_gap
        // child1 cross ~50, child2 cross ~60 ↁEline height ≁E60 + 16 gap = 76
        assert!(root.children[2].rect.y >= root.children[1].rect.bottom());
        // Verify the gap is included: child3.y should be > child2.bottom() by row_gap
        let gap_between = root.children[2].rect.y - root.children[1].rect.bottom();
        assert!((gap_between - 16.0).abs() < 1.0); // gap should equal row_gap, within float tolerance
    }

    #[test]
    fn test_gap_with_grow() {
        // Gap subtracts from free space before grow distribution
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 840.0, 0.0));
        root.display = DisplayType::Flex;
        root.column_gap = 20.0; // One gap between two items
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(100.0);
        child1.flex_grow = 1.0;
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(100.0);
        child2.flex_grow = 1.0;

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 840.0);

        // Total basis = 200, gap = 20, free_space = 840 - 200 - 20 = 620
        // Each grows by 310 ↁEwidths: 410, 410
        assert!((root.children[0].rect.width - 410.0).abs() < 2.0);
        assert!((root.children[1].rect.width - 410.0).abs() < 2.0);
        // child2.x should be at 410 + 20 = 430
        assert!((root.children[1].rect.x - 430.0).abs() < 2.0);
    }

    #[test]
    fn test_align_content_center() {
        // Two lines centered vertically within a container with explicit height
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 300.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.align_content = AlignContent::Center;
        root.padding = [0.0; 4];

        // Line 1: two items totaling 800px (fills container exactly)
        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 500.0, 40.0));
        child1.flex_basis = FlexBasis::Pixels(500.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);

        // Line 2: one item that wraps
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 40.0));
        child3.flex_basis = FlexBasis::Pixels(400.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);

        test_compute_layout(&mut root, 800.0);

        // Lines total cross-size ≁Emax(50, 50) + max(40, 0) = ~90 (plus gaps)
        // Container height is 300, so excess ≁E210px should be distributed as centering
        // First line items should be pushed down by about half the excess
        assert!(root.children[0].rect.y > 50.0); // shifted down from top
        // Second line should also be below first line
        assert!(root.children[2].rect.y > root.children[0].rect.y);
    }

    #[test]
    fn test_align_content_space_between() {
        // Two lines pushed to top and bottom of container
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 400.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.align_content = AlignContent::SpaceBetween;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 500.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(500.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 60.0));
        child2.flex_basis = FlexBasis::Pixels(400.0);

        // Wraps to line 2
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child3.flex_basis = FlexBasis::Pixels(300.0);
        let mut child4 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 40.0));
        child4.flex_basis = FlexBasis::Pixels(200.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);
        root.add_child(child4);

        test_compute_layout(&mut root, 800.0);

        // Line 1 (child[0]) at top, line 2 (child[1],child[2]) in middle,
        // line 3 (child[3]) pushed to bottom area by SpaceBetween
        assert!((root.children[0].rect.y - 0.0).abs() < 1.0);
        assert!(root.children[2].rect.y > root.children[0].rect.y);
        // Line 3 item (child[3]) should be near the bottom of the container
        assert!(root.children[3].rect.y > 200.0);
    }

    #[test]
    fn test_justify_per_line() {
        // Justify-content applied independently per line, not across all children
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.justify_content = JustifyContent::Center;
        root.padding = [0.0; 4];

        // Line 1: two items (600 total), centered ↁEoffset of 100px
        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(300.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);

        // Line 2: one item (400), centered ↁEoffset of 200px
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 50.0));
        child3.flex_basis = FlexBasis::Pixels(400.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);

        test_compute_layout(&mut root, 800.0);

        // Line 1: total width 600, centered ↁEx starts at (800-600)/2 = 100
        assert!((root.children[0].rect.x - 100.0).abs() < 2.0);
        // Line 2: total width 400, centered ↁEx starts at (800-400)/2 = 200
        assert!((root.children[2].rect.x - 200.0).abs() < 2.0);
    }

    #[test]
    fn test_flex_wrap_single_item_overflow() {
        // Single item wider than container still gets its own line
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 600.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 50.0));
        child1.flex_basis = FlexBasis::Pixels(200.0);
        // This item is wider than the container itself
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 700.0, 60.0));
        child2.flex_basis = FlexBasis::Pixels(700.0);

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 600.0);

        // child1 on line 1 at x=0, y=0
        assert!((root.children[0].rect.x - 0.0).abs() < 1.0);
        assert!((root.children[0].rect.y - 0.0).abs() < 1.0);
        // child2 overflows but gets its own line (forced wrap)
        assert!(root.children[1].rect.y > root.children[0].rect.y);
        assert!((root.children[1].rect.x - 0.0).abs() < 1.0);
        // Width is still set to basis even though it overflows
        assert!((root.children[1].rect.width - 700.0).abs() < 2.0);
    }

    #[test]
    fn test_align_content_stretch() {
        // Lines get extra cross-size distributed equally
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 400.0));
        root.display = DisplayType::Flex;
        root.flex_wrap = FlexWrap::Wrap;
        root.align_content = AlignContent::Stretch;
        root.padding = [0.0; 4];

        // Line 1: fills container width
        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 500.0, 40.0));
        child1.flex_basis = FlexBasis::Pixels(500.0);
        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 300.0, 50.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);

        // Line 2: wraps
        let mut child3 = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 30.0));
        child3.flex_basis = FlexBasis::Pixels(400.0);
        let mut child4 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 45.0));
        child4.flex_basis = FlexBasis::Pixels(200.0);

        root.add_child(child1);
        root.add_child(child2);
        root.add_child(child3);
        root.add_child(child4);

        test_compute_layout(&mut root, 800.0);

        // With stretch, extra height is distributed to each line's items
        // Original line heights: ~50 and ~45, with gap. Container = 400.
        // Each line gets extra height added to item rect heights
        let line1_h = root.children[0]
            .rect
            .height
            .max(root.children[1].rect.height);
        let line2_h = root.children[2]
            .rect
            .height
            .max(root.children[3].rect.height);
        // Both lines should have grown from their original sizes
        assert!(line1_h > 50.0 || (line1_h - 50.0).abs() < 1.0);
        assert!(line2_h > 45.0 || (line2_h - 45.0).abs() < 1.0);
    }

    #[test]
    fn collect_text_nodes_finds_text() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut text_child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 30.0));
        text_child.text = Some("Hello".to_string());

        let empty_child = LayoutNode::new(Rect::new(10.0, 50.0, 200.0, 30.0));
        // No text  Eshould be skipped

        root.add_child(text_child);
        root.add_child(empty_child);

        let texts = collect_text_nodes(&root);
        assert_eq!(texts.len(), 1, "Only one node has text");
        assert_eq!(texts[0].text, "Hello");
        assert!((texts[0].x - 10.0).abs() < 0.001);
        assert!((texts[0].y - 10.0).abs() < 0.001);
    }

    #[test]
    fn hit_test_cursor_returns_the_innermost_declared_cursor() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.cursor = crate::css::Cursor::Pointer;

        let mut inner = LayoutNode::new(Rect::new(50.0, 50.0, 50.0, 50.0));
        inner.cursor = crate::css::Cursor::NotAllowed;
        root.add_child(inner);

        assert_eq!(
            hit_test_cursor(&root, 60.0, 60.0),
            crate::css::Cursor::NotAllowed,
            "the innermost box wins"
        );
        assert_eq!(
            hit_test_cursor(&root, 10.0, 10.0),
            crate::css::Cursor::Pointer,
            "outside the child, the container's cursor applies"
        );
        assert_eq!(
            hit_test_cursor(&root, 500.0, 500.0),
            crate::css::Cursor::Auto,
            "off the page there is nothing to defer to"
        );
    }

    #[test]
    fn hit_test_cursor_skips_children_that_left_it_auto() {
        // `cursor` inherits, so a child at `auto` really did not set one — the
        // container's value must still show through.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.cursor = crate::css::Cursor::Grab;
        root.add_child(LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0)));

        assert_eq!(hit_test_cursor(&root, 10.0, 10.0), crate::css::Cursor::Grab);
    }

    #[test]
    fn collect_text_nodes_carries_the_font_family() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut styled = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 30.0));
        styled.text = Some("code()".to_string());
        styled.font_family = "Courier New, monospace".to_string();

        let mut unstyled = LayoutNode::new(Rect::new(0.0, 40.0, 200.0, 30.0));
        unstyled.text = Some("prose".to_string());

        root.add_child(styled);
        root.add_child(unstyled);

        let texts = collect_text_nodes(&root);
        assert_eq!(texts[0].font_family, "Courier New, monospace");
        assert_eq!(
            texts[1].font_family,
            crate::css::DEFAULT_FONT_FAMILY,
            "an unset family must resolve rather than reach the rasterizer empty"
        );
    }

    #[test]
    fn inline_runs_inherit_the_containers_font_family() {
        let mut parent = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 100.0));
        parent.font_family = "Meiryo, sans-serif".to_string();
        parent.font_size = 16.0;

        let mut text_child = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        text_child.text = Some("hello".to_string());
        text_child.display = DisplayType::Inline;

        let boxes = build_inline_boxes(&parent, std::slice::from_ref(&text_child));
        match &boxes[0] {
            InlineBox::Text { font_family, .. } => {
                assert_eq!(font_family, "Meiryo, sans-serif")
            }
            other => panic!("expected a text run, got {other:?}"),
        }
    }

    #[test]
    fn collect_text_nodes_skips_whitespace_only() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut ws_child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 30.0));
        ws_child.text = Some("   ".to_string());

        root.add_child(ws_child);

        let texts = collect_text_nodes(&root);
        assert!(texts.is_empty(), "Whitespace-only text is skipped");
    }

    #[test]
    fn collect_text_nodes_skips_zero_dimensions() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut zero_child = LayoutNode::new(Rect::new(10.0, 10.0, 0.0, 0.0));
        zero_child.text = Some("Hidden".to_string());

        root.add_child(zero_child);

        let texts = collect_text_nodes(&root);
        assert!(texts.is_empty(), "Zero-dimension text nodes are skipped");
    }

    /// Build an absolutely positioned child with the given z-index and marker text.
    fn abs_child(z: Option<i32>, text: &str) -> LayoutNode {
        let mut n = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 50.0));
        n.position = PositionType::Absolute;
        n.z_index = z;
        n.text = Some(text.to_string());
        n
    }

    #[test]
    fn absolute_children_paint_in_z_index_order() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(abs_child(Some(5), "top"));
        root.add_child(abs_child(Some(-1), "bottom"));
        root.add_child(abs_child(Some(1), "middle"));

        extract_absolute_children(&mut root);

        let order: Vec<&str> = root
            .absolute_children
            .iter()
            .map(|c| c.text.as_deref().unwrap())
            .collect();
        assert_eq!(order, vec!["bottom", "middle", "top"]);
    }

    #[test]
    fn equal_z_index_keeps_document_order() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(abs_child(Some(2), "first"));
        root.add_child(abs_child(Some(2), "second"));
        // `auto` participates as 0, so it sorts below both.
        root.add_child(abs_child(None, "auto"));

        extract_absolute_children(&mut root);

        let order: Vec<&str> = root
            .absolute_children
            .iter()
            .map(|c| c.text.as_deref().unwrap())
            .collect();
        assert_eq!(order, vec!["auto", "first", "second"]);
    }

    /// The text of each paint item, in paint order, for readable assertions.
    fn paint_order(root: &LayoutNode) -> Vec<String> {
        build_display_list(root)
            .into_iter()
            .filter_map(|entry| match entry.item {
                PaintItem::Text(t) => Some(t.text),
                _ => None,
            })
            .collect()
    }

    /// A block with text, laid out at the given rect.
    fn text_block(text: &str, y: f32) -> LayoutNode {
        let mut n = LayoutNode::new(Rect::new(0.0, y, 100.0, 50.0));
        n.text = Some(text.to_string());
        n
    }

    /// A block with `overflow: hidden` containing one text child.
    fn clipper_with_text(overflow: Overflow) -> LayoutNode {
        let mut clipper = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 50.0));
        clipper.overflow = overflow;
        clipper.add_child(text_block("inside", 10.0));

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(clipper);
        root
    }

    /// The clip of the first text item in the list.
    fn first_text_clip(root: &LayoutNode) -> Option<Rect> {
        build_display_list(root)
            .into_iter()
            .find_map(|entry| match entry.item {
                PaintItem::Text(_) => Some(entry.clip),
                _ => None,
            })
            .flatten()
    }

    #[test]
    fn overflow_hidden_clips_its_content() {
        let root = clipper_with_text(Overflow::Hidden);
        let clip = first_text_clip(&root).expect("the content should be clipped");
        assert_eq!(
            (clip.x, clip.y, clip.width, clip.height),
            (10.0, 10.0, 100.0, 50.0)
        );
    }

    #[test]
    fn overflow_visible_clips_nothing() {
        let root = clipper_with_text(Overflow::Visible);
        assert!(
            first_text_clip(&root).is_none(),
            "visible overflow must not introduce a clip"
        );
    }

    #[test]
    fn nested_clips_intersect() {
        // Both clippers apply, so only the overlap survives.
        let mut inner = LayoutNode::new(Rect::new(50.0, 0.0, 200.0, 200.0));
        inner.overflow = Overflow::Hidden;
        inner.add_child(text_block("deep", 0.0));

        let mut outer = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        outer.overflow = Overflow::Hidden;
        outer.add_child(inner);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(outer);

        let clip = first_text_clip(&root).expect("clipped by both");
        assert_eq!(
            (clip.x, clip.width),
            (50.0, 50.0),
            "the overlap of 0..100 and 50..250 is 50..100"
        );
    }

    #[test]
    fn a_clipper_is_not_clipped_by_its_own_overflow() {
        // A scroll container paints its own background and border in full; only
        // what is inside it gets cut.
        let mut clipper = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 50.0));
        clipper.overflow = Overflow::Hidden;
        clipper.background_color = Some([1, 2, 3, 255]);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(clipper);

        let own = build_display_list(&root)
            .into_iter()
            .find(|entry| {
                matches!(&entry.item, PaintItem::Decoration(d)
                if d.background_color == Some([1, 2, 3, 255]))
            })
            .expect("the clipper paints its own background");
        assert!(own.clip.is_none());
    }

    #[test]
    fn a_clip_travels_with_a_positioned_descendant() {
        // A positioned box is painted in a later layer, but the clip it sat
        // under still applies to it.
        let mut abs = abs_child(Some(5), "overlay");
        abs.rect = Rect::new(0.0, 0.0, 400.0, 400.0);

        let mut clipper = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        clipper.overflow = Overflow::Hidden;
        clipper.add_child(abs);
        extract_absolute_children(&mut clipper);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(clipper);

        let clip = first_text_clip(&root).expect("the overlay is clipped too");
        assert_eq!(clip.width, 100.0);
    }

    #[test]
    fn positioned_boxes_paint_above_in_flow_text() {
        // The old three-pass painter drew every background before any text, so
        // an overlay's background landed underneath the text it should cover.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(text_block("flow text", 0.0));

        let mut overlay = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 100.0));
        overlay.position = PositionType::Absolute;
        overlay.background_color = Some([255, 255, 255, 255]);
        root.add_child(overlay);
        extract_absolute_children(&mut root);

        let list = build_display_list(&root);
        let text_at = list
            .iter()
            .position(|i| matches!(&i.item, PaintItem::Text(t) if t.text == "flow text"))
            .unwrap();
        let overlay_at = list
            .iter()
            .position(|i| matches!(&i.item, PaintItem::Decoration(_)))
            .unwrap();
        assert!(
            overlay_at > text_at,
            "the positioned overlay must paint after the in-flow text"
        );
    }

    #[test]
    fn z_index_is_local_to_its_stacking_context() {
        // A child of a low-z stacking context cannot escape above a sibling
        // context with a higher z-index, however large its own z-index.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut low = abs_child(Some(1), "low-context");
        let mut escapee = abs_child(Some(999), "trapped-child");
        escapee.text = Some("trapped-child".to_string());
        low.add_child(escapee);

        let high = abs_child(Some(2), "high-context");

        root.add_child(low);
        root.add_child(high);
        extract_absolute_children(&mut root);
        for child in &mut root.absolute_children {
            extract_absolute_children(child);
        }

        let order = paint_order(&root);
        assert_eq!(
            order,
            vec!["low-context", "trapped-child", "high-context"],
            "z-index: 999 is confined to its parent context"
        );
    }

    #[test]
    fn negative_z_index_paints_below_the_block_backgrounds() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(text_block("in flow", 0.0));
        root.add_child(abs_child(Some(-1), "behind"));
        root.add_child(abs_child(Some(1), "in front"));
        extract_absolute_children(&mut root);

        assert_eq!(
            paint_order(&root),
            vec!["behind", "in flow", "in front"],
            "negative z-index sits below in-flow content, positive above"
        );
    }

    #[test]
    fn floats_paint_between_block_backgrounds_and_inline_content() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut floated = text_block("floated", 0.0);
        floated.float = FloatType::Left;

        // A block whose background must sit below the float.
        let mut block = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 200.0));
        block.background_color = Some([200, 200, 200, 255]);
        block.add_child(text_block("wrapping text", 60.0));

        root.add_child(block);
        root.add_child(floated);

        let list = build_display_list(&root);
        let block_bg = list
            .iter()
            .position(|i| matches!(&i.item, PaintItem::Decoration(_)))
            .unwrap();
        let float_text = list
            .iter()
            .position(|i| matches!(&i.item, PaintItem::Text(t) if t.text == "floated"))
            .unwrap();
        let flow_text = list
            .iter()
            .position(|i| matches!(&i.item, PaintItem::Text(t) if t.text == "wrapping text"))
            .unwrap();

        assert!(block_bg < float_text, "float paints over block backgrounds");
        assert!(float_text < flow_text, "but under in-flow inline content");
    }

    #[test]
    fn display_none_subtrees_never_reach_the_display_list() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        let mut hidden = text_block("gone", 0.0);
        hidden.display = DisplayType::None;
        hidden.add_child(text_block("also gone", 10.0));
        root.add_child(hidden);
        root.add_child(text_block("kept", 60.0));

        assert_eq!(paint_order(&root), vec!["kept"]);
    }

    /// The text of each line-break token, for readable assertions.
    fn tokens(text: &str) -> Vec<&str> {
        tokenize_text_for_line_breaking(text)
            .into_iter()
            .map(|t| match t {
                LineBreakToken::Text(s) => s,
                LineBreakToken::Space => " ",
            })
            .collect()
    }

    /// Reorder a line of text runs and read back the visual order.
    fn visual_order(logical: &[&str], base: crate::css::Direction) -> Vec<String> {
        let mut boxes: Vec<InlineBox> = logical
            .iter()
            .map(|t| InlineBox::test_text(*t, 16.0))
            .collect();
        reorder_line_visually(&mut boxes, base.base_level());
        boxes
            .into_iter()
            .map(|b| match b {
                InlineBox::Text { text, .. } => text,
                _ => String::new(),
            })
            .collect()
    }

    #[test]
    fn a_left_to_right_line_is_left_alone() {
        use crate::css::Direction;
        assert_eq!(
            visual_order(&["one", "two", "three"], Direction::Ltr),
            vec!["one", "two", "three"]
        );
    }

    #[test]
    fn a_right_to_left_run_is_reversed_inside_ltr_text() {
        use crate::css::Direction;
        // "he said שלום עולם today" — the Hebrew words swap, the English does not.
        assert_eq!(
            visual_order(&["he", "said", "שלום", "עולם", "today"], Direction::Ltr),
            vec!["he", "said", "עולם", "שלום", "today"]
        );
    }

    #[test]
    fn a_right_to_left_paragraph_runs_the_other_way() {
        use crate::css::Direction;
        assert_eq!(
            visual_order(&["שלום", "עולם", "חדש"], Direction::Rtl),
            vec!["חדש", "עולם", "שלום"]
        );
    }

    #[test]
    fn latin_inside_a_right_to_left_paragraph_keeps_its_own_order() {
        use crate::css::Direction;
        // The Latin words stay readable left-to-right while the line as a whole
        // reads right-to-left.
        assert_eq!(
            visual_order(&["שלום", "hello", "world", "עולם"], Direction::Rtl),
            vec!["עולם", "hello", "world", "שלום"]
        );
    }

    #[test]
    fn arabic_is_treated_as_right_to_left() {
        use crate::css::Direction;
        assert_eq!(
            visual_order(&["مرحبا", "بالعالم"], Direction::Rtl),
            vec!["بالعالم", "مرحبا"]
        );
    }

    #[test]
    fn neutral_runs_take_the_paragraph_direction() {
        use crate::css::Direction;
        // Digits and punctuation have no direction of their own, so they must
        // not split a right-to-left line into separately reversed pieces.
        assert_eq!(
            visual_order(&["שלום", "123", "עולם"], Direction::Rtl),
            vec!["עולם", "123", "שלום"]
        );
    }

    #[test]
    fn text_align_start_follows_the_direction() {
        use crate::css::{Direction, TextAlign};
        assert_eq!(TextAlign::Start.resolve(Direction::Ltr), TextAlign::Left);
        assert_eq!(TextAlign::Start.resolve(Direction::Rtl), TextAlign::Right);
        assert_eq!(TextAlign::End.resolve(Direction::Rtl), TextAlign::Left);
        // An explicit physical value is unaffected by direction.
        assert_eq!(TextAlign::Left.resolve(Direction::Rtl), TextAlign::Left);
    }

    #[test]
    fn cjk_still_breaks_between_ordinary_characters() {
        assert_eq!(tokens("東西屋"), vec!["東", "西", "屋"]);
    }

    #[test]
    fn closing_punctuation_never_starts_a_line() {
        // 行頭禁則: `、` and `。` belong to the character before them.
        assert_eq!(
            tokens("広目屋、東西屋。"),
            vec!["広", "目", "屋、", "東", "西", "屋。"]
        );
    }

    #[test]
    fn opening_brackets_never_end_a_line() {
        // 行末禁則: `（` binds to what follows, across the CJK/Latin boundary.
        assert_eq!(tokens("虐殺（1819年）"), vec!["虐", "殺", "（1819", "年）"]);
    }

    #[test]
    fn small_kana_and_the_prolonged_sound_mark_stay_attached() {
        assert_eq!(tokens("ピータールー"), vec!["ピー", "ター", "ルー"]);
        // Only `ょ` is a small kana; `う` is an ordinary one and breaks freely.
        assert_eq!(tokens("きょう"), vec!["きょ", "う"]);
    }

    #[test]
    fn nested_closers_chain_onto_the_same_token() {
        assert_eq!(tokens("「あ」。"), vec!["「あ」。"]);
    }

    #[test]
    fn an_authored_space_stays_a_break_opportunity() {
        // Merging across whitespace would discard a break the author asked for.
        assert_eq!(tokens("屋 、東"), vec!["屋", " ", "、", "東"]);
    }

    #[test]
    fn a_runaway_unbreakable_run_is_eventually_split() {
        // Every `ー` forbids a break before it, so without a cap the whole run
        // would become one token no line could hold.
        let text = "ア".to_string() + &"ー".repeat(60);
        let toks = tokens(&text);
        assert!(toks.len() > 1, "the run must be split somewhere");
        assert!(
            toks.iter()
                .all(|t| t.chars().count() <= MAX_UNBREAKABLE_CHARS + 1),
            "no token may exceed the cap: {toks:?}"
        );
    }

    #[test]
    fn latin_words_are_unaffected() {
        assert_eq!(tokens("hello world"), vec!["hello", " ", "world"]);
    }

    #[test]
    fn text_flattened_into_line_boxes_is_not_painted_a_second_time() {
        // A block container with inline layout has already flattened its inline
        // children into positioned runs. Walking into those children again and
        // painting their raw text piles a second, unpositioned copy on top.
        let mut para = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 40.0));
        para.line_boxes = Some(vec![LineBox {
            y: 0.0,
            x: 0.0,
            baseline_y: 12.8,
            height: 19.2,
            boxes: vec![InlineBox::Text {
                text: "flattened".to_string(),
                width: 60.0,
                color: None,
                font_size: 16.0,
                font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
                dom_node_id: None,
                interaction_type: InteractionType::None,
                text_style: crate::css::TextStyleFlags::default(),
            }],
        }]);

        // The child the run came from is still in the tree.
        let mut inline_child = LayoutNode::new(Rect::new(0.0, 0.0, 60.0, 19.2));
        inline_child.display = DisplayType::Inline;
        inline_child.text = Some("flattened".to_string());
        para.add_child(inline_child);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(para);

        assert_eq!(
            paint_order(&root),
            vec!["flattened"],
            "the run must be painted once, from the line box"
        );
    }

    #[test]
    fn an_inline_child_still_paints_its_background_and_image() {
        // Suppressing the duplicated text must not suppress the rest of the
        // child — a <span> background and an inline <img> still have to paint.
        let mut para = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 40.0));
        para.line_boxes = Some(vec![LineBox {
            y: 0.0,
            x: 0.0,
            baseline_y: 12.8,
            height: 19.2,
            boxes: vec![InlineBox::test_text("highlighted", 16.0)],
        }]);

        let mut span = LayoutNode::new(Rect::new(0.0, 0.0, 80.0, 19.2));
        span.display = DisplayType::Inline;
        span.text = Some("highlighted".to_string());
        span.background_color = Some([255, 255, 0, 255]);

        let mut img = LayoutNode::new(Rect::new(80.0, 0.0, 16.0, 16.0));
        img.display = DisplayType::Inline;
        img.image_src = Some("icon.png".to_string());
        span.add_child(img);
        para.add_child(span);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(para);

        let list = build_display_list(&root);
        assert!(
            list.iter()
                .any(|i| matches!(&i.item, PaintItem::Decoration(d)
                if d.background_color == Some([255, 255, 0, 255]))),
            "the inline background is still painted"
        );
        assert!(
            list.iter()
                .any(|i| matches!(&i.item, PaintItem::Image(im) if im.src == "icon.png")),
            "the inline image is still painted"
        );
    }

    #[test]
    fn every_text_run_is_painted_exactly_once() {
        // The display list walk and the old recursive collector must agree on
        // what there is to paint — only on the order.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        let mut container = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 300.0));
        container.add_child(text_block("one", 0.0));
        container.add_child(text_block("two", 50.0));
        root.add_child(container);
        root.add_child(abs_child(Some(3), "three"));
        extract_absolute_children(&mut root);

        let mut from_list = paint_order(&root);
        let mut from_collector: Vec<String> = collect_text_nodes(&root)
            .into_iter()
            .map(|t| t.text)
            .collect();
        from_list.sort();
        from_collector.sort();
        assert_eq!(from_list, from_collector);
    }

    #[test]
    fn collect_text_nodes_skips_hidden_nodes() {
        let mut hidden = LayoutNode::new(Rect::new(10.0, 10.0, 150.0, 25.0));
        hidden.text = Some("Invisible".to_string());
        hidden.visibility = crate::css::Visibility::Hidden;

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(hidden);

        assert!(
            collect_text_nodes(&root).is_empty(),
            "visibility: hidden text is not painted"
        );
    }

    #[test]
    fn hidden_parent_does_not_hide_visible_child() {
        // The child re-declared `visibility: visible`, so the cascade left it
        // visible and it must still paint inside a hidden ancestor.
        let mut visible_child = LayoutNode::new(Rect::new(20.0, 20.0, 150.0, 25.0));
        visible_child.text = Some("Shown".to_string());

        let mut hidden = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 100.0));
        hidden.text = Some("Invisible".to_string());
        hidden.visibility = crate::css::Visibility::Hidden;
        hidden.add_child(visible_child);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(hidden);

        let texts = collect_text_nodes(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].text, "Shown");
    }

    #[test]
    fn hidden_node_keeps_its_background_out_of_the_render_list() {
        let mut hidden = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 50.0));
        hidden.background_color = Some([255, 0, 0, 255]);
        hidden.visibility = crate::css::Visibility::Hidden;

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(hidden);

        let rects = collect_render_rects(&root);
        assert!(
            rects.is_empty(),
            "hidden backgrounds are not drawn, but the box still laid out"
        );
    }

    #[test]
    fn text_transform_is_applied_to_block_text() {
        let mut child = LayoutNode::new(Rect::new(10.0, 10.0, 150.0, 25.0));
        child.text = Some("hello world".to_string());
        child.text_style.transform = crate::css::TextTransform::Uppercase;

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(child);

        let texts = collect_text_nodes(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].text, "HELLO WORLD");
    }

    #[test]
    fn collect_text_nodes_recurses() {
        let mut grandchild = LayoutNode::new(Rect::new(20.0, 20.0, 150.0, 25.0));
        grandchild.text = Some("Nested".to_string());

        let mut child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 100.0));
        child.add_child(grandchild);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(child);

        let texts = collect_text_nodes(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].text, "Nested");
    }

    #[test]
    fn collect_image_nodes_finds_images() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut img_child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 150.0));
        img_child.image_src = Some("https://example.com/logo.png".to_string());

        let text_child = LayoutNode::new(Rect::new(10.0, 170.0, 100.0, 30.0));

        root.add_child(img_child);
        root.add_child(text_child);

        let images = collect_image_nodes(&root);
        assert_eq!(images.len(), 1, "Only one node has image_src");
        assert_eq!(images[0].src, "https://example.com/logo.png");
        assert!((images[0].x - 10.0).abs() < 0.001);
        assert!((images[0].y - 10.0).abs() < 0.001);
        assert!((images[0].width - 200.0).abs() < 0.001);
        assert!((images[0].height - 150.0).abs() < 0.001);
    }

    #[test]
    fn collect_image_nodes_includes_all_images() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut img_child = LayoutNode::new(Rect::new(10.0, 10.0, 0.0, 0.0));
        img_child.image_src = Some("https://example.com/hidden.png".to_string());

        root.add_child(img_child);

        let images = collect_image_nodes(&root);
        assert_eq!(
            images.len(),
            1,
            "All image nodes with src should be collected for fetching"
        );
    }

    #[test]
    fn collect_image_nodes_recurses() {
        let mut grandchild = LayoutNode::new(Rect::new(20.0, 20.0, 100.0, 80.0));
        grandchild.image_src = Some("https://example.com/nested.jpg".to_string());

        let mut child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 100.0));
        child.add_child(grandchild);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.add_child(child);

        let images = collect_image_nodes(&root);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].src, "https://example.com/nested.jpg");
    }

    #[test]
    fn collect_image_nodes_multiple() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut img1 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 100.0));
        img1.image_src = Some("https://example.com/a.png".to_string());

        let mut img2 = LayoutNode::new(Rect::new(210.0, 0.0, 200.0, 100.0));
        img2.image_src = Some("https://example.com/b.png".to_string());

        root.add_child(img1);
        root.add_child(img2);

        let images = collect_image_nodes(&root);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].src, "https://example.com/a.png");
        assert_eq!(images[1].src, "https://example.com/b.png");
    }

    // ---- Inline Box Construction Tests (Step A2) ----

    #[test]
    fn test_build_inline_boxes_simple() {
        // A parent with a text child and an inline element child
        // produces [Text, Element]
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut text_child = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 20.0));
        text_child.text = Some("Hello".to_string());

        let inline_child =
            LayoutNode::new_with_display(Rect::new(10.0, 10.0, 50.0, 20.0), DisplayType::Inline);

        root.add_child(text_child);
        root.add_child(inline_child);

        let boxes = build_inline_boxes(&root, &root.children);

        assert_eq!(boxes.len(), 2);

        // First box is Text
        match &boxes[0] {
            InlineBox::Text { text, .. } => {
                assert_eq!(text.as_str(), "Hello");
            }
            _ => panic!("Expected Text variant"),
        }

        // Second box is Element pointing to index 1
        match &boxes[1] {
            InlineBox::Element { child_index, .. } => {
                assert_eq!(*child_index, 1);
            }
            _ => panic!("Expected Element variant"),
        }
    }

    #[test]
    fn test_build_inline_boxes_whitespace() {
        // Whitespace-only text nodes produce Whitespace variant with collapsible=true
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut ws_child = LayoutNode::new(Rect::new(10.0, 10.0, 50.0, 20.0));
        ws_child.text = Some("   ".to_string());

        let mut tab_child = LayoutNode::new(Rect::new(10.0, 10.0, 50.0, 20.0));
        tab_child.text = Some("\t\n".to_string());

        root.add_child(ws_child);
        root.add_child(tab_child);

        let boxes = build_inline_boxes(&root, &root.children);

        assert_eq!(boxes.len(), 2);

        match &boxes[0] {
            InlineBox::Whitespace {
                collapsible,
                width: _,
            } => {
                assert!(*collapsible, "Spaces should be collapsible");
            }
            _ => panic!("Expected Whitespace variant"),
        }

        match &boxes[1] {
            InlineBox::Whitespace {
                collapsible,
                width: _,
            } => {
                assert!(*collapsible, "Tab/newline should be collapsible");
            }
            _ => panic!("Expected Whitespace variant"),
        }
    }

    #[test]
    fn test_build_inline_boxes_mixed() {
        // Text + whitespace + inline element -> [Text, Whitespace, Element]
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut text_child = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 20.0));
        text_child.text = Some("Bold: ".to_string());

        let mut ws_child = LayoutNode::new(Rect::new(60.0, 10.0, 10.0, 20.0));
        ws_child.text = Some(" ".to_string());

        let inline_child =
            LayoutNode::new_with_display(Rect::new(70.0, 10.0, 50.0, 20.0), DisplayType::Inline);

        root.add_child(text_child);
        root.add_child(ws_child);
        root.add_child(inline_child);

        let boxes = build_inline_boxes(&root, &root.children);

        assert_eq!(boxes.len(), 3);

        match &boxes[0] {
            InlineBox::Text { text, .. } => assert_eq!(text.as_str(), "Bold: "),
            _ => panic!("Expected Text"),
        }

        match &boxes[1] {
            InlineBox::Whitespace { collapsible, .. } => assert!(*collapsible),
            _ => panic!("Expected Whitespace"),
        }

        match &boxes[2] {
            InlineBox::Element { child_index, .. } => assert_eq!(*child_index, 2),
            _ => panic!("Expected Element"),
        }
    }

    #[test]
    fn test_build_inline_boxes_skips_block_children() {
        // Block-level children are not part of inline formatting context
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let block_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 100.0, 50.0), DisplayType::Block);

        let mut text_child = LayoutNode::new(Rect::new(10.0, 10.0, 80.0, 20.0));
        text_child.text = Some("text".to_string());

        root.add_child(block_child);
        root.add_child(text_child);

        let boxes = build_inline_boxes(&root, &root.children);

        // Only the text child produces an inline box; block child is skipped
        assert_eq!(boxes.len(), 1);

        match &boxes[0] {
            InlineBox::Text { text, .. } => assert_eq!(text.as_str(), "text"),
            _ => panic!("Expected Text variant"),
        }
    }

    #[test]
    fn test_build_inline_boxes_empty_children() {
        let root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        let boxes = build_inline_boxes(&root, &root.children);
        assert!(boxes.is_empty());
    }

    #[test]
    fn test_build_inline_boxes_single_whitespace_collapsible() {
        // A single space between inline elements is collapsible whitespace
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut space = LayoutNode::new(Rect::new(0.0, 0.0, 5.0, 20.0));
        space.text = Some(" ".to_string());

        root.add_child(space);

        let boxes = build_inline_boxes(&root, &root.children);

        assert_eq!(boxes.len(), 1);
        match &boxes[0] {
            InlineBox::Whitespace { collapsible, .. } => {
                assert!(*collapsible, "Single space should be collapsible");
            }
            _ => panic!("Expected Whitespace variant for single space"),
        }
    }

    #[test]
    fn test_build_inline_boxes_non_whitespace_text_not_collapsible() {
        // Text that contains non-whitespace chars is NOT treated as Whitespace
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut mixed = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 20.0));
        mixed.text = Some(" a ".to_string()); // has non-whitespace 'a'

        root.add_child(mixed);

        let boxes = build_inline_boxes(&root, &root.children);

        assert_eq!(boxes.len(), 1);
        match &boxes[0] {
            InlineBox::Text { text, .. } => assert_eq!(text.as_str(), " a "),
            _ => panic!("Expected Text variant for mixed content"),
        }
    }

    // ---- Line Breaking Tests (Step A3) ----

    #[test]
    fn test_line_breaking_no_wrap() {
        // Short text that fits within available width stays on one line
        let mut renderer = crate::render::text::TextRenderer::new();

        let boxes = vec![InlineBox::test_text("Hello", 16.0)];

        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            800.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert_eq!(lines.len(), 1, "Short text should fit on one line");
        assert!(!lines[0].boxes.is_empty(), "Line should contain boxes");
        // The line is as tall as `line-height` asks, which for the default
        // 1.2 at 16px is 19.2 — unless the font's own glyphs need more.
        assert!(
            lines[0].height >= 16.0 * crate::css::DEFAULT_LINE_HEIGHT - 0.01,
            "line height should honour line-height, got {}",
            lines[0].height
        );
    }

    #[test]
    fn test_line_breaking_wraps_at_words() {
        // Long text with multiple words should break into multiple lines
        let mut renderer = crate::render::text::TextRenderer::new();

        // "The quick brown fox jumps over the lazy dog" with a narrow container
        let boxes = vec![InlineBox::test_text(
            "The quick brown fox jumps over the lazy dog",
            16.0,
        )];

        // A narrow width that forces wrapping (each word ~30-70px)
        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            80.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert!(
            lines.len() > 1,
            "Long text with narrow width should wrap to multiple lines"
        );
    }

    #[test]
    fn test_line_breaking_whitespace_collapse() {
        // Leading and trailing whitespace on lines should be collapsed
        let mut renderer = crate::render::text::TextRenderer::new();

        let boxes = vec![
            // Leading whitespace
            InlineBox::Whitespace {
                collapsible: true,
                width: 0.0,
            },
            InlineBox::test_text("Hello world", 16.0),
            // Trailing whitespace
            InlineBox::Whitespace {
                collapsible: true,
                width: 0.0,
            },
        ];

        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            800.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert_eq!(lines.len(), 1);
        // Leading whitespace should be skipped, trailing trimmed during flush
        // So the first box should be Text, not Whitespace
        match &lines[0].boxes[0] {
            InlineBox::Text { .. } => {} // expected
            _ => panic!("First box should be Text after leading ws collapse"),
        }
    }

    #[test]
    fn test_line_breaking_single_word_overflow() {
        // A single word wider than the container overflows rather than being split
        let mut renderer = crate::render::text::TextRenderer::new();

        let boxes = vec![InlineBox::test_text(
            "Supercalifragilisticexpialidocious",
            16.0,
        )];

        // Very narrow container - word won't fit but should not be split
        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            30.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert_eq!(lines.len(), 1, "Single word should not be split");
        assert!(
            !lines[0].boxes.is_empty(),
            "Line should contain the overflowing word"
        );

        // Verify the text content is intact (not truncated)
        match &lines[0].boxes[0] {
            InlineBox::Text { text, .. } => {
                assert_eq!(text.as_str(), "Supercalifragilisticexpialidocious");
            }
            _ => panic!("Expected Text box for overflowing word"),
        }
    }

    // ---- Baseline Alignment Tests (Step A4) ----

    #[test]
    fn test_baseline_alignment_same_size() {
        // When all text has the same font size, baselines should be identical
        let mut renderer = crate::render::text::TextRenderer::new();

        let boxes = vec![
            InlineBox::test_text("Hello", 16.0),
            InlineBox::Whitespace {
                collapsible: false,
                width: 5.0,
            },
            InlineBox::test_text("World", 16.0),
        ];

        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            800.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert_eq!(lines.len(), 1, "Same-size text fits on one line");
        // The baseline is where the reference font puts it: half the leading,
        // then that font's ascent. Which font answers depends on the machine,
        // so this checks the relationship rather than a number.
        let (ascent, descent, _) =
            renderer.line_metrics(16.0, crate::css::DEFAULT_FONT_FAMILY, "Hello");
        let expected = ((lines[0].height - (ascent + descent)) / 2.0).max(0.0) + ascent;
        assert!(
            (lines[0].baseline_y - expected).abs() < 0.01,
            "baseline should be half-leading + the font's ascent: got {}, expected {expected}",
            lines[0].baseline_y
        );
        assert!(
            lines[0].baseline_y > 16.0 * 0.8,
            "a real ascent is more than the 0.8 of the size this used to assume"
        );
    }

    #[test]
    fn test_baseline_alignment_mixed_sizes() {
        // Mixed font sizes: line height = largest, baseline shared across all text
        let mut renderer = crate::render::text::TextRenderer::new();

        let boxes = vec![
            InlineBox::test_text("Small", 12.0),
            InlineBox::Whitespace {
                collapsible: false,
                width: 5.0,
            },
            InlineBox::test_text("Large", 24.0),
        ];

        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            800.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert_eq!(lines.len(), 1, "Mixed-size text fits on one line");
        // The largest text on the line sets both, so the answer must match
        // what 24px alone would give — the 12px run changes nothing.
        let (ascent, descent, _) =
            renderer.line_metrics(24.0, crate::css::DEFAULT_FONT_FAMILY, "Large");
        let expected_height = (24.0f32 * crate::css::DEFAULT_LINE_HEIGHT).max(ascent + descent);
        assert!(
            (lines[0].height - expected_height).abs() < 0.01,
            "the tallest text sets the line height: got {}, expected {expected_height}",
            lines[0].height
        );
        let expected_baseline = ((expected_height - (ascent + descent)) / 2.0).max(0.0) + ascent;
        assert!(
            (lines[0].baseline_y - expected_baseline).abs() < 0.01,
            "baseline should be set by the largest font: got {}, expected {expected_baseline}",
            lines[0].baseline_y
        );
    }

    #[test]
    fn test_line_box_metrics() {
        // Verify the helper function returns correct derived values
        let line = LineBox {
            y: 10.0,
            x: 0.0,
            baseline_y: 22.8,
            height: 19.2,
            boxes: Vec::new(),
        };

        let (top, baseline, bottom, height) = line_box_metrics(&line);

        assert!((top - 10.0).abs() < 0.001, "top should equal y");
        assert!(
            (baseline - 22.8).abs() < 0.001,
            "baseline should match line baseline_y"
        );
        assert!(
            (bottom - 29.2).abs() < 0.001,
            "bottom should equal y + height (10.0 + 19.2 = 29.2)"
        );
        assert!(
            (height - 19.2).abs() < 0.001,
            "returned height should match line height"
        );
    }

    #[test]
    fn test_inline_element_baseline_offset() {
        // Inline elements get baseline_offset = height * 0.7
        let mut renderer = crate::render::text::TextRenderer::new();

        let boxes = vec![InlineBox::test_element(0, 50.0, 40.0)];

        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            boxes,
            800.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            crate::css::DEFAULT_LINE_HEIGHT,
        );

        assert_eq!(lines.len(), 1);
        match &lines[0].boxes[0] {
            InlineBox::Element {
                baseline_offset, ..
            } => {
                // expected: height (40.0) * 0.7 = 28.0
                assert!(
                    (*baseline_offset - 28.0).abs() < 0.5,
                    "Element baseline_offset should be height * 0.7"
                );
            }
            _ => panic!("Expected Element box"),
        }
    }

    // ---- Inline Layout Integration Tests (Step A5) ----

    #[test]
    fn test_build_inline_boxes_nested_inline_elements() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 100.0));
        let mut text1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        text1.text = Some("Before ".to_string());
        text1.display = DisplayType::Inline;
        root.add_child(text1);

        let mut a_link = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        a_link.display = DisplayType::Inline;
        a_link.color = Some([51, 102, 204, 255]); // blue link color
        let mut a_text = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        a_text.text = Some("Click Me".to_string());
        a_text.display = DisplayType::Inline;
        a_link.add_child(a_text);
        root.add_child(a_link);

        let mut text2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        text2.text = Some(" After".to_string());
        text2.display = DisplayType::Inline;
        root.add_child(text2);

        let boxes = build_inline_boxes(&root, &root.children);
        assert_eq!(boxes.len(), 3);
        match &boxes[1] {
            InlineBox::Text { text, color, .. } => {
                assert_eq!(text, "Click Me");
                assert_eq!(*color, Some([51, 102, 204, 255]));
            }
            _ => panic!("expected InlineBox::Text for nested <a> link"),
        }
    }

    #[test]
    fn test_inline_in_block_integration() {
        // HTML-like structure: a block container with text + inline span children.
        // Verify that rect positions are set based on line box layout.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.padding = [10.0; 4];

        // Text child: "Hello"
        let mut text_child = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        text_child.text = Some("Hello".to_string());

        // Inline element child (simulating a <span>)
        let inline_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Inline);

        root.add_child(text_child);
        root.add_child(inline_child);

        test_compute_layout(&mut root, 800.0);

        // Root should have line_boxes computed
        assert!(
            root.line_boxes.is_some(),
            "Block container with inline children should have line boxes"
        );

        let line_boxes = root.line_boxes.as_ref().unwrap();
        assert!(!line_boxes.is_empty(), "Should have at least one line box");

        // Text child should have valid dimensions after layout
        assert!(
            root.children[0].rect.width > 0.0,
            "Text child should have positive width after inline layout"
        );
        assert!(
            root.children[0].rect.height > 0.0,
            "Text child should have positive height after inline layout"
        );

        // Text child should be positioned below padding
        assert!(
            root.children[0].rect.y >= root.padding[0],
            "Text child y should start at or below top padding"
        );

        // Inline element child should also be positioned
        assert!(
            root.children[1].rect.x >= 0.0,
            "Inline element x should be non-negative"
        );
    }

    #[test]
    fn test_mixed_block_and_inline() {
        // Block children followed by inline children, both positioned correctly.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.padding = [10.0; 4];

        // First a block child
        let block_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        root.add_child(block_child);

        // Then inline children
        let mut text_child = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        text_child.text = Some("After block".to_string());
        root.add_child(text_child);

        test_compute_layout(&mut root, 800.0);

        // Block child should be positioned first (at y >= padding)
        assert!(
            root.children[0].rect.y >= root.padding[0],
            "Block child should start at or below top padding"
        );

        // Inline text child should be positioned after the block child
        assert!(
            root.children[1].rect.y >= root.children[0].rect.y,
            "Inline child should be at or below the block child"
        );

        // Both children should have valid dimensions
        assert!(
            root.children[0].rect.width > 0.0,
            "Block child should have positive width"
        );
        assert!(
            root.children[1].rect.width > 0.0,
            "Inline text child should have positive width"
        );
    }

    #[test]
    fn test_inline_layout_with_wrapping() {
        // Text that wraps to multiple lines within a block container.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.padding = [10.0; 4];

        // Long text child that should wrap on a narrow width
        let mut long_text = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        long_text.text =
            Some("The quick brown fox jumps over the lazy dog again and again".to_string());
        root.add_child(long_text);

        // Use a narrow page width to force wrapping
        test_compute_layout(&mut root, 200.0);

        // Root should have multiple line boxes from wrapping
        let line_boxes = root.line_boxes.as_ref().unwrap();
        assert!(
            line_boxes.len() > 1,
            "Long text with narrow width should wrap to multiple lines, got {} line(s)",
            line_boxes.len()
        );

        // The total height of the content should reflect multiple lines
        let expected_min_height = line_boxes.len() as f32 * 16.0 * 1.2;
        assert!(
            root.children[0].rect.height > 0.0,
            "Text child should have positive height after wrapping, got {}",
            root.children[0].rect.height
        );

        // Root height should accommodate all lines plus padding
        assert!(
            root.rect.height >= expected_min_height + root.padding[0] + root.padding[2],
            "Root height {} should fit all wrapped lines (expected >= {}) plus padding",
            root.rect.height,
            expected_min_height + root.padding[0] + root.padding[2]
        );
    }

    // ---- Text Collection from Line Boxes Tests (Step A6-A7) ----

    #[test]
    fn test_collect_text_nodes_from_line_boxes() {
        // When a LayoutNode has line_boxes, collect_text_nodes walks the line
        // boxes instead of recursing into children for text.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];
        root.border = [0.0; 4];

        // Manually set line_boxes to simulate what compute_layout does for
        // a block container with inline text children.
        let line_boxes = vec![LineBox {
            y: 0.0,
            x: 0.0,
            baseline_y: 12.8, // 16.0 * 0.8
            height: 19.2,     // 16.0 * 1.2
            boxes: vec![
                InlineBox::Text {
                    text: "Hello".to_string(),
                    width: 50.0,
                    color: Some([255, 0, 0, 255]), // red text
                    font_size: 16.0,
                    font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
                    dom_node_id: None,
                    interaction_type: InteractionType::None,
                    text_style: crate::css::TextStyleFlags::default(),
                },
                InlineBox::Whitespace {
                    collapsible: false,
                    width: 8.0,
                },
                InlineBox::Text {
                    text: "World".to_string(),
                    width: 45.0,
                    color: Some([0, 0, 255, 255]), // blue text
                    font_size: 16.0,
                    font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
                    dom_node_id: None,
                    interaction_type: InteractionType::None,
                    text_style: crate::css::TextStyleFlags::default(),
                },
            ],
        }];
        root.line_boxes = Some(line_boxes);

        let texts = collect_text_nodes(&root);

        assert_eq!(
            texts.len(),
            2,
            "Should find two text entries from line boxes"
        );
        // First text: "Hello" in red at the computed position
        assert_eq!(texts[0].text, "Hello");
        assert!(
            (texts[0].x - (0.0 + 10.0)).abs() < 0.001,
            "x = base_x = padding left"
        );
        assert!(
            (texts[0].y - (0.0 + 10.0)).abs() < 0.001,
            "y = base_y = padding top"
        );
        assert_eq!(texts[0].color, [255, 0, 0, 255], "Hello should be red");
        // Second text: "World" in blue, shifted right by Hello's width + whitespace
        assert_eq!(texts[1].text, "World");
        assert!(
            (texts[1].x - (10.0 + 50.0 + 8.0)).abs() < 0.001,
            "World x = padding + Hello width + space width"
        );
        assert_eq!(texts[1].color, [0, 0, 255, 255], "World should be blue");
    }

    #[test]
    fn test_collect_text_uses_foreground_color() {
        // Text color comes from the CSS `color` property (stored in InlineBox::Text.color),
        // NOT from background_color.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [0.0; 4];
        root.border = [0.0; 4];
        // Set a green background on the container  Ethis should NOT be used as text color
        root.background_color = Some([0, 255, 0, 255]);

        let line_boxes = vec![LineBox {
            y: 0.0,
            x: 0.0,
            baseline_y: 12.8,
            height: 19.2,
            boxes: vec![InlineBox::Text {
                text: "Foreground".to_string(),
                width: 60.0,
                color: Some([255, 0, 0, 255]), // red foreground CSS color
                font_size: 16.0,
                font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
                dom_node_id: None,
                interaction_type: InteractionType::None,
                text_style: crate::css::TextStyleFlags::default(),
            }],
        }];
        root.line_boxes = Some(line_boxes);

        let texts = collect_text_nodes(&root);

        assert_eq!(texts.len(), 1);
        assert_eq!(
            texts[0].color,
            [255, 0, 0, 255],
            "Text color should be the CSS foreground color (red), not background (green)"
        );
    }

    #[test]
    fn test_collect_text_fallback_no_line_boxes() {
        // When line_boxes is None, collect_text_nodes falls back to the
        // existing recursive behavior walking children.
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let mut text_child = LayoutNode::new(Rect::new(10.0, 10.0, 200.0, 30.0));
        text_child.text = Some("Fallback".to_string());
        text_child.color = Some([128, 0, 128, 255]); // purple foreground

        root.add_child(text_child);
        // line_boxes is None ↁEfallback behavior

        let texts = collect_text_nodes(&root);

        assert_eq!(
            texts.len(),
            1,
            "Fallback should still find text via recursion"
        );
        assert_eq!(texts[0].text, "Fallback");
        assert_eq!(
            texts[0].color,
            [128, 0, 128, 255],
            "Fallback should use the node's color field (purple)"
        );
    }

    #[test]
    fn test_layout_node_defaults() {
        // LayoutNode::new() has correct defaults for overflow/position/offsets fields
        let node = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        assert_eq!(node.overflow, Overflow::Visible);
        assert_eq!(node.position, PositionType::Static);
        assert_eq!(node.offsets, [None, None, None, None]);
        assert!(node.absolute_children.is_empty());
    }

    #[test]
    fn test_layout_node_copies_position() {
        // Verify build_layout_tree copies position/offsets from computed styles.
        let arena = crate::html::parse_html(
            r#"<div style="position:relative; top:10px; left:-5px"><p>child</p></div>"#,
        );

        let stylesheet = crate::css::parser::parse_stylesheet(
            "div { position: relative; top: 10px; left: -5px; }",
        );
        let styles = crate::css::compute_styles_for_tree(&arena, &stylesheet, (1024.0, 768.0));

        // Find the div node ID
        let nodes = arena.nodes.borrow();
        let div_id = nodes.iter().position(|n| {
            n.is_element()
                && n.tag_name()
                    .map(|t| t.to_string() == "div")
                    .unwrap_or(false)
        });
        drop(nodes);

        let div_id = div_id.expect("Expected to find a <div> node");

        // Build layout tree starting from the div
        let root_layout = build_layout_tree(
            div_id as u32,
            &styles,
            |id| {
                let handle = crate::html::DomHandle(crate::html::NodeId::from_raw(id));
                arena.get(handle)
            },
            800.0,
        );

        assert_eq!(root_layout.position, PositionType::Relative);
        assert_eq!(root_layout.offsets[0], Some(10.0)); // top = 10px
        assert_eq!(root_layout.offsets[3], Some(-5.0)); // left = -5px
    }

    // ---- Positioning Tests (Track D) ----

    #[test]
    fn test_relative_positioning_shifts_rect() {
        // A relative element with top:20px and left:30px shifts down/right by those amounts
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];

        let mut child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        child.position = PositionType::Relative;
        child.offsets = [Some(20.0), None, None, Some(30.0)]; // top=20, left=30

        root.add_child(child);
        test_compute_layout(&mut root, 800.0);

        let original_x = 10.0; // root padding left
        let original_y = 10.0; // root padding top

        apply_relative_positioning(&mut root);

        assert!(
            (root.children[0].rect.x - (original_x + 30.0)).abs() < 1.0,
            "x should shift right by left offset (30)"
        );
        assert!(
            (root.children[0].rect.y - (original_y + 20.0)).abs() < 1.0,
            "y should shift down by top offset (20)"
        );
    }

    #[test]
    fn test_relative_positioning_negative_offsets() {
        // Negative offsets shift in the opposite direction
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];

        let mut child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        child.position = PositionType::Relative;
        child.offsets = [Some(-15.0), None, None, Some(-25.0)]; // top=-15, left=-25

        root.add_child(child);
        test_compute_layout(&mut root, 800.0);

        let before_x = root.children[0].rect.x;
        let before_y = root.children[0].rect.y;

        apply_relative_positioning(&mut root);

        assert!(
            (root.children[0].rect.x - (before_x - 25.0)).abs() < 1.0,
            "x should shift left by negative left offset"
        );
        assert!(
            (root.children[0].rect.y - (before_y - 15.0)).abs() < 1.0,
            "y should shift up by negative top offset"
        );
    }

    #[test]
    fn test_absolute_removed_from_flow() {
        // An absolute child is extracted and does not affect sibling positioning
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];

        let sibling_before =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);

        let mut abs_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 100.0, 50.0), DisplayType::Block);
        abs_child.position = PositionType::Absolute;
        abs_child.offsets = [Some(5.0), None, None, Some(10.0)];

        let sibling_after =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);

        root.add_child(sibling_before);
        root.add_child(abs_child);
        root.add_child(sibling_after);

        extract_absolute_children(&mut root);

        assert_eq!(
            root.children.len(),
            2,
            "Absolute child should be removed from normal flow"
        );
        assert_eq!(
            root.absolute_children.len(),
            1,
            "One absolute child extracted"
        );
        assert!(root.children[0].position != PositionType::Absolute);
        assert!(root.children[1].position != PositionType::Absolute);
    }

    #[test]
    fn test_absolute_positioned_from_ancestor() {
        // Absolute child positioned relative to containing block's content box
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [20.0; 4];
        root.border = [5.0; 4];

        let mut abs_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        abs_child.position = PositionType::Absolute;
        abs_child.offsets = [Some(10.0), None, None, Some(20.0)]; // top=10, left=20

        root.add_child(abs_child);
        extract_absolute_children(&mut root);

        let mut renderer = crate::render::text::TextRenderer::new();
        test_compute_layout(&mut root, 800.0);

        let containing_block = Rect::new(
            root.padding[3] + root.border[3], // 25
            root.padding[0] + root.border[0], // 25
            (root.rect.width - root.padding[1] - root.padding[3] - root.border[1] - root.border[3])
                .max(0.0),
            (root.rect.height
                - root.padding[0]
                - root.padding[2]
                - root.border[0]
                - root.border[2])
                .max(0.0),
        );

        compute_absolute_positions(&mut root, containing_block, containing_block, &mut renderer);

        // x should be cb.x + left_offset = 25 + 20 = 45
        assert!(
            (root.absolute_children[0].rect.x - 45.0).abs() < 1.0,
            "x should be cb_x + left"
        );
        // y should be cb.y + top_offset = 25 + 10 = 35
        assert!(
            (root.absolute_children[0].rect.y - 35.0).abs() < 1.0,
            "y should be cb_y + top"
        );
    }

    #[test]
    fn test_absolute_in_flex_skipped() {
        // Absolutely positioned child of a flex container is excluded from flex layout
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Flex;
        root.flex_direction = FlexDirection::Row;
        root.padding = [0.0; 4];

        let child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));

        let mut abs_child = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 50.0));
        abs_child.position = PositionType::Absolute;

        let child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));

        root.add_child(child1);
        root.add_child(abs_child);
        root.add_child(child2);

        extract_absolute_children(&mut root);

        // After extraction, only 2 normal-flow children remain for flex layout
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.absolute_children.len(), 1);

        test_compute_layout(&mut root, 800.0);

        // Flex layout should only position the 2 remaining children
        assert!((root.children[0].rect.x - 0.0).abs() < 1.0);
        // child2 should be after child1 in flex order (index 1)
        assert!(root.children[1].rect.x >= root.children[0].rect.x);
    }

    #[test]
    fn test_absolute_sibling_ordering() {
        // Siblings before and after an absolute child are adjacent after extraction
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [10.0; 4];

        let sibling_a =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);

        let mut abs_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 100.0, 50.0), DisplayType::Block);
        abs_child.position = PositionType::Absolute;

        let sibling_b =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);

        root.add_child(sibling_a);
        root.add_child(abs_child);
        root.add_child(sibling_b);

        extract_absolute_children(&mut root);

        // sibling_a and sibling_b should now be adjacent in children vec
        assert_eq!(root.children.len(), 2);

        test_compute_layout(&mut root, 800.0);

        // sibling_b should be directly below sibling_a (no gap from absolute child)
        assert!(root.children[1].rect.y >= root.children[0].rect.bottom());
    }

    #[test]
    fn test_collect_rects_includes_absolute() {
        // Render rect collection includes rectangles from absolutely positioned children
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));

        let normal_child =
            LayoutNode::new_with_display(Rect::new(10.0, 10.0, 200.0, 100.0), DisplayType::Block);

        let mut abs_child =
            LayoutNode::new_with_display(Rect::new(50.0, 50.0, 150.0, 80.0), DisplayType::Block);
        abs_child.background_color = Some([255, 0, 0, 255]);
        abs_child.position = PositionType::Absolute;

        root.add_child(normal_child);
        root.absolute_children.push(abs_child);

        let rects = collect_render_rects(&root);

        // The absolute child has a background color and should be in the collected rects
        assert!(
            rects.iter().any(|(_, c)| c == &Some([255, 0, 0, 255])),
            "Absolute child's colored rect should appear in render rects"
        );
    }

    #[test]
    fn test_absolute_child_with_own_children() {
        // An absolute node with nested block children positions them correctly inside its box
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [0.0; 4];

        let mut abs_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        abs_child.position = PositionType::Absolute;
        abs_child.offsets = [Some(20.0), None, None, Some(30.0)];
        abs_child.padding = [10.0; 4];

        // Add a block child inside the absolute node
        let inner_block =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        abs_child.add_child(inner_block);

        root.add_child(abs_child);
        extract_absolute_children(&mut root);

        let mut renderer = crate::render::text::TextRenderer::new();
        test_compute_layout(&mut root, 800.0);

        let containing_block = Rect::new(0.0, 0.0, 800.0, 600.0);
        compute_absolute_positions(&mut root, containing_block, containing_block, &mut renderer);

        // The absolute child should be positioned at (30, 20)
        assert!((root.absolute_children[0].rect.x - 30.0).abs() < 1.0);
        assert!((root.absolute_children[0].rect.y - 20.0).abs() < 1.0);

        // The inner block child should be positioned within the absolute node's padding box
        let abs_node = &root.absolute_children[0];
        assert!(
            abs_node.children[0].rect.x
                >= abs_node.rect.x + abs_node.padding[3] + abs_node.border[3],
            "Inner child x should start after absolute node's left padding+border"
        );
        // Note: compute_block_children sets y positions relative to 0, starting at parent.padding[0],
        // so the inner child's y is within the absolute node's content area (positive and > 0)
        assert!(
            abs_node.children[0].rect.y >= abs_node.padding[0] + abs_node.border[0],
            "Inner child y should start after absolute node's top padding+border"
        );
    }

    #[test]
    fn test_absolute_default_offsets_zero() {
        // Absolute with no explicit offsets uses 0 for position (top-left of containing block)
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.padding = [0.0; 4];

        let mut abs_child =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        abs_child.position = PositionType::Absolute;
        // offsets are all None (defaults)

        root.add_child(abs_child);
        extract_absolute_children(&mut root);

        let mut renderer = crate::render::text::TextRenderer::new();
        test_compute_layout(&mut root, 800.0);

        let containing_block = Rect::new(0.0, 0.0, 800.0, 600.0);
        compute_absolute_positions(&mut root, containing_block, containing_block, &mut renderer);

        // With no offsets set, defaults to (0, 0) in containing block coords
        assert!(
            (root.absolute_children[0].rect.x - 0.0).abs() < 1.0,
            "x should default to 0 when left offset is None"
        );
        assert!(
            (root.absolute_children[0].rect.y - 0.0).abs() < 1.0,
            "y should default to 0 when top offset is None"
        );
    }

    // ------ Overflow Clipping Tests ------

    #[test]
    fn test_overflow_visible_no_clipping() {
        // When overflow is Visible, child rects are not clipped.
        let mut child = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        child.background_color = Some([255, 0, 0, 255]);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        root.overflow = Overflow::Visible;
        // Content box of root = rect itself since padding/border/margin are 0
        root.add_child(child);

        let rects = collect_render_rects(&root);
        // Child should appear with its full unclipped dimensions
        assert!(!rects.is_empty());
        let child_rect = rects
            .iter()
            .find(|r| r.1 == Some([255, 0, 0, 255]))
            .expect("child colored rect");
        assert_eq!(child_rect.0.width, 200.0);
        assert_eq!(child_rect.0.height, 200.0);
    }

    #[test]
    fn test_overflow_hidden_clips_children() {
        // When overflow is Hidden, child rects are clipped to the parent's content box.
        let mut child = LayoutNode::new(Rect::new(50.0, 50.0, 200.0, 200.0));
        child.background_color = Some([0, 255, 0, 255]);

        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        root.overflow = Overflow::Hidden;
        // Content box = rect since padding/border/margin are all 0
        root.add_child(child);

        let rects = collect_render_rects(&root);
        let child_rect = rects
            .iter()
            .find(|r| r.1 == Some([0, 255, 0, 255]))
            .expect("child colored rect");
        // Child rect [50,50,200x200] clipped to content box [0,0,100x100] -> [50,50,50x50]
        assert_eq!(child_rect.0.x, 50.0);
        assert_eq!(child_rect.0.y, 50.0);
        assert_eq!(child_rect.0.width, 50.0);
        assert_eq!(child_rect.0.height, 50.0);
    }

    #[test]
    fn test_partial_rect_intersection() {
        // A rect partially overlapping a clip region yields the intersection.
        let mut child = LayoutNode::new(Rect::new(80.0, 0.0, 50.0, 50.0));
        child.background_color = Some([0, 0, 255, 255]);

        let mut container = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        container.overflow = Overflow::Hidden;
        container.add_child(child);

        let rects = collect_render_rects(&container);
        let child_rect = rects
            .iter()
            .find(|r| r.1 == Some([0, 0, 255, 255]))
            .expect("child rect");
        // [80,0,50x50] clipped to [0,0,100x100] -> [80,0,20x50]
        assert_eq!(child_rect.0.x, 80.0);
        assert_eq!(child_rect.0.width, 20.0);
        assert_eq!(child_rect.0.height, 50.0);

        // A rect fully outside the clip region is skipped entirely
        let mut outside = LayoutNode::new(Rect::new(150.0, 150.0, 50.0, 50.0));
        outside.background_color = Some([255, 255, 0, 255]);
        container.add_child(outside);

        let rects2 = collect_render_rects(&container);
        assert!(rects2.iter().all(|r| r.1 != Some([255, 255, 0, 255])));
    }

    #[test]
    fn test_nested_overflow_containers() {
        // Two nested overflow:hidden containers clip correctly (intersection of both).
        let mut grandchild = LayoutNode::new(Rect::new(80.0, 80.0, 100.0, 100.0));
        grandchild.background_color = Some([128, 128, 128, 255]);

        let mut inner = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        inner.overflow = Overflow::Hidden;
        inner.add_child(grandchild);

        let mut outer = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 50.0));
        outer.overflow = Overflow::Hidden;
        // Outer content box = [0,0,200x50] (no padding/border/margin)
        // Inner content box = [0,0,100x100]
        // Grandchild [80,80,100x100] clipped to both:
        //   vs inner [0,0,100x100] -> [80,80,20x20]
        //   vs outer [0,0,200x50]  -> fully outside (y=80 >= outer bottom y=50) -> skipped
        outer.add_child(inner);

        let rects = collect_render_rects(&outer);
        // Grandchild rect is fully outside the outer clip (y=80 >= outer bottom y=50)
        assert!(rects.iter().all(|r| r.1 != Some([128, 128, 128, 255])));

        // Now test with a grandchild that falls within both clips
        let mut gc2 = LayoutNode::new(Rect::new(10.0, 10.0, 30.0, 30.0));
        gc2.background_color = Some([64, 64, 64, 255]);

        let mut inner2 = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        inner2.overflow = Overflow::Hidden;
        inner2.add_child(gc2);

        let mut outer2 = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        outer2.overflow = Overflow::Hidden;
        outer2.add_child(inner2);

        let rects2 = collect_render_rects(&outer2);
        let gc2_rect = rects2
            .iter()
            .find(|r| r.1 == Some([64, 64, 64, 255]))
            .expect("gc2 rect within both clips");
        // Within inner [0,0,100x100] and outer [0,0,200x200] -> no clipping needed
        assert_eq!(gc2_rect.0.x, 10.0);
        assert_eq!(gc2_rect.0.y, 10.0);
        assert_eq!(gc2_rect.0.width, 30.0);
        assert_eq!(gc2_rect.0.height, 30.0);
    }

    // ------ Box Sizing Tests ------

    #[test]
    fn test_block_border_box_width() {
        // With border-box, the content width = total width - padding - border
        let arena = crate::html::parse_html(
            "<div style='width:200px; box-sizing:border-box; padding:10px'><p>content</p></div>",
        );
        let stylesheet = crate::css::parser::parse_stylesheet(
            "div { width: 200px; box-sizing: border-box; padding: 10px; }",
        );
        let styles = crate::css::compute_styles_for_tree(&arena, &stylesheet, (1024.0, 768.0));

        let nodes = arena.nodes.borrow();
        let div_id = nodes.iter().position(|n| {
            n.is_element()
                && n.tag_name()
                    .map(|t| t.to_string() == "div")
                    .unwrap_or(false)
        });
        drop(nodes);

        let div_id = div_id.expect("Expected to find a <div> node");

        let root_layout = build_layout_tree(
            div_id as u32,
            &styles,
            |id| {
                let handle = crate::html::DomHandle(crate::html::NodeId::from_raw(id));
                arena.get(handle)
            },
            800.0,
        );

        // Verify the layout node has border-box and explicit width
        assert_eq!(root_layout.box_sizing, BoxSizing::BorderBox);
        assert_eq!(root_layout.explicit_width, Some(200.0));
    }

    // ------ Flex Percentage Basis Tests ------

    #[test]
    fn test_flex_percentage_basis_two_columns() {
        // Two flex items with 50% flex-basis each should split the container evenly
        let arena = crate::html::parse_html(
            "<div style='display:flex'><div style='flex-basis:50%'>left</div><div style='flex-basis:50%'>right</div></div>",
        );
        let stylesheet = crate::css::parser::parse_stylesheet(
            "div { display: flex; } div > div { flex-basis: 50%; }",
        );
        let styles = crate::css::compute_styles_for_tree(&arena, &stylesheet, (1024.0, 768.0));

        let nodes = arena.nodes.borrow();
        let container_id = nodes.iter().position(|n| {
            n.is_element()
                && n.tag_name()
                    .map(|t| t.to_string() == "div")
                    .unwrap_or(false)
        });
        drop(nodes);

        let container_id = container_id.expect("Expected to find a <div> container");

        let mut root_layout = build_layout_tree(
            container_id as u32,
            &styles,
            |id| {
                let handle = crate::html::DomHandle(crate::html::NodeId::from_raw(id));
                arena.get(handle)
            },
            800.0,
        );

        test_compute_layout(&mut root_layout, 800.0);

        // Each child with 50% basis should get ~400px (50% of 800)
        if root_layout.children.len() >= 2 {
            assert!(
                (root_layout.children[0].rect.width - 400.0).abs() < 10.0,
                "First child width should be ~400px (50%% of 800), got {}",
                root_layout.children[0].rect.width
            );
            assert!(
                (root_layout.children[1].rect.width - 400.0).abs() < 10.0,
                "Second child width should be ~400px (50%% of 800), got {}",
                root_layout.children[1].rect.width
            );
        }
    }

    // ------ Min/Max Width Clamping Tests ------

    #[test]
    fn test_flex_min_width_clamp() {
        // Flex items with min-width constraint should not shrink below that value
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 400.0, 0.0));
        root.display = DisplayType::Flex;
        root.padding = [0.0; 4];

        let mut child1 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child1.flex_basis = FlexBasis::Pixels(100.0);
        child1.flex_shrink = 1.0;
        child1.min_width = Some(150.0);

        let mut child2 = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        child2.flex_basis = FlexBasis::Pixels(300.0);
        child2.flex_shrink = 1.0;

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 400.0);

        // Without min-width clamp, child1 would shrink below 150px.
        // With min_width=150, it should not go below that.
        assert!(
            root.children[0].rect.width >= 150.0 - 1.0,
            "Child with min_width should not shrink below 150px, got {}",
            root.children[0].rect.width
        );
    }

    // ------ CSS Grid Layout Tests ------

    #[test]
    fn test_grid_four_columns() {
        // Four 1fr tracks: children fill row by row
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Grid;
        root.padding = [0.0; 4];
        root.grid_columns = vec![
            GridTrack::Fr(1.0),
            GridTrack::Fr(1.0),
            GridTrack::Fr(1.0),
            GridTrack::Fr(1.0),
        ];

        // Add 4 children (one per column)
        for _ in 0..4 {
            root.add_child(LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0)));
        }

        test_compute_layout(&mut root, 800.0);

        // Each column should get ~200px (800 / 4)
        for i in 0..4 {
            assert!(
                (root.children[i].rect.width - 200.0).abs() < 1.0,
                "Child {} width should be ~200px, got {}",
                i,
                root.children[i].rect.width
            );
        }

        // Children should be positioned left to right
        for i in 1..4 {
            assert!(
                root.children[i].rect.x > root.children[i - 1].rect.x,
                "Child {} should be to the right of child {}",
                i,
                i - 1
            );
        }

        // All children on same row should have same y
        for i in 1..4 {
            assert!(
                (root.children[i].rect.y - root.children[0].rect.y).abs() < 1.0,
                "All children on same row should share y position"
            );
        }
    }

    #[test]
    fn test_grid_fallback_to_block() {
        // Grid without explicit columns falls back to block layout
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Grid;
        root.padding = [10.0; 4];
        // No grid_columns set

        let child1 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);
        let child2 =
            LayoutNode::new_with_display(Rect::new(0.0, 0.0, 0.0, 0.0), DisplayType::Block);

        root.add_child(child1);
        root.add_child(child2);

        test_compute_layout(&mut root, 800.0);

        // Children should be stacked vertically (block fallback)
        assert!(root.children[1].rect.y >= root.children[0].rect.y);
        // Both should have full available width minus padding
        assert!((root.children[0].rect.width - 780.0).abs() < 5.0);
    }

    #[test]
    fn test_grid_two_by_two() {
        // Two columns with 4 children -> 2 rows of 2
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 600.0, 0.0));
        root.display = DisplayType::Grid;
        root.padding = [0.0; 4];
        root.grid_columns = vec![GridTrack::Fr(1.0), GridTrack::Fr(1.0)];

        // Each item is given a height: a row is as tall as what is in it, and
        // empty items would leave every row at zero — which is what CSS says,
        // and would make "the second row is below the first" vacuous.
        for _ in 0..4 {
            let mut child = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
            child.explicit_height = Some(40.0);
            root.add_child(child);
        }

        test_compute_layout(&mut root, 600.0);

        // Each column ~300px
        assert!((root.children[0].rect.width - 300.0).abs() < 1.0);
        assert!((root.children[1].rect.width - 300.0).abs() < 1.0);

        // First row children at y=0, second row below
        assert!(
            root.children[2].rect.y >= root.children[0].rect.y + 40.0,
            "the second row should start below a 40px first row, got {} and {}",
            root.children[0].rect.y,
            root.children[2].rect.y
        );
        // Second row starts after first row height + gap
        assert!(
            (root.children[2].rect.x - root.children[0].rect.x).abs() < 1.0,
            "Second row first child should align with first row first child"
        );
    }

    #[test]
    fn test_grid_with_fixed_and_fr() {
        // Layout: 200px 1fr -> fixed col + flexible col in 800px container
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Grid;
        root.padding = [0.0; 4];
        root.grid_columns = vec![GridTrack::Fixed(200.0), GridTrack::Fr(1.0)];

        for _ in 0..2 {
            root.add_child(LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0)));
        }

        test_compute_layout(&mut root, 800.0);

        assert!((root.children[0].rect.width - 200.0).abs() < 1.0);
        // Second column: (800 - 200) = 600px for the fr track
        assert!((root.children[1].rect.width - 600.0).abs() < 1.0);
    }

    #[test]
    fn test_grid_with_gap() {
        // Two columns with a 10px gap between them
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 0.0));
        root.display = DisplayType::Grid;
        root.padding = [0.0; 4];
        root.grid_columns = vec![GridTrack::Fr(1.0), GridTrack::Fr(1.0)];
        root.grid_column_gap = 10.0;

        for _ in 0..2 {
            root.add_child(LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0)));
        }

        test_compute_layout(&mut root, 800.0);

        // Each fr gets (800 - 10) / 2 = 395px
        assert!((root.children[0].rect.width - 395.0).abs() < 1.0);
        assert!((root.children[1].rect.width - 395.0).abs() < 1.0);
        // Second child x = 395 + 10 gap = 405
        assert!((root.children[1].rect.x - 405.0).abs() < 1.0);
    }

    #[test]
    fn test_grid_order_default() {
        // Default order is 0
        let node = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        assert_eq!(node.order, 0);
    }

    // ---- Hit Test Interactive Tests ----

    #[test]
    fn test_hit_test_interactive_no_interaction() {
        let root = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        assert_eq!(hit_test_interactive(&root, 50.0, 50.0), None);
    }

    #[test]
    fn test_hit_test_interactive_link_found() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        let mut link = LayoutNode::new(Rect::new(10.0, 10.0, 80.0, 30.0));
        link.interaction_type = InteractionType::Link;
        root.add_child(link);

        assert_eq!(
            hit_test_interactive(&root, 50.0, 25.0),
            Some(InteractionType::Link)
        );
    }

    #[test]
    fn test_hit_test_interactive_input_found() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        let mut input = LayoutNode::new(Rect::new(10.0, 50.0, 100.0, 20.0));
        input.interaction_type = InteractionType::Input;
        root.add_child(input);

        assert_eq!(
            hit_test_interactive(&root, 60.0, 60.0),
            Some(InteractionType::Input)
        );
    }

    #[test]
    fn test_hit_test_interactive_outside_rect() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        let mut link = LayoutNode::new(Rect::new(10.0, 10.0, 80.0, 30.0));
        link.interaction_type = InteractionType::Link;
        root.add_child(link);

        // Point outside the link rect should return None
        assert_eq!(hit_test_interactive(&root, 200.0, 200.0), None);
    }

    #[test]
    fn test_hit_test_interactive_topmost_wins() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        // First child (link) occupies a larger area
        let mut link = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 100.0));
        link.interaction_type = InteractionType::Link;
        root.add_child(link);
        // Second child (input) overlaps and renders on top (added later)
        let mut input = LayoutNode::new(Rect::new(20.0, 20.0, 80.0, 80.0));
        input.interaction_type = InteractionType::Input;
        root.add_child(input);

        // Point in overlap area should return Input (topmost)
        assert_eq!(
            hit_test_interactive(&root, 50.0, 50.0),
            Some(InteractionType::Input)
        );
        // Point in link-only area should return Link
        assert_eq!(
            hit_test_interactive(&root, 15.0, 15.0),
            Some(InteractionType::Link)
        );
    }

    #[test]
    fn test_hit_test_interactive_nested() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        let mut parent_node = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 100.0));
        let mut child_link = LayoutNode::new(Rect::new(20.0, 20.0, 40.0, 40.0));
        child_link.interaction_type = InteractionType::Link;
        parent_node.add_child(child_link);
        root.add_child(parent_node);

        assert_eq!(
            hit_test_interactive(&root, 30.0, 30.0),
            Some(InteractionType::Link)
        );
    }

    #[test]
    fn test_hit_test_interactive_absolute_child() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        let mut abs_link = LayoutNode::new(Rect::new(50.0, 50.0, 60.0, 30.0));
        abs_link.interaction_type = InteractionType::Link;
        root.absolute_children.push(abs_link);

        assert_eq!(
            hit_test_interactive(&root, 70.0, 60.0),
            Some(InteractionType::Link)
        );
    }

    // ---- hit_test_dom_path Tests ----

    #[test]
    fn test_hit_test_dom_path_basic() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.dom_node_id = Some(0); // document/root node

        let mut link = LayoutNode::new(Rect::new(20.0, 20.0, 60.0, 30.0));
        link.dom_node_id = Some(2); // e.g., <a href="#">

        let mut child = LayoutNode::new(Rect::new(10.0, 10.0, 180.0, 180.0));
        child.dom_node_id = Some(1); // e.g., <body>
        child.add_child(link);
        root.add_child(child);

        // Hit inside the link should return [root, body, link]
        let path = hit_test_dom_path(&root, 30.0, 30.0);
        assert_eq!(path, vec![0u32, 1, 2]);
    }

    #[test]
    fn test_hit_test_dom_path_outside_child() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.dom_node_id = Some(0);

        let mut child = LayoutNode::new(Rect::new(50.0, 50.0, 100.0, 100.0));
        child.dom_node_id = Some(1);
        root.add_child(child);

        // Hit at (20, 20) is inside root but outside child → path should be [root] only
        let path = hit_test_dom_path(&root, 20.0, 20.0);
        assert_eq!(path, vec![0u32]);
    }

    #[test]
    fn test_hit_test_dom_path_outside_all() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        root.dom_node_id = Some(0);

        // Hit completely outside the root rect
        let path = hit_test_dom_path(&root, 200.0, 200.0);
        assert!(path.is_empty());
    }

    #[test]
    fn test_hit_test_dom_path_text_node_skipped() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.dom_node_id = Some(0);

        // <a> element with text child (text node has no dom_node_id)
        let mut link = LayoutNode::new(Rect::new(10.0, 10.0, 80.0, 30.0));
        link.dom_node_id = Some(1); // the <a> element

        let text = LayoutNode::new(Rect::new(15.0, 15.0, 70.0, 20.0));
        // text node: dom_node_id stays None (default)
        link.add_child(text);
        root.add_child(link);

        // Hit inside text node → path should be [root, link] (text node skipped)
        let path = hit_test_dom_path(&root, 20.0, 20.0);
        assert_eq!(path, vec![0u32, 1]);
    }

    #[test]
    fn test_hit_test_dom_path_topmost_child_wins() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.dom_node_id = Some(0);

        // Two overlapping children - first one added is below the second
        let mut below = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 100.0));
        below.dom_node_id = Some(1);
        root.add_child(below);

        let mut above = LayoutNode::new(Rect::new(20.0, 20.0, 80.0, 80.0));
        above.dom_node_id = Some(2); // rendered on top
        root.add_child(above);

        // Hit in overlap area → should find [root, above] (topmost)
        let path = hit_test_dom_path(&root, 30.0, 30.0);
        assert_eq!(path, vec![0u32, 2]);
    }

    #[test]
    fn test_hit_test_dom_path_absolute_child_on_top() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        root.dom_node_id = Some(0);

        // Normal child
        let mut normal = LayoutNode::new(Rect::new(10.0, 10.0, 100.0, 100.0));
        normal.dom_node_id = Some(1);
        root.add_child(normal);

        // Absolute child (renders on top of normal flow)
        let mut abs = LayoutNode::new(Rect::new(30.0, 30.0, 60.0, 60.0));
        abs.dom_node_id = Some(2);
        root.absolute_children.push(abs);

        // Hit in overlap → should find absolute child (on top)
        let path = hit_test_dom_path(&root, 40.0, 40.0);
        assert_eq!(path, vec![0u32, 2]);
    }

    #[test]
    fn test_hit_test_inline_text_link() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.dom_node_id = Some(0);

        let line_boxes = vec![LineBox {
            y: 10.0,
            x: 0.0,
            baseline_y: 20.0,
            height: 24.0,
            boxes: vec![
                InlineBox::Text {
                    text: "Normal text ".to_string(),
                    width: 80.0,
                    color: None,
                    font_size: 16.0,
                    font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
                    dom_node_id: None,
                    interaction_type: InteractionType::None,
                    text_style: crate::css::TextStyleFlags::default(),
                },
                InlineBox::Text {
                    text: "Nostradamus".to_string(),
                    width: 90.0,
                    color: Some([0, 0, 255, 255]),
                    font_size: 16.0,
                    font_family: crate::css::DEFAULT_FONT_FAMILY.to_string(),
                    dom_node_id: Some(42),
                    interaction_type: InteractionType::Link,
                    text_style: crate::css::TextStyleFlags {
                        underline: true,
                        ..Default::default()
                    },
                },
            ],
        }];
        root.line_boxes = Some(line_boxes);

        // Click on the link word "Nostradamus" at x=120, y=20
        assert_eq!(
            hit_test_interactive(&root, 120.0, 20.0),
            Some(InteractionType::Link)
        );
        assert_eq!(hit_test_dom_path(&root, 120.0, 20.0), vec![0u32, 42]);

        // Click on normal text at x=30, y=20
        assert_eq!(hit_test_interactive(&root, 30.0, 20.0), None);
        assert_eq!(hit_test_dom_path(&root, 30.0, 20.0), vec![0u32]);
    }

    /// A click on an inline-block has to reach what is inside it.
    ///
    /// This is how every button on Amazon's sign-in is built: an
    /// inline-block `<span>` carrying the label, with the real
    /// `<input type="submit">` laid over it absolutely. The span shows up in
    /// its parent's line boxes, and stopping the hit test there left the
    /// input — and so the whole form — unreachable: the button looked
    /// pressable and did nothing at all.
    #[test]
    fn test_hit_test_descends_into_an_inline_block_on_a_line() {
        let mut root = LayoutNode::new(Rect::new(0.0, 0.0, 800.0, 600.0));
        root.dom_node_id = Some(0);

        // The inline-block's own box, with the submit control over it.
        let mut button = LayoutNode::new(Rect::new(0.0, 10.0, 200.0, 30.0));
        button.dom_node_id = Some(1);
        let mut submit = LayoutNode::new(Rect::new(0.0, 10.0, 200.0, 30.0));
        submit.dom_node_id = Some(2);
        button.absolute_children.push(submit);
        root.add_child(button);

        root.line_boxes = Some(vec![LineBox {
            y: 10.0,
            x: 0.0,
            baseline_y: 30.0,
            height: 30.0,
            boxes: vec![InlineBox::Element {
                child_index: 0,
                width: 200.0,
                height: 30.0,
                baseline_offset: 0.0,
                dom_node_id: Some(1),
                interaction_type: InteractionType::None,
            }],
        }]);

        assert_eq!(hit_test_dom_path(&root, 100.0, 25.0), vec![0u32, 1, 2]);
    }

    // ------ W2-6: intrinsic widths (`max-content` / `min-content` / `fit-content`) ------

    /// Lay out an HTML fragment against a stylesheet and hand back the `<body>` box.
    fn laid_out(html: &str, css: &str, page_width: f32) -> LayoutNode {
        let arena = crate::html::parse_html(html);
        let author = crate::css::parser::parse_stylesheet(css);
        let stylesheet = crate::css::merge_stylesheets_with_author(
            &crate::css::user_agent_stylesheet(),
            &author,
        );
        let styles = crate::css::compute_styles_for_tree(&arena, &stylesheet, (page_width, 800.0));
        let body_id = {
            let nodes = arena.nodes.borrow();
            nodes
                .iter()
                .position(|n| {
                    n.is_element() && n.tag_name().map(|t| t.to_string()).as_deref() == Some("body")
                })
                .expect("a <body>") as u32
        };
        let mut root = build_layout_tree(
            body_id,
            &styles,
            |id| arena.get(crate::html::DomHandle(crate::html::NodeId::from_raw(id))),
            page_width,
        );
        // The same order `Page::new` runs the pipeline in.
        extract_absolute_children(&mut root);
        let mut renderer = crate::render::text::TextRenderer::new();
        compute_layout(&mut root, page_width, &mut renderer);
        apply_relative_positioning(&mut root);
        place_list_markers(&mut root);
        place_inline_fragments(&mut root);
        let viewport = Rect::new(0.0, 0.0, page_width, 800.0);
        compute_absolute_positions(&mut root, viewport, viewport, &mut renderer);
        root
    }

    /// The first box in the tree that answers the question, absolutes included.
    fn first_box<'a>(
        node: &'a LayoutNode,
        pred: &dyn Fn(&LayoutNode) -> bool,
    ) -> Option<&'a LayoutNode> {
        if pred(node) {
            return Some(node);
        }
        node.children
            .iter()
            .chain(node.absolute_children.iter())
            .find_map(|c| first_box(c, pred))
    }

    fn sized_box(root: &LayoutNode) -> &LayoutNode {
        first_box(root, &|n| n.width_intrinsic.is_some())
            .expect("the box asking for an intrinsic width")
    }

    #[test]
    fn width_max_content_is_the_widest_line_not_the_space_available() {
        // A block fills its parent; `max-content` asks instead for the width
        // the text wants, which on a 1000px page is far narrower.
        let root = laid_out(
            "<body><div class='m'>short</div></body>",
            ".m { width: max-content; }",
            1000.0,
        );
        let w = sized_box(&root).rect.width;
        assert!(
            w > 0.0 && w < 200.0,
            "max-content should hug the text, got {w}"
        );
    }

    #[test]
    fn width_min_content_is_narrower_than_width_max_content() {
        let html = "<body><div class='m'>one two three four five</div></body>";
        let wide = sized_box(&laid_out(html, ".m { width: max-content; }", 1000.0))
            .rect
            .width;
        let narrow = sized_box(&laid_out(html, ".m { width: min-content; }", 1000.0))
            .rect
            .width;
        assert!(
            narrow < wide,
            "min-content ({narrow}) must be narrower than max-content ({wide})"
        );
        assert!(narrow > 0.0, "min-content must still hold the longest word");
    }

    #[test]
    fn width_fit_content_stops_at_the_space_on_offer() {
        // The text wants far more than 60px, so fit-content settles for 60.
        let root = laid_out(
            "<body><div class='m'>one two three four five six seven eight</div></body>",
            ".m { width: fit-content; }",
            60.0,
        );
        let w = sized_box(&root).rect.width;
        assert!(
            w <= 60.0,
            "fit-content must not exceed the available width, got {w}"
        );
    }

    #[test]
    fn an_absolute_box_with_max_content_outgrows_its_containing_block() {
        // The dropdown panel case: the block that positions the menu is only as
        // wide as the button that opens it, and the menu is deliberately wider.
        // Shrink-to-fit caps at the containing block; `max-content` does not.
        let root = laid_out(
            "<body><div class='anchor'><div class='panel'>a much longer menu label</div></div></body>",
            ".anchor { position: relative; width: 12px; }\
             .panel { position: absolute; top: 100%; width: max-content; }",
            1000.0,
        );
        let panel = sized_box(&root);
        assert_eq!(panel.position, PositionType::Absolute);
        assert!(
            panel.rect.width > 12.0,
            "the panel must not be trapped at its anchor's 12px, got {}",
            panel.rect.width
        );
    }

    #[test]
    fn max_width_clamps_an_absolutely_positioned_box() {
        let root = laid_out(
            "<body><div class='anchor'><div class='panel'>a much longer menu label that runs on and on</div></div></body>",
            ".anchor { position: relative; width: 12px; }\
             .panel { position: absolute; width: max-content; max-width: 100px; }",
            1000.0,
        );
        let w = sized_box(&root).rect.width;
        assert!(w <= 100.0, "max-width must cap the panel, got {w}");
    }

    // ------ W2-5: the article tab strip ------

    #[test]
    fn min_height_holds_a_box_open_around_shorter_text() {
        // The article tabs are 32px tall because `min-height` says so; their
        // text is a good deal shorter than that.
        let root = laid_out(
            "<body><div class='t'>tab</div></body>",
            ".t { min-height: 32px; }",
            400.0,
        );
        let tab = first_box(&root, &|n| n.min_height == Some(32.0)).expect("the tab");
        assert!(
            tab.rect.height >= 32.0,
            "min-height must hold the box open, got {}",
            tab.rect.height
        );
    }

    #[test]
    fn max_height_cuts_a_box_down_to_size() {
        let root = laid_out(
            "<body><div class='t'><div>one</div><div>two</div><div>three</div></div></body>",
            ".t { max-height: 20px; }",
            400.0,
        );
        let box_ = first_box(&root, &|n| n.max_height == Some(20.0)).expect("the capped box");
        assert!(
            box_.rect.height <= 20.0,
            "max-height must cap the box, got {}",
            box_.rect.height
        );
    }

    #[test]
    fn an_absolute_after_underlines_the_full_width_of_its_parent() {
        // The 2px rule under the selected tab: `position: absolute; bottom: 0;
        // left: 0; width: 100%` on an `::after`. It used to lose its insets on
        // the way out of the cascade and never resolve its percentage width, so
        // it came out empty and sat on top of the tab's text.
        let root = laid_out(
            "<body><a class='tab'>tab</a></body>",
            ".tab { display: inline-flex; position: relative; min-height: 32px; }\
             .tab::after { content: ''; position: absolute; bottom: 0; left: 0; \
                           width: 100%; height: 2px; background-color: #202122; }",
            400.0,
        );
        let tab = first_box(&root, &|n| n.min_height == Some(32.0)).expect("the tab");
        let rule = tab
            .absolute_children
            .first()
            .expect("the ::after should have been taken out of flow");
        assert_eq!(rule.rect.height, 2.0);
        assert_eq!(
            rule.rect.width, tab.rect.width,
            "`width: 100%` should span the link"
        );
        assert!(
            (rule.rect.bottom() - tab.rect.bottom()).abs() < 0.01,
            "`bottom: 0` should sit the rule on the tab's bottom edge: rule ends at {}, tab at {}",
            rule.rect.bottom(),
            tab.rect.bottom()
        );
    }

    #[test]
    fn a_horizontal_margin_is_taken_off_the_width_only_once() {
        // The margin is the space outside the box; it was subtracted when the
        // box was sized and again when its content area was worked out, so a
        // child of a box with `margin: 0 8px` lost 32px rather than 16.
        let root = laid_out(
            "<body><div class='outer'><div class='inner'>x</div></div></body>",
            "body { margin: 0; } .outer { margin: 0 12px; } .inner { width: 100%; }",
            400.0,
        );
        let outer = first_box(&root, &|n| n.margin[3] == 12.0).expect("the outer box");
        let inner = outer.children.first().expect("the inner box");
        assert_eq!(
            outer.rect.width, 376.0,
            "400 less one 12px margin each side"
        );
        assert_eq!(
            inner.rect.width, outer.rect.width,
            "the inner box fills its parent's content width"
        );
    }

    // ------ W3-5: line height and baseline ------

    #[test]
    fn a_line_is_as_tall_as_line_height_asks() {
        // The property was parsed and then dropped: inline layout used a fixed
        // 1.4 whatever the page said, so ja.wikipedia.org's `line-height: 1.6`
        // body text came out a tenth too tight.
        let mut renderer = crate::render::text::TextRenderer::new();
        let mut heights = Vec::new();
        for lh in [1.0f32, 1.6, 2.4] {
            let mut float_ctx = FloatContext::new();
            let lines = break_into_lines(
                vec![InlineBox::test_text("Hello", 16.0)],
                800.0,
                &mut renderer,
                &mut float_ctx,
                0.0,
                0.0,
                lh,
            );
            heights.push(lines[0].height);
        }
        assert!(
            heights[0] < heights[1] && heights[1] < heights[2],
            "a taller line-height must make a taller line: {heights:?}"
        );
        assert!(
            (heights[2] - 16.0 * 2.4).abs() < 0.01,
            "line-height 2.4 at 16px is 38.4, got {}",
            heights[2]
        );
    }

    #[test]
    fn leading_is_split_evenly_above_and_below_the_text() {
        // Raising `line-height` pushes the text down as much as it pushes the
        // next line away. Adding it all below would ride every line's top.
        let mut renderer = crate::render::text::TextRenderer::new();
        let (ascent, descent, _) =
            renderer.line_metrics(16.0, crate::css::DEFAULT_FONT_FAMILY, "Hello");
        let mut float_ctx = FloatContext::new();
        let lines = break_into_lines(
            vec![InlineBox::test_text("Hello", 16.0)],
            800.0,
            &mut renderer,
            &mut float_ctx,
            0.0,
            0.0,
            3.0,
        );
        let line = &lines[0];
        let above = line.baseline_y - ascent;
        let below = line.height - line.baseline_y - descent;
        assert!(
            (above - below).abs() < 0.01,
            "leading should be split evenly: {above} above, {below} below"
        );
    }

    #[test]
    fn a_japanese_line_is_measured_in_the_face_its_glyphs_are_drawn_in() {
        // A Latin stack has a CJK family appended for a Japanese run, and that
        // face is taller above the baseline and deeper below it. Probing the
        // stack with Latin letters alone took the metrics from a font the
        // Japanese glyphs are not drawn in.
        let mut renderer = crate::render::text::TextRenderer::new();
        let latin = renderer.line_metrics(16.0, "Georgia, serif", "Handgloves");
        let japanese = renderer.line_metrics(16.0, "Georgia, serif", "\u{65e5}\u{672c}\u{8a9e}");
        assert!(
            japanese.0 + japanese.1 >= latin.0 + latin.1,
            "the Japanese face needs at least as much room: {japanese:?} vs {latin:?}"
        );
    }

    #[test]
    fn the_baseline_follows_the_font_not_a_fixed_fraction() {
        // Two faces with different metrics must put the baseline in different
        // places at the same size. If they agree exactly, the metrics are not
        // being read.
        let mut renderer = crate::render::text::TextRenderer::new();
        let (sans_a, sans_d, _) = renderer.line_metrics(16.0, "sans-serif", "Hello");
        let (mono_a, mono_d, _) = renderer.line_metrics(16.0, "monospace", "Hello");
        assert!(sans_a > 0.0 && sans_d > 0.0, "a font must report metrics");
        assert!(mono_a > 0.0 && mono_d > 0.0, "a font must report metrics");
        assert!(
            sans_a > 16.0 * 0.8,
            "a real sans ascent is more than the 0.8 of the size this used to assume, got {sans_a}"
        );
    }

    // ------ W3-2 / W3-3: heading rules and link colour ------

    #[test]
    fn a_heading_carries_the_bottom_border_the_page_asks_for() {
        let root = laid_out(
            "<body><h2>Section</h2></body>",
            "h2 { border-bottom: 2px solid #101418; }",
            600.0,
        );
        let h2 = first_box(&root, &|n| n.border[2] > 0.0).expect("a box with a bottom border");
        assert_eq!(h2.border[2], 2.0);
        assert_eq!(h2.border_style[2], crate::css::BorderStyle::Solid);
        assert_eq!(h2.border_color[2], [16, 20, 24, 255]);
        // Only the bottom: the shorthand names one side and resets that side.
        assert_eq!([h2.border[0], h2.border[1], h2.border[3]], [0.0, 0.0, 0.0]);
    }

    #[test]
    fn a_heading_inside_a_wrapper_gives_the_rule_up_when_told_to() {
        // Modern Wikipedia wraps each heading in `.mw-heading` and moves the
        // rule to the wrapper, so the `<h2>` itself is told `border: 0`. A
        // rule that lands on the heading anyway would double the line.
        let root = laid_out(
            "<body><div class='w'><h2>Section</h2></div></body>",
            "h2 { border-bottom: 1px solid #a2a9b1; } \
             .w { border-bottom: 2px solid #101418; } \
             .w h2 { border: 0; }",
            600.0,
        );
        let bordered: Vec<f32> = {
            let mut v = Vec::new();
            fn walk(n: &LayoutNode, v: &mut Vec<f32>) {
                if n.border[2] > 0.0 {
                    v.push(n.border[2]);
                }
                for c in n.children.iter().chain(n.absolute_children.iter()) {
                    walk(c, v);
                }
            }
            walk(&root, &mut v);
            v
        };
        assert_eq!(bordered, vec![2.0], "only the wrapper draws a rule");
    }

    #[test]
    fn an_author_link_colour_beats_the_user_agent_default() {
        // Vector paints links `#3366cc`, not the UA's `#0645ad` / `#0000ee`.
        let root = laid_out(
            "<body><a href='#'>link</a></body>",
            "a { color: #3366cc; }",
            400.0,
        );
        let runs = collect_text_nodes(&root);
        let link = runs
            .iter()
            .find(|r| r.text.contains("link"))
            .expect("the link run");
        assert_eq!(link.color, [51, 102, 204, 255]);
    }

    // ------ Blockification, and what paints under what ------

    #[test]
    fn an_inline_flex_item_is_blockified() {
        // `.mw-logo-container` is a `<span>` holding two `display: block`
        // images. Left inline as a flex item, it gave them no block layout and
        // both wordmarks were painted at the same spot, one on the other.
        let root = laid_out(
            "<body><a class='logo'><span class='c'><i class='w'></i><i class='t'></i></span></a></body>",
            "body { margin: 0 } .logo { display: flex; } .c { display: inline; } \
             .w { display: block; width: 120px; height: 20px; } \
             .t { display: block; width: 100px; height: 14px; }",
            800.0,
        );
        // Matched on both axes: the span that holds them is 120 wide too.
        let w = first_box(&root, &|n| n.rect.width == 120.0 && n.rect.height == 20.0)
            .expect("the wordmark");
        let t = first_box(&root, &|n| n.rect.width == 100.0 && n.rect.height == 14.0)
            .expect("the tagline");
        assert!(
            t.rect.y >= w.rect.bottom(),
            "the two stack: wordmark ends at {}, tagline starts at {}",
            w.rect.bottom(),
            t.rect.y
        );
    }

    #[test]
    fn a_floated_inline_is_blockified() {
        let root = laid_out(
            "<body><span class='f'>floated</span></body>",
            "body { margin: 0 } .f { display: inline; float: left; }",
            400.0,
        );
        let floated = first_box(&root, &|n| n.float == FloatType::Left).expect("the float");
        assert_eq!(
            floated.display,
            DisplayType::Block,
            "a float has no line to sit on, so it is block-level"
        );
    }

    #[test]
    fn an_inline_background_paints_under_the_words_on_its_line() {
        // The container emits the whole of its line boxes at once, before the
        // walk reaches the inline boxes inside it — so appending an inline
        // box's background to the same list put it over the words it is meant
        // to sit behind. ja.wikipedia.org's main-page headings came out as
        // empty pale boxes.
        let root = laid_out(
            "<body><h2><span class='t'>heading</span></h2></body>",
            "body { margin: 0 } .t { position: relative; background-color: #e0efff; }",
            600.0,
        );
        let items = build_display_list_with_scroll(&root, (0.0, 0.0), (600.0, 400.0));
        let first_text = items
            .iter()
            .position(|i| matches!(i.item, PaintItem::Text(_)))
            .expect("the heading text");
        let highlight = items
            .iter()
            .position(|i| match &i.item {
                PaintItem::Decoration(d) => d.background_color == Some([224, 239, 255, 255]),
                _ => false,
            })
            .expect("the span's background");
        assert!(
            highlight < first_text,
            "the background goes down first: background at {highlight}, text at {first_text}"
        );
    }

    // ------ Estimating a box's height before it is laid out ------

    #[test]
    fn a_row_of_flex_items_is_as_tall_as_the_tallest() {
        // The estimate that runs before flex layout summed the children as
        // though each began a new line, so the flex code was handed a
        // container far taller than its content — and then stretched its one
        // line to fill it. ja.wikipedia.org's header came out 141px instead
        // of 96, with the logo and search box floating apart inside it.
        let root = laid_out(
            "<body><header class='h'><div class='a'></div><div class='b'></div></header></body>",
            "body { margin: 0 } \
             .h { display: flex; align-items: center; padding-top: 8px; \
                  padding-bottom: 8px; } \
             .a { width: 100px; height: 67px; } .b { width: 200px; height: 80px; }",
            800.0,
        );
        let header = first_box(&root, &|n| n.display == DisplayType::Flex).expect("the header");
        assert_eq!(
            header.rect.height, 96.0,
            "the tallest item (80) plus the header's own 8px above and below"
        );
    }

    #[test]
    fn a_run_of_inline_children_is_as_tall_as_the_tallest() {
        // They share a line, so the estimate must not stack them. Summing gave
        // `<div id="welcome">` the height of its `<a>` plus the text beside
        // it — 69px for a 38px line — and this estimate is a floor the real
        // layout only ever raises.
        let root = laid_out(
            "<body><div class='w'><a>link</a>and text beside it</div></body>",
            "body { margin: 0 } .w { font-size: 20px; }",
            800.0,
        );
        let holder = first_box(&root, &|n| n.line_boxes.is_some()).expect("the box");
        let line = holder.line_boxes.as_ref().unwrap()[0].height;
        assert!(
            (holder.rect.height - line).abs() < 0.01,
            "one line of content is one line tall: box {} vs line {line}",
            holder.rect.height
        );
    }

    #[test]
    fn a_framed_box_keeps_its_padding_on_both_sides() {
        // `parent_y` is a box's content top, worked out by the caller. Adding
        // the padding again inside pushed the content down by it and left
        // nothing below the last child, so the welcome panel's last line ran
        // into its own bottom border.
        let root = laid_out(
            "<body><div class='f'><div class='a'></div></div></body>",
            "body { margin: 0 } .f { padding: 8px; border: 1px solid #000; } \
             .a { height: 20px; }",
            400.0,
        );
        let framed = first_box(&root, &|n| n.padding[0] == 8.0).expect("the framed box");
        let inner = framed.children.first().expect("the child");
        assert_eq!(framed.rect.height, 38.0, "1 + 8 + 20 + 8 + 1");
        assert_eq!(
            inner.rect.y - framed.rect.y,
            9.0,
            "border then padding above"
        );
        assert_eq!(
            framed.rect.bottom() - inner.rect.bottom(),
            9.0,
            "and the same below"
        );
    }

    #[test]
    fn a_column_of_boxes_still_adds_up() {
        // The control: boxes that stack are summed, which is the case the
        // measure was written for.
        let root = laid_out(
            "<body><div class='c'><div class='a'></div><div class='b'></div></div></body>",
            "body { margin: 0 } .a { height: 30px; } .b { height: 40px; }",
            800.0,
        );
        let holder = first_box(&root, &|n| n.children.len() == 2).expect("the container");
        assert_eq!(holder.rect.height, 70.0);
    }

    #[test]
    fn an_empty_padded_box_is_its_padding_tall() {
        // 10px above nothing and 10px below it. The measure returned its own
        // padding and every caller added it again.
        let root = laid_out(
            "<body><div class='p'></div></body>",
            "body { margin: 0 } .p { padding: 10px; }",
            400.0,
        );
        let padded = first_box(&root, &|n| n.padding[0] == 10.0).expect("the padded box");
        assert_eq!(padded.rect.height, 20.0);
    }

    // ------ What makes no box, and what makes no line ------

    #[test]
    fn a_comment_makes_no_box() {
        // `<div id="siteNotice"><!-- CentralNotice --></div>` is empty in
        // Chrome. The comment was falling through as an element with an empty
        // tag name, getting a box, and standing a line tall.
        let root = laid_out(
            "<body><div class='c'><!-- nothing to see --></div></body>",
            "body { margin: 0 } .c { }",
            400.0,
        );
        let holder = first_box(&root, &|n| {
            n.children.iter().any(|c| c.text.is_none()) || n.rect.height > 0.0
        });
        let empty = first_box(&root, &|n| n.dom_node_id.is_some() && n.children.is_empty());
        let _ = holder;
        assert!(empty.is_some(), "the div itself is still there");
        assert_eq!(
            empty.unwrap().rect.height,
            0.0,
            "and it holds nothing, so it is nothing tall"
        );
    }

    #[test]
    fn a_line_with_nothing_on_it_is_no_line() {
        // CSS: a line box with no text, no preserved white space and no inline
        // box of its own size is a zero-height line box.
        let root = laid_out(
            "<body><div class='e'><span></span></div><div class='after'>x</div></body>",
            "body { margin: 0 } .e { } .after { }",
            400.0,
        );
        let after = first_box(&root, &|n| {
            n.children
                .iter()
                .any(|c| c.text.as_deref().map(str::trim) == Some("x"))
        })
        .expect("the box after the empty one");
        assert_eq!(
            after.rect.y, 0.0,
            "an empty wrapper above it takes no room, got {}",
            after.rect.y
        );
    }

    #[test]
    fn a_line_with_a_sized_inline_on_it_still_has_height() {
        // The control: an inline box with a size of its own is content, and
        // the line has to hold it.
        let root = laid_out(
            "<body><div class='e'><span class='i'></span></div><div class='after'>x</div></body>",
            "body { margin: 0 } .i { display: inline-block; width: 20px; height: 20px; }",
            400.0,
        );
        let after = first_box(&root, &|n| {
            n.children
                .iter()
                .any(|c| c.text.as_deref().map(str::trim) == Some("x"))
        })
        .expect("the box after");
        assert!(
            after.rect.y >= 20.0,
            "a 20px inline box keeps its line open, got {}",
            after.rect.y
        );
    }

    // ------ Grid: named areas, the `grid-template` shorthand, content rows ------

    #[test]
    fn named_areas_put_items_side_by_side() {
        // Vector 2022's whole skeleton is this: a sidebar beside the article
        // rather than above it. Without named areas every item auto-placed
        // into a single column and the page grew a band of empty space for
        // each one.
        let root = laid_out(
            "<body><div class='g'><div class='side'>side</div><div class='main'>main</div></div></body>",
            ".g { display: grid; grid-template-columns: 200px 1fr; \
                  grid-template-areas: 'side main'; } \
             .side { grid-area: side; } .main { grid-area: main; }",
            1000.0,
        );
        let side = first_box(&root, &|n| n.grid_area.as_deref() == Some("side")).expect("side");
        let main = first_box(&root, &|n| n.grid_area.as_deref() == Some("main")).expect("main");
        assert!(
            (side.rect.y - main.rect.y).abs() < 0.01,
            "both are in the same row: {} vs {}",
            side.rect.y,
            main.rect.y
        );
        assert!(
            main.rect.x >= side.rect.right(),
            "main sits to the right of side: {} vs {}",
            main.rect.x,
            side.rect.right()
        );
        assert_eq!(side.rect.width, 200.0);
    }

    #[test]
    fn an_area_named_out_of_order_still_lands_in_its_row() {
        // The markup order is not the placement order — the area names are.
        let root = laid_out(
            "<body><div class='g'><div class='b'>b</div><div class='a'>a</div></div></body>",
            ".g { display: grid; grid-template-columns: 100px 100px; \
                  grid-template-areas: 'a b'; } \
             .a { grid-area: a; } .b { grid-area: b; }",
            400.0,
        );
        let a = first_box(&root, &|n| n.grid_area.as_deref() == Some("a")).expect("a");
        let b = first_box(&root, &|n| n.grid_area.as_deref() == Some("b")).expect("b");
        assert!(
            a.rect.x < b.rect.x,
            "`a` is the first column whichever order the markup lists them: {} vs {}",
            a.rect.x,
            b.rect.x
        );
    }

    #[test]
    fn an_area_spanning_two_columns_covers_both() {
        let root = laid_out(
            "<body><div class='g'><div class='top'>top</div><div class='l'>l</div>\
             <div class='r'>r</div></div></body>",
            ".g { display: grid; grid-template-columns: 100px 100px; \
                  grid-template-areas: 'top top' 'l r'; } \
             .top { grid-area: top; } .l { grid-area: l; } .r { grid-area: r; }",
            400.0,
        );
        let top = first_box(&root, &|n| n.grid_area.as_deref() == Some("top")).expect("top");
        let l = first_box(&root, &|n| n.grid_area.as_deref() == Some("l")).expect("l");
        assert_eq!(top.rect.width, 200.0, "the banner covers both columns");
        assert!(l.rect.y > top.rect.y, "and the second row is below it");
    }

    #[test]
    fn the_grid_template_shorthand_carries_rows_and_columns() {
        let root = laid_out(
            "<body><div class='g'><div class='a'>a</div><div class='b'>b</div></div></body>",
            ".g { display: grid; grid-template: auto / 150px minmax(0, 1fr); } \
             .a {} .b {}",
            1000.0,
        );
        let g = first_box(&root, &|n| n.grid_columns.len() == 2).expect("the grid container");
        assert_eq!(g.children[0].rect.width, 150.0);
        assert!(
            g.children[1].rect.width > 700.0,
            "`minmax(0, 1fr)` is a plain fr and takes the rest, got {}",
            g.children[1].rect.width
        );
    }

    #[test]
    fn a_minmax_column_does_not_grow_past_its_maximum() {
        let root = laid_out(
            "<body><div class='g'><div class='a'>a</div></div></body>",
            ".g { display: grid; grid-template-columns: minmax(0, 300px); }",
            1000.0,
        );
        let g = first_box(&root, &|n| n.grid_columns.len() == 1).expect("the grid container");
        assert_eq!(g.children[0].rect.width, 300.0);
    }

    #[test]
    fn an_empty_grid_row_takes_no_height() {
        // Rows were sized at a flat 50px whatever was in them, so an empty
        // column on ja.wikipedia.org stood 50px tall and pushed the article
        // down the page.
        let root = laid_out(
            "<body><div class='g'><div class='e'></div><div class='t'>text</div></div></body>",
            ".g { display: grid; grid-template-columns: 1fr; }",
            400.0,
        );
        let g = first_box(&root, &|n| {
            n.display == DisplayType::Grid && n.children.len() >= 2
        })
        .expect("the grid container");
        assert_eq!(
            g.children[0].rect.height, 0.0,
            "an empty item is an empty row"
        );
        assert!(
            g.children[1].rect.y < 1.0,
            "and the row after it starts at the top, got {}",
            g.children[1].rect.y
        );
    }

    // ------ Anonymous boxes inherit from the parent they were invented for ------

    /// Text mixed with a block sibling: the loose text is wrapped in an
    /// anonymous block, which is the box under test.
    const MIXED: &str = "<body><div class='h'>loose text<div>a block</div></div></body>";

    #[test]
    fn an_anonymous_block_does_not_paint_inside_a_hidden_parent() {
        // The line boxes live on the anonymous block, and text is collected
        // from whoever owns the line — so an anonymous box built at the initial
        // `visible` made `visibility: hidden` on its parent do nothing.
        // ja.wikipedia.org's collapsed menus painted every link this way.
        let root = laid_out(MIXED, ".h { visibility: hidden; }", 400.0);
        let items = build_display_list_with_scroll(&root, (0.0, 0.0), (400.0, 800.0));
        let painted: Vec<String> = items
            .iter()
            .filter_map(|i| match &i.item {
                PaintItem::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            painted.is_empty(),
            "nothing under a hidden parent should paint, got {painted:?}"
        );
    }

    #[test]
    fn a_visible_page_still_paints_its_anonymous_blocks() {
        // The control: the same markup with nothing hidden must paint.
        let root = laid_out(MIXED, "", 400.0);
        let items = build_display_list_with_scroll(&root, (0.0, 0.0), (400.0, 800.0));
        let painted = items
            .iter()
            .filter(|i| matches!(i.item, PaintItem::Text(_)))
            .count();
        assert!(painted >= 2, "both runs should paint, got {painted}");
    }

    #[test]
    fn an_anonymous_block_takes_its_parents_line_height() {
        // An anonymous box has no rules to match, so every inherited property
        // is its parent's. Left at the initial value, text inside one was set
        // tighter than the text beside it.
        // Measured through the block sibling: it is stacked under the
        // anonymous box, so a taller line there pushes it further down.
        let top_of_block = |lh: &str| -> f32 {
            let css = format!(".h {{ line-height: {lh}; }}");
            let root = laid_out(MIXED, &css, 400.0);
            first_box(&root, &|n| {
                n.text.as_deref().map(str::trim) == Some("a block")
            })
            .or_else(|| {
                first_box(&root, &|n| {
                    n.children
                        .iter()
                        .any(|c| c.text.as_deref().map(str::trim) == Some("a block"))
                })
            })
            .expect("the block sibling")
            .rect
            .y
        };
        let (a, b) = (top_of_block("1"), top_of_block("3"));
        assert!(
            b > a,
            "the parent's line-height must reach the anonymous box: block at {a} vs {b}"
        );
    }

    // ------ W3: what is hidden from a screen reader is not hidden from sight ------

    #[test]
    fn an_aria_hidden_element_still_gets_a_box() {
        // `aria-hidden="true"` marks an element as redundant for assistive
        // technology — usually because something beside it carries the
        // accessible name — and leaves it on screen. Skipping it took the
        // whole `<label>` of every ja.wikipedia.org dropdown out of the tree,
        // and the masked icon inside it with it.
        let root = laid_out(
            "<body><label aria-hidden='true'><span class='i'></span>menu</label></body>",
            ".i { display: inline-block; width: 20px; height: 20px; }",
            400.0,
        );
        let icon = first_box(&root, &|n| n.explicit_width == Some(20.0));
        assert!(
            icon.is_some(),
            "the icon inside an aria-hidden label should still be laid out"
        );
    }

    #[test]
    fn a_declared_height_is_not_pushed_open_by_taller_content() {
        // The visually-hidden idiom is a 1px box with `overflow: hidden`. If
        // the box grows to its content there is nothing left to clip against,
        // and the text it was meant to hide is laid out at full size.
        let root = laid_out(
            "<body><span class='sr'>a rather long label that would wrap</span></body>",
            ".sr { display: block; position: absolute; width: 1px; height: 1px; \
                   overflow: hidden; }",
            400.0,
        );
        let hidden = first_box(&root, &|n| n.explicit_height == Some(1.0)).expect("the box");
        assert_eq!(hidden.rect.width, 1.0);
        assert_eq!(
            hidden.rect.height, 1.0,
            "content must overflow the declared height, not raise it"
        );
    }

    #[test]
    fn overflow_hidden_clips_the_text_inside_it() {
        let root = laid_out(
            "<body><span class='sr'>a rather long label that would wrap</span></body>",
            ".sr { display: block; position: absolute; width: 1px; height: 1px; \
                   overflow: hidden; }",
            400.0,
        );
        let items = build_display_list_with_scroll(&root, (0.0, 0.0), (400.0, 800.0));
        let runs: Vec<&DisplayItem> = items
            .iter()
            .filter(|i| matches!(i.item, PaintItem::Text(_)))
            .collect();
        assert!(!runs.is_empty(), "the text is still painted, just clipped");
        for run in runs {
            let clip = run.clip.expect("a clip from the overflow ancestor");
            assert!(
                clip.width <= 1.0 && clip.height <= 1.0,
                "the clip should be the 1px box, got {}x{}",
                clip.width,
                clip.height
            );
        }
    }

    #[test]
    fn an_intrinsic_measure_counts_a_nested_frame_once() {
        // The measure used to add a child's padding on top of a figure that
        // already included it, so each level of nesting inflated the answer.
        let mut inner = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        inner.explicit_width = Some(100.0);
        inner.padding = [0.0, 10.0, 0.0, 10.0];
        let mut outer = LayoutNode::new(Rect::new(0.0, 0.0, 0.0, 0.0));
        outer.children.push(inner);

        let mut renderer = crate::render::text::TextRenderer::new();
        let w = compute_shrink_to_fit_width(&outer, 0, &mut renderer);
        assert_eq!(w, 120.0, "100px of content inside a 10px frame is 120px");
    }

    // ------ `position: fixed` ------

    #[test]
    fn a_fixed_box_takes_no_room_in_the_flow() {
        // google.com's side drawer is `position: fixed; height: 100vh`. Left
        // in flow it ate a whole viewport and pushed the page below the fold,
        // which is why the top page came out blank.
        let root = laid_out(
            "<body><div id=side></div><div id=main>MAIN</div></body>",
            "body { margin: 0 } \
             #side { position: fixed; top: 0; left: 0; width: 64px; height: 100vh } \
             #main { height: 20px }",
            800.0,
        );
        let main = first_box(&root, &|n| {
            n.dom_node_id.is_some() && n.explicit_height == Some(20.0)
        })
        .expect("the #main box");
        assert_eq!(
            main.rect.y, 0.0,
            "the fixed drawer is out of flow, so #main starts at the top"
        );
        assert_eq!(
            root.children.len(),
            1,
            "only #main is left in the normal flow"
        );
        assert_eq!(root.absolute_children.len(), 1, "#side was lifted out");
    }

    #[test]
    fn a_fixed_box_is_measured_against_the_viewport_not_its_parent() {
        // `absolute` would measure `top` from the offset parent; `fixed`
        // measures it from the viewport however deep in the tree it sits.
        let root = laid_out(
            "<body><div id=wrap><div id=pop></div></div></body>",
            "body { margin: 0 } \
             #wrap { position: relative; margin-top: 300px; height: 100px } \
             #pop { position: fixed; top: 10px; left: 20px; width: 50px; height: 50px }",
            800.0,
        );
        let pop = first_box(&root, &|n| n.position == PositionType::Fixed).expect("the #pop box");
        assert_eq!(
            (pop.rect.x, pop.rect.y),
            (20.0, 10.0),
            "measured from the viewport, not from #wrap at y=300"
        );
    }

    #[test]
    fn a_fixed_box_holds_still_while_the_page_scrolls() {
        let root = laid_out(
            "<body><div id=bar></div><div id=tall></div></body>",
            "body { margin: 0 } \
             #bar { position: fixed; top: 0; left: 0; width: 800px; height: 40px; \
                    background-color: rgb(1, 2, 3) } \
             #tall { height: 3000px }",
            800.0,
        );

        let bar_top = |scroll: f32| {
            let list = build_display_list_with_scroll(&root, (0.0, scroll), (800.0, 600.0));
            list.iter()
                .find_map(|entry| match &entry.item {
                    PaintItem::Decoration(d) if d.background_color == Some([1, 2, 3, 255]) => {
                        Some(d.y)
                    }
                    _ => None,
                })
                .expect("the fixed bar is painted")
        };

        // The list is painted with the origin moved by `-scroll`, so a box that
        // stays on screen has to move down by exactly as much as the page moved
        // up. Its painted y is the scroll offset itself.
        assert_eq!(bar_top(0.0), 0.0);
        assert_eq!(bar_top(500.0), 500.0, "still at the top of the window");
    }

    #[test]
    fn a_fixed_box_is_blockified_like_an_absolute_one() {
        // `position: fixed` on a `<span>` leaves no line for it to sit on.
        let root = laid_out(
            "<body><span id=s>x</span></body>",
            "#s { position: fixed; top: 0; left: 0 }",
            800.0,
        );
        let s = first_box(&root, &|n| n.position == PositionType::Fixed).expect("the #s box");
        assert_eq!(s.display, DisplayType::Block);
    }

    // ------ a block inside an inline box ------

    #[test]
    fn a_block_inside_an_inline_box_is_laid_out() {
        // CSS 2.1 §9.2.1.1. Left inside the inline box the block was never
        // sized or positioned, and contributed nothing to any height — which
        // is how accounts.google.com's sign-in form came out invisible.
        let root = laid_out(
            "<body><div id=wrap><span><div class=b>TEXT</div></span></div></body>",
            "body { margin: 0 } .b { height: 40px }",
            800.0,
        );
        let block = first_box(&root, &|n| n.explicit_height == Some(40.0)).expect("the block");
        assert_eq!(block.rect.height, 40.0);
        assert_eq!(block.rect.width, 800.0, "it fills the block it is now in");
        let wrap = first_box(&root, &|n| n.rect.height == 40.0 && n.rect.width == 800.0)
            .expect("the wrapper");
        assert_eq!(wrap.rect.height, 40.0, "and it holds the wrapper open");
    }

    #[test]
    fn an_inline_box_is_broken_around_the_block_inside_it() {
        // The pieces on either side stay inline and keep their order; the
        // block becomes their sibling rather than their parent's grandchild.
        let root = laid_out(
            "<body><div id=wrap><span>before<div class=b>MID</div>after</span></div></body>",
            "body { margin: 0 } .b { height: 40px }",
            800.0,
        );
        let wrap = first_box(&root, &|n| {
            n.children.len() == 3 && n.children.iter().any(is_block_child)
        })
        .expect("the wrapper, holding three boxes");
        assert_eq!(wrap.children[0].display, DisplayType::Inline);
        assert!(is_block_child(&wrap.children[1]), "the block sits between");
        assert_eq!(wrap.children[2].display, DisplayType::Inline);
        assert!(
            wrap.rect.height > 40.0,
            "the wrapper is as tall as a line, the block, and another line"
        );
    }

    #[test]
    fn an_unknown_element_holding_a_block_is_broken_the_same_way() {
        // A custom element is `display: inline` because nothing said otherwise
        // — which is right, and is also why Google's page skeletons, built out
        // of `<c-wiz>`, disappeared wholesale.
        let root = laid_out(
            "<body><div id=wrap><c-wiz><div class=b>TEXT</div></c-wiz></div></body>",
            "body { margin: 0 } .b { height: 40px }",
            800.0,
        );
        let block = first_box(&root, &|n| n.explicit_height == Some(40.0)).expect("the block");
        assert_eq!((block.rect.width, block.rect.height), (800.0, 40.0));
    }

    #[test]
    fn a_field_wrapped_in_an_inline_box_still_gets_a_place() {
        // The shape accounts.google.com uses: span > section > div > input.
        // The input kept its own size all along; what it had no place to be.
        let root = laid_out(
            "<body><div id=wrap><span><section><div><input type=text></div></section></span></div></body>",
            "body { margin: 0 } input { width: 300px; height: 40px } section { display: block }",
            800.0,
        );
        let field = first_box(&root, &|n| n.rect.width == 300.0).expect("the field");
        assert_eq!(field.rect.height, 40.0);
        let section = first_box(&root, &|n| {
            n.display == DisplayType::Block && n.rect.height == 40.0 && n.rect.width == 800.0
        });
        assert!(section.is_some(), "its ancestors are as tall as it is");
    }

    #[test]
    fn an_inline_block_holding_a_block_is_left_whole() {
        // `inline-block` is a block container. A block child is something it
        // can already lay out, so there is nothing to break.
        let root = laid_out(
            "<body><div id=wrap><span class=ib><div class=b>TEXT</div></span></div></body>",
            "body { margin: 0 } .ib { display: inline-block } .b { height: 40px }",
            800.0,
        );
        let ib =
            first_box(&root, &|n| n.display == DisplayType::InlineBlock).expect("the inline-block");
        assert_eq!(ib.children.len(), 1, "it keeps its child");
        assert!(is_block_child(&ib.children[0]));
    }

    // ------ inline SVG ------

    #[test]
    fn an_inline_svg_is_serialised_with_its_namespace() {
        // The HTML parser knows an inline `<svg>` is SVG without being told.
        // The renderer, handed the same markup back as standalone XML, does
        // not — and answers "no root node" rather than drawing anything.
        let root = laid_out(
            "<body><svg viewBox='0 0 24 24'><path d='M2,2 L20,2 L20,20 Z'/></svg></body>",
            "",
            800.0,
        );
        let svg = first_box(&root, &|n| n.image_src.is_some()).expect("the <svg> box");
        let src = svg.image_src.as_deref().unwrap();
        assert!(
            src.contains("xmlns=\"http://www.w3.org/2000/svg\""),
            "the namespace goes on: {src}"
        );
        assert!(
            crate::render::render_svg_to_rgba(
                src.trim_start_matches("data:image/svg+xml;utf8,"),
                24.0,
                24.0
            )
            .is_some(),
            "and the renderer can now read it"
        );
    }

    #[test]
    fn an_svg_that_declares_its_own_namespace_is_left_alone() {
        let root = laid_out(
            "<body><svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'>             <path d='M2,2 L20,2 L20,20 Z'/></svg></body>",
            "",
            800.0,
        );
        let svg = first_box(&root, &|n| n.image_src.is_some()).expect("the <svg> box");
        let src = svg.image_src.as_deref().unwrap();
        assert_eq!(
            src.matches("xmlns=").count(),
            1,
            "not declared twice: {src}"
        );
    }

    // ------ flex properties on inline-level items ------

    #[test]
    fn an_inline_level_flex_item_still_grows() {
        // `display` says what a box does with its own contents; whether it is a
        // flex item is its parent's business. The two arms of the tree builder
        // disagreed about that: the inline one dropped `flex-grow` on the
        // floor, so google.com's `.AorTac` — `inline-block` with `flex-grow: 1`,
        // holding the whole account bar — took its content width and left the
        // bar pinned to the left of a 1565px row.
        // An *empty* `display: inline` child of a flex container is dropped
        // before it ever becomes an item, so this one is given content.
        for display in ["inline-block", "block", "inline"] {
            let root = laid_out(
                "<body><div class=row><div class=a></div><div class=x>x</div></div></body>",
                &format!(
                    "body {{ margin: 0 }} .row {{ display: flex; width: 800px }}                      .a {{ width: 100px }} .x {{ display: {display}; flex-grow: 1 }}"
                ),
                800.0,
            );
            let row = first_box(&root, &|n| n.display == DisplayType::Flex).expect("the row");
            let grower = row.children.last().expect("the second item");
            assert_eq!(
                grower.flex_grow, 1.0,
                "display: {display} must not lose flex-grow"
            );
            assert_eq!(
                grower.rect.width, 700.0,
                "display: {display} should take the 700px left over"
            );
        }
    }

    #[test]
    fn an_inline_level_flex_item_keeps_shrink_and_basis_too() {
        let root = laid_out(
            "<body><div class=row><div class=x></div></div></body>",
            "body { margin: 0 } .row { display: flex; width: 800px }              .x { display: inline-block; flex-shrink: 0; flex-basis: 120px }",
            800.0,
        );
        let row = first_box(&root, &|n| n.display == DisplayType::Flex).expect("the row");
        let item = &row.children[0];
        assert_eq!(item.flex_shrink, 0.0);
        assert_eq!(item.flex_basis, FlexBasis::Pixels(120.0));
    }

    // ------ percentage heights ------

    /// `laid_out` builds from `<body>`, so it cannot show the viewport
    /// reaching `html`. This runs the real pipeline, which can.
    fn page_boxes(html: &str, css: &str, w: f32, h: f32) -> LayoutNode {
        crate::page::Page::new(html, css, w, h).layout_root
    }

    /// Words enough to wrap several times in a narrow column.
    ///
    /// Wrapping is the thing the pre-layout estimate cannot see: it measures a
    /// run of text as one line, because it does not yet know how wide the box
    /// will be. A card whose title wraps to four lines is measured at one, and
    /// that is where the error comes from on a real page.
    const WRAPPING_TEXT: &str = "a long product title that has to wrap across \
        several lines inside a narrow card because there is no room for it";

    #[test]
    fn a_wrapped_line_is_as_tall_as_its_items_turned_out_to_be() {
        // Four cards, two to a line, and the second holds text that wraps —
        // so its real height is several times the guess made before layout.
        // The line has to be as tall as what the cards became.
        //
        // This is Amazon's search results: every card was measured at a
        // fraction of its real height, so each row of results was drawn on top
        // of the one above it, overlapping by more than half a card.
        let root = page_boxes(
            &format!(
                "<body><div id=grid>\
                   <div class=card>one</div>\
                   <div class=card>{WRAPPING_TEXT}</div>\
                   <div class=card>three</div>\
                   <div class=card>four</div>\
                 </div></body>"
            ),
            "body { margin: 0 } \
             #grid { display: flex; flex-wrap: wrap; width: 200px } \
             .card { width: 100px }",
            400.0,
            600.0,
        );

        let grid = first_box(&root, &|n| matches!(n.display, DisplayType::Flex))
            .expect("the flex container");
        let cards = &grid.children;
        assert_eq!(cards.len(), 4, "four cards, two to a line");

        let first_line_bottom = (0..2)
            .map(|i| cards[i].rect.y + cards[i].rect.height)
            .fold(0.0f32, f32::max);
        let second_line_top = cards[2].rect.y.min(cards[3].rect.y);

        assert!(
            cards[1].rect.height > cards[0].rect.height * 2.0,
            "the fixture is wrong: the wrapping card ({}px) has to be much \
             taller than the one-word one ({}px)",
            cards[1].rect.height,
            cards[0].rect.height
        );
        assert!(
            second_line_top >= first_line_bottom - 0.5,
            "the second line starts at y{second_line_top}, inside a first line \
             that reaches y{first_line_bottom}"
        );
    }

    #[test]
    fn flex_flow_sets_the_direction_and_the_wrapping() {
        // Amazon's navigation is `flex-flow: column nowrap`. Ignoring the
        // shorthand left it a row, and the header ran 700px off the side of
        // the page with the search box crushed to nothing.
        let root = page_boxes(
            "<body><div id=bar><div class=r>a</div><div class=r>b</div></div></body>",
            "body { margin: 0 } \
             #bar { display: flex; flex-flow: column nowrap } \
             .r { height: 30px }",
            800.0,
            600.0,
        );
        let bar = first_box(&root, &|n| matches!(n.display, DisplayType::Flex))
            .expect("the flex container");
        assert_eq!(bar.flex_direction, FlexDirection::Column);
        assert_eq!(bar.flex_wrap, FlexWrap::NoWrap);
        // Stacked, not side by side.
        assert!(bar.children[1].rect.y >= bar.children[0].rect.y + 30.0 - 0.5);
        assert_eq!(bar.children[0].rect.x, bar.children[1].rect.x);
    }

    #[test]
    fn flex_flow_takes_its_two_halves_in_either_order() {
        for value in ["wrap column", "column wrap"] {
            let root = page_boxes(
                "<body><div id=bar><div>a</div></div></body>",
                &format!("#bar {{ display: flex; flex-flow: {value} }}"),
                800.0,
                600.0,
            );
            let bar = first_box(&root, &|n| matches!(n.display, DisplayType::Flex))
                .expect("the flex container");
            assert_eq!(bar.flex_direction, FlexDirection::Column, "for {value:?}");
            assert_eq!(bar.flex_wrap, FlexWrap::Wrap, "for {value:?}");
        }
    }

    #[test]
    fn a_columns_item_is_as_tall_as_its_height_says_not_as_wide_as_its_width() {
        // A column's main axis is vertical, so a declared `height` is what
        // sizes an item along it. Reading the width instead put Amazon's
        // navigation rows a page-width apart — 1565px of empty header.
        let root = page_boxes(
            "<body><div id=bar>\
               <div class=r>a</div><div class=r>b</div><div class=r>c</div>\
             </div></body>",
            "body { margin: 0 } \
             #bar { display: flex; flex-direction: column } \
             .r { height: 30px; width: 700px }",
            800.0,
            600.0,
        );
        let bar = first_box(&root, &|n| matches!(n.display, DisplayType::Flex))
            .expect("the flex container");
        for (index, row) in bar.children.iter().enumerate() {
            assert!(
                (row.rect.y - index as f32 * 30.0).abs() < 0.5,
                "row {index} sits at y{} rather than y{}",
                row.rect.y,
                index as f32 * 30.0
            );
        }
        assert!(
            (bar.rect.height - 90.0).abs() < 1.0,
            "the column is {}px tall, not 90",
            bar.rect.height
        );
    }

    #[test]
    fn an_auto_column_stacks_its_items_by_what_they_grew_to() {
        // No declared heights: each row is as tall as its own contents, and
        // the middle one's text wraps. Stacking by the guess put the rows on
        // top of each other in the same way the wrapped row did.
        let root = page_boxes(
            &format!(
                "<body><div id=bar>\
                   <div class=r>one</div>\
                   <div class=r>{WRAPPING_TEXT}</div>\
                   <div class=r>three</div>\
                 </div></body>"
            ),
            "body { margin: 0 } \
             #bar { display: flex; flex-direction: column; width: 120px }",
            400.0,
            600.0,
        );
        let bar = first_box(&root, &|n| matches!(n.display, DisplayType::Flex))
            .expect("the flex container");

        assert!(
            bar.children[1].rect.height > bar.children[0].rect.height * 2.0,
            "the fixture is wrong: the wrapping row has to be much taller"
        );

        let mut expected = 0.0f32;
        for (index, row) in bar.children.iter().enumerate() {
            assert!(
                (row.rect.y - expected).abs() < 1.0,
                "row {index} sits at y{} rather than y{expected}",
                row.rect.y
            );
            expected += row.rect.height;
        }
        assert!(
            (bar.rect.height - expected).abs() < 1.0,
            "the column is {}px tall for {expected}px of rows",
            bar.rect.height
        );
    }

    #[test]
    fn a_filled_in_control_is_still_a_flex_item() {
        // A form control keeps its value in the same field a text run keeps its
        // text, so "is this bare text?" was answering yes for a typed-in
        // `<input>`. It was then wrapped in an anonymous item and stopped
        // growing: Amazon's email field went from the full width of its
        // bordered box to the 160px default the moment a character was typed,
        // and the box around it stayed where it was.
        let css = "body { margin: 0 } \
                   #frame { display: flex; width: 600px } \
                   #field { flex: 1 }";

        let empty = page_boxes(
            "<body><div id=frame><input id=field></div></body>",
            css,
            800.0,
            600.0,
        );
        let filled = page_boxes(
            "<body><div id=frame><input id=field value=\"someone@example.com\"></div></body>",
            css,
            800.0,
            600.0,
        );

        let width_of = |root: &LayoutNode| {
            let frame = first_box(root, &|n| matches!(n.display, DisplayType::Flex))
                .expect("the flex container");
            assert_eq!(
                frame.children.len(),
                1,
                "the control is the container's own child, not wrapped in an anonymous box"
            );
            frame.children[0].rect.width
        };

        assert!(
            (width_of(&empty) - width_of(&filled)).abs() < 1.0,
            "an empty field is {}px and a filled one {}px; typing must not resize the box",
            width_of(&empty),
            width_of(&filled)
        );
        assert!(
            width_of(&filled) > 500.0,
            "the field should grow to fill its container, not sit at the default width"
        );
    }

    #[test]
    fn percentage_padding_is_a_share_of_the_width_on_every_side() {
        // The aspect-ratio box: an empty div that reserves height in
        // proportion to its own width, so a page can hold a place for a picture
        // whose size it does not know yet. Amazon's search results put every
        // product image in one — `padding-top: 125%` — and with the percentage
        // dropped the box was flat, the image inside it had nowhere to go, and
        // the covers were drawn over the navigation bar.
        let root = page_boxes(
            "<body><div id=frame></div></body>",
            "body { margin: 0 } #frame { width: 200px; padding-top: 125%; padding-left: 10% }",
            800.0,
            600.0,
        );
        let frame = first_box(&root, &|n| n.padding_percent[0].is_some()).expect("the #frame box");

        // Both are a share of the containing block's width, which is the body's
        // 800px — not of the box's own 200px, and not of any height.
        assert!(
            (frame.padding[0] - 1000.0).abs() < 1.0,
            "top padding is {}px, not 125% of the 800px containing block",
            frame.padding[0]
        );
        assert!(
            (frame.padding[3] - 80.0).abs() < 1.0,
            "left padding is {}px, not 10% of 800px",
            frame.padding[3]
        );
        assert!(
            frame.rect.height >= 1000.0,
            "the box is {}px tall; the padding has to hold the space open",
            frame.rect.height
        );
    }

    #[test]
    fn a_fixed_box_off_the_edge_adds_nothing_to_scroll_over() {
        // A fixed box does not move when the page scrolls, so scrolling can
        // never bring more of it into view. Amazon parks its cart flyout just
        // past the right edge; counting it gave the page a scrollbar that
        // reached nothing.
        let root = page_boxes(
            "<body><div id=flyout></div><p>text</p></body>",
            "body { margin: 0 } \
             #flyout { position: fixed; left: 800px; top: 0; width: 220px; height: 400px }",
            800.0,
            600.0,
        );
        let (width, _) = content_extent(&root);
        assert!(
            width <= 800.0,
            "the page claims {width}px of width for a box that cannot be scrolled to"
        );
    }

    #[test]
    fn height_100_percent_chains_down_from_the_viewport() {
        let root = page_boxes(
            "<body><div id=x></div></body>",
            "html, body { height: 100%; margin: 0 } #x { height: 100% }",
            800.0,
            600.0,
        );
        // The document root, <html>, <body> and #x are each 100% of the one
        // above, and the chain starts at the viewport.
        let mut node = &root;
        for depth in 0..4 {
            assert_eq!(
                node.rect.height, 600.0,
                "box at depth {depth} should be the full viewport height"
            );
            let Some(child) = node.children.first() else {
                break;
            };
            node = child;
        }
    }

    #[test]
    fn a_percentage_height_against_an_auto_parent_stays_auto() {
        // CSS: a percentage of an indefinite height computes to `auto`. It must
        // not quietly become zero — that would collapse the box.
        let root = page_boxes(
            "<body><div id=wrap><div id=x>text</div></div></body>",
            "body { margin: 0 } #wrap { } #x { height: 50% }",
            800.0,
            600.0,
        );
        let x = first_box(&root, &|n| n.height_percent == Some(0.5)).expect("the #x box");
        assert!(
            x.rect.height > 0.0,
            "an unresolvable percentage leaves the box as tall as its text, not flat"
        );
        assert!(x.rect.height < 100.0, "and certainly not half the viewport");
    }

    #[test]
    fn min_and_max_height_take_percentages_too() {
        let root = page_boxes(
            "<body><div id=x>text</div></body>",
            "html, body { height: 100%; margin: 0 } #x { min-height: 25% }",
            800.0,
            600.0,
        );
        let x = first_box(&root, &|n| n.min_height_percent == Some(0.25)).expect("the #x box");
        assert_eq!(x.rect.height, 150.0, "25% of a 600px viewport");
    }

    // ------ column flex free space ------

    #[test]
    fn flex_grow_in_a_column_fills_a_definite_height() {
        // The column is 600 tall and holds 40 + 30 of fixed items, so the one
        // growing item takes the 530 between them — and the last item lands at
        // 570 rather than at f32::MAX.
        let root = page_boxes(
            "<body><div class=col><div class=a></div><div class=grow></div><div class=b></div></div></body>",
            "html, body { height: 100%; margin: 0 } \
             .col { display: flex; flex-direction: column; height: 100% } \
             .a { height: 40px } .grow { flex-grow: 1 } .b { height: 30px }",
            800.0,
            600.0,
        );
        let col = first_box(&root, &|n| n.display == DisplayType::Flex).expect("the column");
        assert_eq!(
            col.children[1].rect.height, 530.0,
            "the grower takes the rest"
        );
        assert_eq!(
            col.children[2].rect.y, 570.0,
            "and the last item follows it"
        );
    }

    #[test]
    fn flex_grow_in_an_auto_height_column_grows_by_nothing() {
        // No definite height means no free space to share, so `flex-grow` has
        // nothing to do. Handing it `f32::MAX` instead is what took the whole
        // page to infinity.
        let root = page_boxes(
            "<body><div class=col><div class=a></div><div class=grow></div><div class=b></div></div></body>",
            "body { margin: 0 } \
             .col { display: flex; flex-direction: column } \
             .a { height: 40px } .grow { flex-grow: 1 } .b { height: 30px }",
            800.0,
            600.0,
        );
        let col = first_box(&root, &|n| n.display == DisplayType::Flex).expect("the column");
        assert_eq!(col.children[1].rect.height, 0.0);
        assert_eq!(
            col.rect.height, 70.0,
            "the column is as tall as its contents"
        );
    }

    #[test]
    fn no_box_on_a_flex_page_is_laid_out_at_a_non_finite_size() {
        // A guard rather than a case: an infinity in a rect propagates in
        // silence, and every box after it is placed somewhere nothing is ever
        // painted. Worth failing loudly on.
        let root = page_boxes(
            "<body><div class=col><div class=a></div><div class=grow></div></div></body>",
            "html, body { height: 100%; margin: 0 } \
             .col { display: flex; flex-direction: column; height: 100% } \
             .a { height: 40px } .grow { flex-grow: 1 }",
            800.0,
            600.0,
        );
        fn check(node: &LayoutNode) {
            let r = node.rect;
            for v in [r.x, r.y, r.width, r.height] {
                assert!(v.is_finite() && v.abs() < 1.0e7, "absurd rect {r:?}");
            }
            for child in node.children.iter().chain(node.absolute_children.iter()) {
                check(child);
            }
        }
        check(&root);
    }
}

/// Compute table layout for a `display: table` or `display: inline-table` node.
/// Lays out rows and cells in a tabular grid structure.
fn compute_table_children(
    parent: &mut LayoutNode,
    parent_x: f32,
    parent_y: f32,
    available_width: f32,
    depth: usize,
    text_renderer: &mut crate::render::text::TextRenderer,
) {
    if depth > MAX_LAYOUT_DEPTH {
        return;
    }
    resolve_percentage_widths(parent, available_width);
    resolve_percentage_heights(parent, definite_content_height(parent));
    resolve_intrinsic_widths(parent, available_width, text_renderer);

    let pad_left = parent.padding[3];
    let pad_right = parent.padding[1];
    let pad_top = parent.padding[0];
    let pad_bottom = parent.padding[2];
    let border_left = parent.border[3];
    let border_right = parent.border[1];
    let border_top = parent.border[0];
    let border_bottom = parent.border[2];

    // Determine table width
    let table_width = if let Some(w) = parent.explicit_width {
        w.max(0.0)
    } else {
        (available_width - parent.margin[3] - parent.margin[1]).max(0.0)
    };

    let inner_table_width =
        (table_width - pad_left - pad_right - border_left - border_right).max(0.0);
    let start_x = parent_x + pad_left + border_left;
    let start_y = parent_y + pad_top + border_top;

    // Helper structure to track rows in the table
    // A row can be a direct child of parent or inside a row group (thead/tbody/tfoot)
    #[derive(Debug)]
    enum RowTarget {
        Direct(usize),         // index in parent.children
        Grouped(usize, usize), // (group_index in parent.children, row_index in group.children)
    }

    let mut row_targets: Vec<RowTarget> = Vec::new();

    // Group rows in order: thead -> tbody / direct -> tfoot
    // First pass: thead
    for (gi, child) in parent.children.iter().enumerate() {
        if child.display == DisplayType::TableHeaderGroup {
            for (ri, _) in child.children.iter().enumerate() {
                row_targets.push(RowTarget::Grouped(gi, ri));
            }
        }
    }

    // Second pass: tbody and direct rows (or other block/cell elements treated as rows)
    for (gi, child) in parent.children.iter().enumerate() {
        match child.display {
            DisplayType::TableRowGroup => {
                for (ri, _) in child.children.iter().enumerate() {
                    row_targets.push(RowTarget::Grouped(gi, ri));
                }
            }
            DisplayType::TableRow => {
                row_targets.push(RowTarget::Direct(gi));
            }
            DisplayType::TableHeaderGroup
            | DisplayType::TableFooterGroup
            | DisplayType::TableColumn
            | DisplayType::TableColumnGroup => {
                // Already handled or non-row
            }
            _ => {
                // Direct cell or block child treated as a row
                row_targets.push(RowTarget::Direct(gi));
            }
        }
    }

    // Third pass: tfoot
    for (gi, child) in parent.children.iter().enumerate() {
        if child.display == DisplayType::TableFooterGroup {
            for (ri, _) in child.children.iter().enumerate() {
                row_targets.push(RowTarget::Grouped(gi, ri));
            }
        }
    }

    if row_targets.is_empty() {
        parent.rect = Rect::new(
            parent_x,
            parent_y,
            table_width,
            pad_top + pad_bottom + border_top + border_bottom,
        );
        return;
    }

    // Determine number of columns
    let mut num_cols = 0;
    for target in &row_targets {
        let cell_count = match target {
            RowTarget::Direct(idx) => {
                let node = &parent.children[*idx];
                if node.display == DisplayType::TableRow {
                    node.children.len()
                } else {
                    1
                }
            }
            RowTarget::Grouped(gi, ri) => parent.children[*gi].children[*ri].children.len(),
        };
        num_cols = num_cols.max(cell_count);
    }

    if num_cols == 0 {
        parent.rect = Rect::new(
            parent_x,
            parent_y,
            table_width,
            pad_top + pad_bottom + border_top + border_bottom,
        );
        return;
    }

    // Calculate column widths
    // Step 1: Collect desired width for each column from cell explicit_width or content
    let mut col_explicit: Vec<Option<f32>> = vec![None; num_cols];
    let mut col_content_widths: Vec<f32> = vec![0.0; num_cols];

    for target in &row_targets {
        match target {
            RowTarget::Direct(idx) => {
                let node = &parent.children[*idx];
                if node.display == DisplayType::TableRow {
                    for (ci, cell) in node.children.iter().enumerate() {
                        if ci < num_cols {
                            if let Some(w) = cell.explicit_width {
                                col_explicit[ci] = Some(col_explicit[ci].unwrap_or(0.0).max(w));
                            }
                            let cw =
                                cell.padding[3] + cell.padding[1] + cell.border[3] + cell.border[1];
                            col_content_widths[ci] = col_content_widths[ci].max(cw);
                        }
                    }
                } else {
                    if let Some(w) = node.explicit_width {
                        col_explicit[0] = Some(col_explicit[0].unwrap_or(0.0).max(w));
                    }
                }
            }
            RowTarget::Grouped(gi, ri) => {
                let row = &parent.children[*gi].children[*ri];
                for (ci, cell) in row.children.iter().enumerate() {
                    if ci < num_cols {
                        if let Some(w) = cell.explicit_width {
                            col_explicit[ci] = Some(col_explicit[ci].unwrap_or(0.0).max(w));
                        }
                        let cw =
                            cell.padding[3] + cell.padding[1] + cell.border[3] + cell.border[1];
                        col_content_widths[ci] = col_content_widths[ci].max(cw);
                    }
                }
            }
        }
    }

    // Step 2: Distribute inner_table_width among columns
    let mut col_widths: Vec<f32> = vec![0.0; num_cols];
    let mut remaining_width = inner_table_width;
    let mut unconstrained_cols = 0;

    for c in 0..num_cols {
        if let Some(w) = col_explicit[c] {
            let cw = w.min(remaining_width);
            col_widths[c] = cw;
            remaining_width = (remaining_width - cw).max(0.0);
        } else {
            unconstrained_cols += 1;
        }
    }

    if unconstrained_cols > 0 {
        let per_col = remaining_width / unconstrained_cols as f32;
        for c in 0..num_cols {
            if col_explicit[c].is_none() {
                col_widths[c] = per_col;
            }
        }
    } else if num_cols > 0 && inner_table_width > 0.0 {
        let total_assigned: f32 = col_widths.iter().sum();
        if (total_assigned - inner_table_width).abs() > 0.1 && total_assigned > 0.0 {
            let scale = inner_table_width / total_assigned;
            for w in &mut col_widths {
                *w *= scale;
            }
        }
    }

    // Step 3: Layout rows and cells
    let mut current_y = start_y;

    for target in row_targets {
        let row_height: f32;

        match target {
            RowTarget::Direct(idx) => {
                let row_node = &mut parent.children[idx];
                if row_node.display == DisplayType::TableRow {
                    let mut max_cell_height: f32 = 0.0;
                    let mut current_x = start_x;

                    for (ci, cell) in row_node.children.iter_mut().enumerate() {
                        let c_width = if ci < num_cols { col_widths[ci] } else { 0.0 };
                        let c_x = current_x;
                        let c_y = current_y;

                        let cell_inner_w = (c_width
                            - cell.padding[3]
                            - cell.padding[1]
                            - cell.border[3]
                            - cell.border[1])
                            .max(0.0);
                        let cell_inner_x = c_x + cell.padding[3] + cell.border[3];
                        let cell_inner_y = c_y + cell.padding[0] + cell.border[0];

                        // Layout cell contents
                        compute_block_children(
                            cell,
                            cell_inner_x,
                            cell_inner_y,
                            cell_inner_w,
                            depth + 1,
                            text_renderer,
                            &mut FloatContext::new(),
                        );

                        let ch = cell.rect.height.max(
                            cell.padding[0] + cell.padding[2] + cell.border[0] + cell.border[2],
                        );
                        max_cell_height = max_cell_height.max(ch);
                        current_x += c_width;
                    }

                    row_height = max_cell_height.max(16.0); // minimum row height
                    row_node.rect = Rect::new(start_x, current_y, inner_table_width, row_height);

                    // Stretch all cells to row_height
                    let mut cur_cell_x = start_x;
                    for (ci, cell) in row_node.children.iter_mut().enumerate() {
                        let c_width = if ci < num_cols { col_widths[ci] } else { 0.0 };
                        cell.rect = Rect::new(cur_cell_x, current_y, c_width, row_height);
                        cur_cell_x += c_width;
                    }
                } else {
                    // Single block/cell node treated as row
                    let c_inner_w = (inner_table_width
                        - row_node.padding[3]
                        - row_node.padding[1]
                        - row_node.border[3]
                        - row_node.border[1])
                        .max(0.0);
                    compute_block_children(
                        row_node,
                        start_x,
                        current_y + row_node.padding[0] + row_node.border[0],
                        c_inner_w,
                        depth + 1,
                        text_renderer,
                        &mut FloatContext::new(),
                    );
                    row_height = row_node.rect.height.max(16.0);
                    row_node.rect = Rect::new(start_x, current_y, inner_table_width, row_height);
                }
            }
            RowTarget::Grouped(gi, ri) => {
                let group = &mut parent.children[gi];
                let row_node = &mut group.children[ri];

                let mut max_cell_height: f32 = 0.0;
                let mut current_x = start_x;

                for (ci, cell) in row_node.children.iter_mut().enumerate() {
                    let c_width = if ci < num_cols { col_widths[ci] } else { 0.0 };
                    let c_x = current_x;
                    let c_y = current_y;

                    let cell_inner_w = (c_width
                        - cell.padding[3]
                        - cell.padding[1]
                        - cell.border[3]
                        - cell.border[1])
                        .max(0.0);
                    let cell_inner_x = c_x + cell.padding[3] + cell.border[3];
                    let cell_inner_y = c_y + cell.padding[0] + cell.border[0];

                    compute_block_children(
                        cell,
                        cell_inner_x,
                        cell_inner_y,
                        cell_inner_w,
                        depth + 1,
                        text_renderer,
                        &mut FloatContext::new(),
                    );

                    let ch = cell
                        .rect
                        .height
                        .max(cell.padding[0] + cell.padding[2] + cell.border[0] + cell.border[2]);
                    max_cell_height = max_cell_height.max(ch);
                    current_x += c_width;
                }

                row_height = max_cell_height.max(16.0);
                row_node.rect = Rect::new(start_x, current_y, inner_table_width, row_height);

                let mut cur_cell_x = start_x;
                for (ci, cell) in row_node.children.iter_mut().enumerate() {
                    let c_width = if ci < num_cols { col_widths[ci] } else { 0.0 };
                    cell.rect = Rect::new(cur_cell_x, current_y, c_width, row_height);
                    cur_cell_x += c_width;
                }
            }
        }

        current_y += row_height;
    }

    // Update group bounds
    for child in &mut parent.children {
        if matches!(
            child.display,
            DisplayType::TableHeaderGroup
                | DisplayType::TableRowGroup
                | DisplayType::TableFooterGroup
        ) {
            if let (Some(first), Some(last)) = (child.children.first(), child.children.last()) {
                let gy = first.rect.y;
                let gh = last.rect.bottom() - gy;
                child.rect = Rect::new(start_x, gy, inner_table_width, gh);
            }
        }
    }

    let total_height = (current_y - start_y) + pad_top + pad_bottom + border_top + border_bottom;
    parent.rect = Rect::new(parent_x, parent_y, table_width, total_height);
    clamp_height(parent);
}
