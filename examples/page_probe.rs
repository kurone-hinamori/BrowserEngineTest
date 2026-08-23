//! Print the layout tree a page comes out as, with no window and no GPU.
//!
//! ```text
//! cargo run --release --example page_probe -- <url|fixture-dir> [depth] [w] [h] [--no-images]
//! ```
//!
//! A screenshot says a box is missing; this says where it went. Every bug in
//! the Google work so far was found by reading one of these — a footer at
//! `y = f32::MAX`, an input at `x0 y0 160x0`, an account bar 56px wide in a
//! 1565px row — and none of them were visible on screen, because a box in the
//! wrong place looks exactly like a box that is not there.
//!
//! Progress goes to stderr and the tree to stdout, so the tree can be piped or
//! diffed against a previous run without the noise.

use mistilteinn::layout::PaintItem;

#[path = "common/mod.rs"]
mod common;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let with_images = !args.iter().any(|a| a == "--no-images");
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    let Some(source) = positional.first() else {
        eprintln!(
            "usage: page_probe <url|fixture-dir> [depth] [w] [h] [--no-images]\n\
             \n\
             A url is fetched the way the app fetches it. Anything else is read\n\
             as a directory holding wiki.html and wiki.css."
        );
        std::process::exit(2);
    };
    let num = |i: usize, fallback: usize| -> usize {
        positional
            .get(i)
            .and_then(|a| a.parse().ok())
            .unwrap_or(fallback)
    };
    let depth = num(1, 8);
    let (dw, dh) = common::DEFAULT_VIEWPORT;
    let (w, h) = (num(2, dw as usize) as f32, num(3, dh as usize) as f32);

    let page = common::load(source, w, h, with_images).await;

    eprintln!("title = {:?}", page.title);
    eprintln!("dom nodes = {}", page.arena.nodes.borrow().len());

    print!("{}", common::dump_tree(&page, depth));

    let (cx, cy) = mistilteinn::layout::content_extent(&page.layout_root);
    let display_list =
        mistilteinn::layout::build_display_list_with_scroll(&page.layout_root, (0.0, 0.0), (w, h));
    let (mut text, mut images, mut decorations) = (0, 0, 0);
    for entry in &display_list {
        match entry.item {
            PaintItem::Text(_) => text += 1,
            PaintItem::Image(_) => images += 1,
            PaintItem::Decoration(_) => decorations += 1,
        }
    }

    eprintln!("content extent = {cx:.0}x{cy:.0}");
    eprintln!(
        "paint items = {} (text {text}, image {images}, decoration {decorations})",
        display_list.len()
    );

    // A page that lays out but paints nothing is the shape of "fetched fine,
    // rendered nothing" — worth saying out loud rather than leaving to be
    // noticed as a white window.
    if display_list.is_empty() {
        eprintln!("WARNING: nothing to paint. The page laid out but has no visible content.");
    }
    let absurd = common::warn_absurd_rects(&page);
    if absurd > 0 {
        eprintln!("WARNING: {absurd} box(es) with a non-finite or absurd rect");
        std::process::exit(1);
    }
}
