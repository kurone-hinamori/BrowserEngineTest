//! Paint a page into a PNG, with no window and no GPU.
//!
//! ```text
//! cargo run --release --example render_png -- <url|fixture-dir> out.png [w] [h] [--no-images]
//! ```
//!
//! The same display list the app paints, composited by the same painter, so a
//! difference here is a difference on screen. Pictures are fetched the way the
//! app fetches them, because a render without them cannot answer "is this
//! image missing?" — which is the question a screenshot beside Chrome most
//! often raises. `--no-images` skips the network for a quick layout check.
//!
//! A url is fetched live; a directory is read from disk (`wiki.html` +
//! `wiki.css`). Prefer the directory when comparing two builds — a live page
//! changes under you, and then "my change did this" and "the site changed
//! today" look the same.

use mistilteinn::page::CachedImage;

#[path = "common/mod.rs"]
mod common;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let with_images = !args.iter().any(|a| a == "--no-images");
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    let Some(source) = positional.first() else {
        eprintln!("usage: render_png <url|fixture-dir> [out.png] [w] [h] [--no-images]");
        std::process::exit(2);
    };
    let out = positional
        .get(1)
        .map(|s| s.to_string())
        .unwrap_or_else(|| "render.png".into());
    let (dw, dh) = common::DEFAULT_VIEWPORT;
    let w: u32 = positional.get(2).and_then(|a| a.parse().ok()).unwrap_or(dw);
    let h: u32 = positional.get(3).and_then(|a| a.parse().ok()).unwrap_or(dh);

    let page = common::load(source, w as f32, h as f32, with_images).await;

    let display_list = mistilteinn::layout::build_display_list_with_scroll(
        &page.layout_root,
        (0.0, 0.0),
        (w as f32, h as f32),
    );

    // White page under everything, as a browser paints its canvas.
    let mut buffer = vec![255u8; (w * h * 4) as usize];
    let base = page.base_url();
    let lookup = |src: &str| -> Option<&CachedImage> {
        let resolved = if base.is_empty() {
            src.to_string()
        } else {
            mistilteinn::network::resolve_url(&base, src)
        };
        page.image_cache
            .get(&resolved)
            .or_else(|| page.image_cache.get(src))
    };
    mistilteinn::render::painter::paint_page(&display_list, &lookup, &mut buffer, w, h, (0.0, 0.0));

    image::save_buffer(&out, &buffer, w, h, image::ColorType::Rgba8).unwrap();
    println!("wrote {out} ({w}x{h}), {} paint items", display_list.len());

    let absurd = common::warn_absurd_rects(&page);
    if absurd > 0 {
        eprintln!("WARNING: {absurd} box(es) with a non-finite or absurd rect");
    }
}
