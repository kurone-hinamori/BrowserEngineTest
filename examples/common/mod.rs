//! What the headless examples both need: get a page from somewhere, and say
//! what came out.
//!
//! Not an example itself — Cargo builds `examples/*.rs` and `examples/*/main.rs`,
//! and this is neither. The examples reach it with `#[path = "common/mod.rs"]`.

// Each example compiles its own copy and uses part of it, so whatever the
// other one needs looks unused here.
#![allow(dead_code)]

use futures::StreamExt;
use aruto::layout::{LayoutNode, Rect};
use aruto::page::{CachedImage, Page};

/// The window these examples pretend to be, unless told otherwise.
pub const DEFAULT_VIEWPORT: (u32, u32) = (1565, 1140);

/// Fetch and decode every picture a page asked for, the way the app does.
///
/// SVG is not an image format `image` knows, so anything it refuses is tried
/// again as markup — which is also how an inline `<svg>`, carried as a data
/// URI, gets rasterised.
pub async fn fetch_images(requests: Vec<(String, f32, f32)>) -> Vec<(String, CachedImage)> {
    futures::stream::iter(requests.into_iter().map(|(src, req_w, req_h)| async move {
        let bytes = aruto::network::fetch_image(&src).await.ok()?;
        if let Ok(img) = image::load_from_memory(&bytes) {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            return Some((src, rgba.into_raw(), w, h));
        }
        let svg = std::str::from_utf8(&bytes).ok()?;
        let (rgba, w, h) = aruto::render::render_svg_to_rgba(svg, req_w, req_h)?;
        Some((src, rgba, w, h))
    }))
    .buffer_unordered(8)
    .filter_map(|r| async move {
        r.map(|(src, rgba, width, height)| {
            (
                src,
                CachedImage {
                    rgba,
                    width,
                    height,
                },
            )
        })
    })
    .collect()
    .await
}

/// Build a page from a URL or from a fixture directory.
///
/// A `http://` or `https://` argument goes through the same fetch, policy and
/// stylesheet assembly the app uses, so what comes back is what the browser
/// would have had. Anything else is read as a directory holding `wiki.html`
/// and `wiki.css` — a page frozen on disk, which is the only way to tell
/// "my change did this" apart from "the site changed today".
///
/// With `with_images`, pictures are fetched and the page is laid out a second
/// time, because a box sized around an image it has not seen yet is the wrong
/// size.
pub async fn load(source: &str, width: f32, height: f32, with_images: bool) -> Page {
    let mut page = if source.starts_with("http://") || source.starts_with("https://") {
        load_url(source, width, height).await
    } else {
        load_fixture(source, width, height)
    };

    if with_images {
        let viewport = Rect::new(0.0, 0.0, width, height);
        let wanted = page.pending_image_requests(viewport);
        eprintln!("fetching {} images", wanted.len());
        let fetched = fetch_images(wanted).await;
        eprintln!("decoded {}", fetched.len());
        for (src, img) in fetched {
            page.image_cache.insert(src, img);
        }
        page.recompute_with_hover(&[]);
    }
    page
}

async fn load_url(url: &str, width: f32, height: f32) -> Page {
    let fetched = aruto::network::fetch(url)
        .await
        .unwrap_or_else(|e| panic!("fetching {url}: {e:?}"));
    let final_url = fetched.final_url.clone();
    eprintln!("{final_url} — {} bytes of HTML", fetched.content.len());

    let mut policies = fetched.csp.clone();
    policies.extend(aruto::network::security::meta_csp(&fetched.content));
    let csp = aruto::network::security::Csp::parse(&policies);

    // The sheets are kept apart as well as merged, so a `<link>` whose `media`
    // script rewrites can still be re-scoped — which is how the account bar on
    // google.com appears at all.
    let sources = aruto::network::fetch_style_sources(&final_url, &fetched.content, &csp)
        .await
        .unwrap_or_default();
    let css = aruto::network::merge_style_sources(&sources);
    eprintln!("{} sheets, {} bytes of CSS", sources.len(), css.len());

    // The document's URL goes into the constructor, not onto the page
    // afterwards: construction fires `DOMContentLoaded` and `load`, and the
    // handlers must see this document's URL and policy while they run.
    let mut page = Page::new_with_csp(&fetched.content, &css, &final_url, width, height, &csp);
    if !sources.is_empty() {
        page.set_style_sources(sources);
    }
    page
}

