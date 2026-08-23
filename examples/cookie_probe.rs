//! Fetch a URL and print what the cookie jar holds afterwards.
//!
//! ```text
//! cargo run --release --example cookie_probe -- <url> [url ...]
//! ```
//!
//! Run it twice against the same site: the second run should start with the
//! cookies the first one was given, which is the whole point of writing them
//! down. The jar lives in the profile directory, so pointing `APPDATA` (or
//! `XDG_DATA_HOME` / `HOME`) at a scratch directory keeps a test run out of the
//! real browser's data.
//!
//! `--clear` empties the jar first, which is what the browser's own
//! `mistilteinn://cookies` page does.

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let urls: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    if urls.is_empty() {
        eprintln!("usage: cookie_probe <url> [url ...] [--clear]");
        std::process::exit(2);
    }

    let jar = mistilteinn::network::cookie_jar();
    if args.iter().any(|a| a == "--clear") {
        jar.clear();
        println!("cleared the jar");
    }

    let report = |when: &str| {
        let sites = jar.sites();
        let total: usize = sites.iter().map(|(_, n)| n).sum();
        println!("\n{when}: {total} cookies across {} sites", sites.len());
        for (host, count) in sites {
            println!("  {host}: {count}");
        }
    };

    report("before");

    for url in urls {
        match mistilteinn::network::fetch(url).await {
            Ok(response) => println!(
                "\nfetched {} — {} bytes",
                response.final_url,
                response.content.len()
            ),
            Err(e) => println!("\n{url} failed: {e}"),
        }
    }

    report("after");
    mistilteinn::network::save_cookies();
    println!("\nsaved");
}
