//! Print the forms a page carries, and optionally send one.
//!
//! ```text
//! cargo run --release --example form_probe -- <url|fixture-dir> [--submit N] [--set name=value ...] [--show]
//! ```
//!
//! Reading comes first: which forms a page has, where each one goes, what it
//! would send, and which fields the server already filled in. That is how you
//! find out whether a site's sign-in, cart or checkout is still a plain form
//! that a browser without JavaScript can drive at all.
//!
//! `--submit N` then actually sends form N and reports what came back — the
//! status, the size, and the URL it ended up at. `--set name=value` fills a
//! field first, so the probe can be pointed at a search box without pretending
//! to be a person signing in.
//!
//! Nothing here types a password or confirms an order. Those are the user's to
//! do in their own browser.

use mistilteinn::html::form::{FormMethod, build_submission, form_data};
use mistilteinn::html::{DomArena, DomHandle, NodeId};

#[path = "common/mod.rs"]
mod common;

/// Every `<form>` in the document, in document order.
fn forms_of(arena: &DomArena) -> Vec<u32> {
    (0..arena.len() as u32)
        .filter(|&id| {
            arena
                .get(DomHandle(NodeId::from_raw(id)))
                .and_then(|n| n.tag_name().map(|t| t.to_string()))
                .as_deref()
                == Some("form")
        })
        .collect()
}

/// A form's own attributes, as one line.
fn describe_form(arena: &DomArena, form_id: u32) -> String {
    let attr = |name: &str| arena.get_attribute(form_id, name).unwrap_or_default();
    let mut out = format!("method={:?} action={:?}", attr("method"), attr("action"));
    for name in ["id", "name", "enctype"] {
        let value = attr(name);
        if !value.is_empty() {
            out.push_str(&format!(" {name}={value:?}"));
        }
    }
    out
}

/// Shorten a value so a page's CSRF tokens do not fill the terminal.
fn brief(value: &str) -> String {
    let trimmed: String = value.chars().take(48).collect();
    if trimmed.chars().count() < value.chars().count() {
        format!("{trimmed}… ({} chars)", value.chars().count())
    } else {
        trimmed
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag_value = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let Some(url) = args.first().filter(|a| !a.starts_with("--")) else {
        eprintln!(
            "usage: form_probe <url|fixture-dir> [--submit N] [--set name=value ...] [--show]\n\
             \n\
             Reads the page's forms. With --submit it sends one and reports\n\
             what came back. A fixture directory holds wiki.html and wiki.css,\n\
             as page_probe's does."
        );
        std::process::exit(2);
    };

    let (w, h) = common::DEFAULT_VIEWPORT;
    let page = common::load(url, w as f32, h as f32, false).await;
    let arena = &page.arena;

    // Fill anything the caller asked for, the way typing into the box does.
    let mut set_index = 0;
    while let Some(pos) = args
        .iter()
        .skip(set_index)
        .position(|a| a == "--set")
        .map(|p| p + set_index)
    {
        set_index = pos + 1;
        let Some((name, value)) = args.get(pos + 1).and_then(|a| a.split_once('=')) else {
            continue;
        };
        let target = (0..arena.len() as u32).find(|&id| {
            arena.get_attribute(id, "name").as_deref() == Some(name)
                || arena.get_attribute(id, "id").as_deref() == Some(name)
        });
        match target {
            Some(id) => {
                arena.set_attribute(id, "value", value);
                eprintln!("set {name} = {value:?}");
            }
            None => eprintln!("no field named {name:?}"),
        }
    }

    let forms = forms_of(arena);
    println!("{} forms in {}", forms.len(), page.page_url);

    for (index, &form_id) in forms.iter().enumerate() {
        let submission = build_submission(arena, form_id, None, &page.base_url(), &page.page_url);
        println!("\n[{index}] {}", describe_form(arena, form_id));
        if let Some(ref submission) = submission {
            println!("     -> {:?} {}", submission.method, brief(&submission.url));
        }
        let fields = form_data(arena, form_id, None);
        println!("     {} fields:", fields.len());
        for (name, value) in &fields {
            let filled = if value.is_empty() { " (empty)" } else { "" };
            println!("       {name} = {}{filled}", brief(value));
        }
    }

    let Some(index) = flag_value("--submit").and_then(|n| n.parse::<usize>().ok()) else {
        return;
    };
    let Some(&form_id) = forms.get(index) else {
        eprintln!("no form [{index}]");
        std::process::exit(2);
    };
    let Some(submission) = build_submission(arena, form_id, None, &page.base_url(), &page.page_url)
    else {
        eprintln!("form [{index}] could not be resolved into a request");
        std::process::exit(2);
    };

    println!(
        "\nsubmitting [{index}]: {:?} {}",
        submission.method, submission.url
    );
    let result = match submission.method {
        FormMethod::Get => mistilteinn::network::fetch(&submission.url).await,
        FormMethod::Post => {
            println!("body: {} bytes", submission.body.len());
            mistilteinn::network::post_form(&submission.url, &submission.body, &page.page_url).await
        }
    };

    match result {
        Ok(response) => {
            println!(
                "ok: {} bytes, {} — landed at {}",
                response.content.len(),
                response.encoding,
                response.final_url
            );
            let title = mistilteinn::html::parse_html(&response.content)
                .extract_title()
                .unwrap_or_default();
            println!("title: {title:?}");
            if args.iter().any(|a| a == "--show") {
                let head: String = response.content.chars().take(600).collect();
                println!("--- body ---\n{head}");
            }
        }
        Err(e) => println!("failed: {e}"),
    }
}
