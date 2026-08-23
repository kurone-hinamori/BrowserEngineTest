//! Fetch a page's stylesheets the way the browser does, and search them.
//!
//! ```text
//! cargo run --release --example css_grep -- <url> <pattern> [context-chars]
//! ```
//!
//! A layout bug usually comes down to one declaration that did or did not
//! arrive. This says what the cascade was actually handed, after every `<link>`
//! and `@import` has been followed and the media queries have been scoped —
//! which is not the same as what the site's source shows.
#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(url), Some(pattern)) = (args.first(), args.get(1)) else {
        eprintln!("usage: css_grep <url> <pattern> [context-chars]");
        std::process::exit(2);
    };
    let context: usize = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(160);

    let fetched = mistilteinn::network::fetch(url).await.expect("fetch");
    let csp = mistilteinn::network::security::Csp::parse(&fetched.csp);
    let sources =
        mistilteinn::network::fetch_style_sources(&fetched.final_url, &fetched.content, &csp)
            .await
            .unwrap_or_default();
    let css = mistilteinn::network::merge_style_sources(&sources);
    eprintln!("{} sheets, {} bytes of CSS", sources.len(), css.len());

    let mut found = 0;
    let mut from = 0;
    while let Some(offset) = css[from..].find(pattern.as_str()) {
        let at = from + offset;
        let start = css[..at]
            .char_indices()
            .rev()
            .nth(context)
            .map_or(0, |(i, _)| i);
        let end = css[at..]
            .char_indices()
            .nth(context)
            .map_or(css.len(), |(i, _)| at + i);
        println!("--- @{at}\n{}\n", &css[start..end]);
        from = at + pattern.len();
        found += 1;
        if found >= 40 {
            println!("(stopping after 40)");
            break;
        }
    }
    eprintln!("{found} matches");
}
