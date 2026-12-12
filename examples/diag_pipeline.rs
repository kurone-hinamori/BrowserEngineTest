//! Run the page pipeline stage by stage, saying which stage comes next, so a
//! crash (like a stack overflow on a deep page) can be pinned to one stage.
//!
//! ```text
//! cargo run --example diag_pipeline -- <url> [save-dir]
//! ```
//!
//! `save-dir` optionally stores the fetched HTML and merged CSS there as
//! `page.html` / `page.css`, so later runs can work from the same bytes.

use std::rc::Rc;

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,mistilteinn=info"),
    )
    .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(url) = args.first() else {
        eprintln!("usage: diag_pipeline <url> [save-dir]");
        std::process::exit(2);
    };
    let save_dir = args.get(1);

    eprintln!("== stage 0: fetch");
    let fetched = mistilteinn::network::fetch(url)
        .await
        .unwrap_or_else(|e| panic!("fetching {url}: {e:?}"));
    let final_url = fetched.final_url.clone();
    let html = fetched.content;
    eprintln!("   {} bytes of HTML from {final_url}", html.len());

    let mut policies = fetched.csp.clone();
    policies.extend(mistilteinn::network::security::meta_csp(&html));
    let csp = mistilteinn::network::security::Csp::parse(&policies);
    let sources = mistilteinn::network::fetch_style_sources(&final_url, &html, &csp)
        .await
        .unwrap_or_default();
    let css = mistilteinn::network::merge_style_sources(&sources);
    eprintln!(
        "   {} sheets, {} bytes of CSS",
        sources.len(),
        css.len()
    );

    if let Some(dir) = save_dir {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(format!("{dir}/page.html"), &html).unwrap();
        std::fs::write(format!("{dir}/page.css"), &css).unwrap();
        eprintln!("   saved to {dir}");
    }

    let (w, h) = (1565.0f32, 1140.0f32);

    eprintln!("== stage 1: parse HTML");
    let arena = mistilteinn::html::parse_html(&html);
    eprintln!("   {} arena nodes", arena.len());
    let max_depth = max_dom_depth(&arena);
    eprintln!("   max DOM nesting depth = {max_depth}");

    let title = arena.extract_title().unwrap_or_default();
    eprintln!("   title = {title:?}");

    eprintln!("== stage 1.5: inline scripts");
    let scripts = arena.extract_scripts_with_nonce();
    eprintln!("   {} inline script(s)", scripts.len());
    let arena = Rc::new(arena);
    let mut js = mistilteinn::js::init_js_engine_with_arena(arena.clone());
    let _canvases: mistilteinn::js::canvas::SharedCanvases = Default::default();
    mistilteinn::js::canvas::set_active_canvases(Some(_canvases.clone()));
    mistilteinn::js::storage::set_active_storage(Some(
        mistilteinn::browser::storage::PageStorage::default(),
    ));
    for (i, (script, _nonce)) in scripts.iter().enumerate() {
        if i % 25 == 0 {
            eprintln!("   script {}/{} ({} bytes)", i, scripts.len(), script.len());
        }
        mistilteinn::js::execute_script(&mut js, script);
    }
    eprintln!("   all scripts done");

    eprintln!("== stage 2: parse CSS");
    let author = mistilteinn::css::parser::parse_stylesheet(&css);
    eprintln!(
        "   {} rules, {} media rules",
        author.rules.len(),
        author.media_rules.len()
    );
    let ua = mistilteinn::css::user_agent_stylesheet();
    let stylesheet = mistilteinn::css::merge_stylesheets_with_author(&ua, &author);

    eprintln!("== stage 3: compute styles");
    let mut styles = mistilteinn::css::compute_styles_for_tree(&arena, &stylesheet, (w, h));
    eprintln!("   {} element styles", styles.len());

    eprintln!("== stage 3.5: animations");
    let mut animator = mistilteinn::animator::Animator::new();
    animator.apply(
        &mut styles,
        &stylesheet.keyframes,
        mistilteinn::css::LengthContext {
            viewport_width: w,
            viewport_height: h,
            ..Default::default()
        },
    );

    eprintln!("== stage 4: build layout tree");
    let mut layout_root = mistilteinn::layout::build_layout_tree(
        0,
        &styles,
        |id: u32| arena.get(mistilteinn::html::DomHandle(mistilteinn::html::NodeId::from_raw(id))),
        w,
    );
    eprintln!("   layout root has {} children", layout_root.children.len());

    eprintln!("== stage 4.5: extract absolute children");
    mistilteinn::layout::extract_absolute_children(&mut layout_root);

    eprintln!("== stage 4.6: resolve root percentage heights");
    mistilteinn::layout::resolve_root_percentage_heights(&mut layout_root, h);

    eprintln!("== stage 5: compute layout");
    let mut text_renderer = mistilteinn::render::text::TextRenderer::new();
    mistilteinn::layout::compute_layout(&mut layout_root, w, &mut text_renderer);
    eprintln!("   layout computed");

    eprintln!("== stage 6: relative positioning");
    mistilteinn::layout::apply_relative_positioning(&mut layout_root);

    eprintln!("== stage 6.5: list markers + inline fragments");
    mistilteinn::layout::place_list_markers(&mut layout_root);
    mistilteinn::layout::place_inline_fragments(&mut layout_root);

    eprintln!("== stage 7: absolute positions");
    let containing_block = mistilteinn::layout::Rect::new(
        layout_root.padding[3] + layout_root.border[3],
        layout_root.padding[0] + layout_root.border[0],
        (layout_root.rect.width - layout_root.padding[1] - layout_root.padding[3]
            - layout_root.border[1] - layout_root.border[3])
            .max(0.0),
        (layout_root.rect.height - layout_root.padding[0] - layout_root.padding[2]
            - layout_root.border[0] - layout_root.border[2])
            .max(0.0),
    );
    let viewport = mistilteinn::layout::Rect::new(0.0, 0.0, w, h);
    mistilteinn::layout::compute_absolute_positions(
        &mut layout_root,
        containing_block,
        viewport,
        &mut text_renderer,
    );
    eprintln!("== pipeline complete");
}

/// The deepest an element sits, counted over the arena's child links.
/// Iterative: the question is about depth, so asking it recursively would
/// overflow on the very pages it is meant to measure.
fn max_dom_depth(arena: &mistilteinn::html::DomArena) -> usize {
    let nodes = arena.nodes.borrow();
    let mut depth_of = vec![0usize; nodes.len()];
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    let mut max = 0;
    while let Some((id, d)) = stack.pop() {
        depth_of[id] = d;
        if d > max {
            max = d;
        }
        if let Some(node) = nodes.get(id) {
            for child in node.children() {
                stack.push((child.index(), d + 1));
            }
        }
    }
    max
}