fn load_fixture(dir: &str, width: f32, height: f32) -> Page {
    let html = std::fs::read_to_string(format!("{dir}/wiki.html"))
        .unwrap_or_else(|e| panic!("reading {dir}/wiki.html: {e}"));
    let css = std::fs::read_to_string(format!("{dir}/wiki.css"))
        .unwrap_or_else(|e| panic!("reading {dir}/wiki.css: {e}"));
    // The app knows where the page came from, and a protocol-relative URL like
    // `//upload.wikimedia.org/...` cannot be resolved without it — so the URL
    // goes into the constructor, where the load events can see it too.
    //
    // It is a stand-in, not a claim about the fixture's origin: `wiki_fetch`
    // freezes any URL into the same wiki.html/wiki.css pair and records which
    // one only on screen, so a directory cannot say where its markup came
    // from. This is the URL `wiki_fetch` uses when none is given, which is
    // right for that default fixture and a stand-in for the rest. The engine
    // only needs *a* URL here — for resolving relative references and for the
    // load handlers — and nothing is ever fetched from this address. The
    // fixtures are static markup, so no construction-time XHR targets it;
    // were one ever to, it would be a request at this stand-in, not at a real
    // server.
    Page::new_with_csp(
        &html,
        &css,
        "https://ja.wikipedia.org/wiki/%E3%83%A1%E3%82%A4%E3%83%B3%E3%83%9A%E3%83%BC%E3%82%B8",
        width,
        height,
        &aruto::network::security::Csp::default(),
    )
}

/// How a box is named in a dump: `tag#id.class`, or `-` for one with no
/// element behind it (an anonymous box, or a text run).
pub fn describe(page: &Page, node: &LayoutNode) -> String {
    let Some(id) = node.dom_node_id else {
        return "-".into();
    };
    let nodes = page.arena.nodes.borrow();
    let Some(dom) = nodes.get(id as usize) else {
        return format!("?{id}");
    };
    let mut out = dom
        .tag_name()
        .map(|t| t.to_string())
        .unwrap_or_else(|| "#text".into());
    if let Some(dom_id) = dom.get_attr("id") {
        out.push('#');
        out.push_str(dom_id);
    }
    // Two classes is enough to recognise a box by; a page like google.com puts
    // half a dozen on everything and the dump stops being readable.
    if let Some(class) = dom.get_attr("class") {
        for name in class.split_whitespace().take(2) {
            out.push('.');
            out.push_str(name);
        }
    }
    out
}

/// One line per box: what it is, where it ended up, and what is in it.
pub fn dump_tree(page: &Page, max_depth: usize) -> String {
    let mut out = String::new();
    dump_node(page, &page.layout_root, 0, max_depth, &mut out);
    out
}

fn dump_node(page: &Page, node: &LayoutNode, depth: usize, max_depth: usize, out: &mut String) {
    if depth > max_depth {
        return;
    }
    let r = node.rect;
    let text: String = node
        .text
        .as_deref()
        .unwrap_or_default()
        .chars()
        .take(24)
        .collect();
    out.push_str(&format!(
        "{:indent$}{} [{:?}] x{:.0} y{:.0} {:.0}x{:.0} pos={:?} ovf={:?}",
        "",
        describe(page, node),
        node.display,
        r.x,
        r.y,
        r.width,
        r.height,
        node.position,
        node.overflow,
        indent = depth * 2
    ));
    // A flex box's two axes decide where everything under it goes, and a
    // container laid out along the wrong one looks like a hundred misplaced
    // boxes rather than one wrong property.
    if format!("{:?}", node.display).contains("Flex") {
        out.push_str(&format!(
            " dir={:?} wrap={:?}",
            node.flex_direction, node.flex_wrap
        ));
    }
    if let Some(src) = &node.image_src {
        let short: String = src.chars().take(40).collect();
        out.push_str(&format!(" img={short:?}"));
    }
    if !text.is_empty() {
        out.push_str(&format!(" txt={text:?}"));
    }
    out.push('\n');

    for child in &node.children {
        dump_node(page, child, depth + 1, max_depth, out);
    }
    for child in &node.absolute_children {
        out.push_str(&format!(
            "{:indent$}(out of flow)\n",
            "",
            indent = depth * 2 + 2
        ));
        dump_node(page, child, depth + 1, max_depth, out);
    }
}

/// Complain on stderr about any box whose rect is not a number a screen could
/// hold, and answer how many there were.
///
/// An infinity in a rect propagates in silence: every box after it is laid out
/// somewhere nothing is ever painted and no scroll can reach. google.com's
/// footer spent a while at `y = f32::MAX` for exactly that reason, and the
/// only symptom was a blank page.
pub fn warn_absurd_rects(page: &Page) -> usize {
    fn walk(page: &Page, node: &LayoutNode, count: &mut usize) {
        let r = node.rect;
        let bad = [r.x, r.y, r.width, r.height]
            .iter()
            .any(|v| !v.is_finite() || v.abs() > 1.0e7);
        if bad {
            *count += 1;
            if *count <= 10 {
                eprintln!(
                    "absurd rect on {}: x{} y{} {}x{}",
                    describe(page, node),
                    r.x,
                    r.y,
                    r.width,
                    r.height
                );
            }
        }
        for child in node.children.iter().chain(node.absolute_children.iter()) {
            walk(page, child, count);
        }
    }
    let mut count = 0;
    walk(page, &page.layout_root, &mut count);
    if count > 10 {
        eprintln!("... and {} more", count - 10);
    }
    count
}
