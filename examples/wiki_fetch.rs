//! Fetch a benchmark page once and keep it, so the measurements that follow
//! are made against the same bytes every time.
//!
//! ```text
//! cargo run --release --example wiki_fetch -- <dir> [url]
//! ```
//!
//! Without a URL it freezes the Japanese Wikipedia front page, which is the
//! long-standing benchmark. With one it freezes anything else — a search
//! results page, a cart — into the same `wiki.html` / `wiki.css` pair that
//! `page_probe`, `render_png` and `form_probe` read a fixture directory as.
//!
//! It goes through the browser's own fetch rather than a client of its own, so
//! what lands on disk is what the engine would have been handed: the same
//! user agent, the same cookies, and every `<link>` and `@import` followed.
//! A site that answers a stranger differently — and a large one always does —
//! would otherwise be frozen in a shape the browser never sees.
#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let dir = std::env::args().nth(1).expect("output dir");
    let url = std::env::args().nth(2).unwrap_or_else(|| {
        "https://ja.wikipedia.org/wiki/%E3%83%A1%E3%82%A4%E3%83%B3%E3%83%9A%E3%83%BC%E3%82%B8"
            .to_string()
    });

    let fetched = mistilteinn::network::fetch(&url)
        .await
        .unwrap_or_else(|e| panic!("fetching {url}: {e}"));
    let mut policies = fetched.csp.clone();
    policies.extend(mistilteinn::network::security::meta_csp(&fetched.content));
    let csp = mistilteinn::network::security::Csp::parse(&policies);

    let sources =
        mistilteinn::network::fetch_style_sources(&fetched.final_url, &fetched.content, &csp)
            .await
            .unwrap_or_default();
    let css = mistilteinn::network::merge_style_sources(&sources);

    std::fs::write(format!("{dir}/wiki.html"), &fetched.content).unwrap();
    std::fs::write(format!("{dir}/wiki.css"), &css).unwrap();
    println!(
        "{}\nhtml {} bytes, css {} bytes from {} sheets",
        fetched.final_url,
        fetched.content.len(),
        css.len(),
        sources.len()
    );
}
