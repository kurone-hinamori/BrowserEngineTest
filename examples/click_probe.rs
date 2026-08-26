//! Say what a click at a point would actually do.
//!
//! ```text
//! cargo run --release --example click_probe -- <url|fixture-dir> <x> <y> [w] [h]
//! cargo run --release --example click_probe -- <url|fixture-dir> --id <element-id> [w] [h]
//! ```
//!
//! "Clicking it does nothing" is the hardest report to act on, because every
//! step is invisible: what the hit test landed on, whether the page's own
//! script ran and called `preventDefault`, and which of the link, the control
//! or the form the browser would then have followed. This prints all three.

use mistilteinn::html::{DomHandle, NodeId};

#[path = "common/mod.rs"]
mod common;

/// How an element reads in the output: `tag#id.class`.
fn describe(page: &mistilteinn::page::Page, id: u32) -> String {
    let Some(node) = page.arena.get(DomHandle(NodeId::from_raw(id))) else {
        return format!("?{id}");
    };
    let mut out = node
        .tag_name()
        .map(|t| t.to_string())
        .unwrap_or_else(|| "#text".into());
    if let Some(value) = node.get_attr("id") {
        out.push_str(&format!("#{value}"));
    }
    if let Some(value) = node.get_attr("class") {
        for class in value.split_whitespace().take(2) {
            out.push_str(&format!(".{class}"));
        }
    }
    if let Some(value) = node.get_attr("type") {
        out.push_str(&format!(" type={value}"));
    }
    out
}

/// The box that carries this dom id, if the page laid one out.
fn rect_of(node: &mistilteinn::layout::LayoutNode, want: u32) -> Option<mistilteinn::layout::Rect> {
    if node.dom_node_id == Some(want) && node.rect.width > 0.0 && node.rect.height > 0.0 {
        return Some(node.rect);
    }
    node.children
        .iter()
        .chain(node.absolute_children.iter())
        .find_map(|child| rect_of(child, want))
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(source) = args.first() else {
        eprintln!("usage: click_probe <url|fixture-dir> <x> <y> [w] [h]");
        eprintln!("       click_probe <url|fixture-dir> --id <element-id> [w] [h]");
        std::process::exit(2);
    };

    let by_id = args.iter().position(|a| a == "--id");
    let numbers: Vec<f32> = args
        .iter()
        .skip(1)
        .filter_map(|a| a.parse::<f32>().ok())
        .collect();
    let (w, h) = match (by_id, numbers.len()) {
        (Some(_), n) if n >= 2 => (numbers[0], numbers[1]),
        (None, n) if n >= 4 => (numbers[2], numbers[3]),
        _ => {
            let (dw, dh) = common::DEFAULT_VIEWPORT;
            (dw as f32, dh as f32)
        }
    };

    let mut page = common::load(source, w, h, false).await;

    // Typing first, because that is the order a person does it in: a field is
    // filled and only then is the button pressed, and a relayout happens in
    // between.
    for (index, arg) in args.iter().enumerate() {
        if arg != "--type" {
            continue;
        }
        let Some((field, value)) = args.get(index + 1).and_then(|a| a.split_once('=')) else {
            continue;
        };
        let Some(dom_id) = page.arena.find_by_id(field).or_else(|| {
            (0..page.arena.len() as u32)
                .find(|&id| page.arena.get_attribute(id, "name").as_deref() == Some(field))
        }) else {
            eprintln!("no field named {field:?}");
            continue;
        };
        let before = rect_of(&page.layout_root, dom_id);
        page.set_input_value_and_recompute(dom_id, value);
        let after = rect_of(&page.layout_root, dom_id);
        println!(
            "typed {value:?} into {}\n  box before: {:?}\n  box after:  {:?}",
            describe(&page, dom_id),
            before.map(|r| (r.x, r.y, r.width, r.height)),
            after.map(|r| (r.x, r.y, r.width, r.height))
        );
    }

    let (x, y) = match by_id {
        Some(index) => {
            let wanted = args.get(index + 1).expect("--id needs an element id");
            let dom_id = page
                .arena
                .find_by_id(wanted)
                .unwrap_or_else(|| panic!("no element with id {wanted:?}"));
            let rect = rect_of(&page.layout_root, dom_id)
                .unwrap_or_else(|| panic!("{wanted:?} was never laid out with a size"));
            println!(
                "{wanted:?} is {} at x{:.0} y{:.0} {:.0}x{:.0}",
                describe(&page, dom_id),
                rect.x,
                rect.y,
                rect.width,
                rect.height
            );
            (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0)
        }
        None => {
            if numbers.len() < 2 {
                eprintln!("give an x and a y, or --id");
                std::process::exit(2);
            }
            (numbers[0], numbers[1])
        }
    };

    println!("\nclicking at ({x:.0}, {y:.0})");
    let path = mistilteinn::layout::hit_test_dom_path(&page.layout_root, x, y);
    if path.is_empty() {
        println!("the hit test landed on nothing at all");
        return;
    }
    println!("hit test, outermost first:");
    for &id in &path {
        println!("  {}", describe(&page, id));
    }

    // The page's own scripts see the click first, exactly as in the browser.
    let outcome = page.dispatch_event_along(&path, "click");
    println!(
        "\n{} click handler(s) ran; default_prevented = {}",
        outcome.fired, outcome.default_prevented
    );

    let innermost = *path.last().expect("a non-empty path");
    let submitter = path
        .iter()
        .rev()
        .find(|&&id| mistilteinn::html::form::is_submit_control(&page.arena, id));
    match submitter {
        Some(&id) => {
            println!("submit control on the path: {}", describe(&page, id));
            match mistilteinn::html::form::enclosing_form(&page.arena, id) {
                Some(form) => {
                    let submission = mistilteinn::html::form::build_submission(
                        &page.arena,
                        form,
                        Some(id),
                        &page.base_url(),
                        &page.page_url,
                    );
                    match submission {
                        Some(s) => println!(
                            "would send {:?} {} ({} bytes of body)",
                            s.method,
                            s.url,
                            s.body.len()
                        ),
                        None => println!("the form could not be resolved into a request"),
                    }
                }
                None => println!("the submit control belongs to no form"),
            }
        }
        None => println!(
            "no submit control on the path — the innermost box is {}",
            describe(&page, innermost)
        ),
    }

    if outcome.default_prevented {
        println!(
            "\nNOTE: a handler called preventDefault, so the browser does nothing \\
             with this click."
        );
    }
}
