//! List what a page actually paints, and where.
//!
//! ```text
//! cargo run --release --example paint_probe -- <url|fixture-dir> [kind] [limit] [w] [h]
//! ```
//!
//! `page_probe` says where the boxes are; this says where the paint lands. The
//! two are not the same thing, and when they disagree — a picture drawn above
//! the box that holds it, text left behind by a box that moved — the display
//! list is the only place that shows it.
//!
//! `kind` is `image`, `text` or `decoration`.
use mistilteinn::layout::PaintItem;

#[path = "common/mod.rs"]
mod common;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(source) = args.first() else {
        eprintln!("usage: paint_probe <url|fixture-dir> [kind] [limit] [w] [h]");
        std::process::exit(2);
    };
    let kind = args.get(1).cloned().unwrap_or_else(|| "image".to_string());
    let limit: usize = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(20);
    let num = |i: usize, fallback: u32| -> f32 {
        args.get(i).and_then(|a| a.parse().ok()).unwrap_or(fallback) as f32
    };
    let (dw, dh) = common::DEFAULT_VIEWPORT;
    let (w, h) = (num(3, dw), num(4, dh));

    let page = common::load(source, w, h, kind == "image").await;
    let display_list = mistilteinn::layout::build_display_list_with_scroll(
        &page.layout_root,
        (0.0, 0.0),
        (w, h * 100.0),
    );

    let mut shown = 0;
    for entry in &display_list {
        let described = match &entry.item {
            PaintItem::Image(image) if kind == "image" => format!("{:?}", image),
            PaintItem::Text(text) if kind == "text" => format!("{:?}", text),
            PaintItem::Decoration(d) if kind == "decoration" => format!("{:?}", d),
            _ => continue,
        };
        let brief: String = described.chars().take(220).collect();
        println!("{brief}");
        shown += 1;
        if shown >= limit {
            break;
        }
    }
    eprintln!("{shown} of {} paint items", display_list.len());
}
