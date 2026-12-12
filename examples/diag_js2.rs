//! Reproduce the diag_pipeline crash minimally: parse a saved page, connect
//! the DOM-bound JS engine, and evaluate the page's first inline script.
//!
//! ```text
//! cargo run --example diag_js2 -- <page.html> <script-index>
//! ```

use std::rc::Rc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let html_path = args.first().cloned().unwrap_or_else(|| {
        eprintln!("usage: diag_js2 <page.html> [script-index] [stack-mib]");
        std::process::exit(2);
    });
    let want: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let stack_mib: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);

    if stack_mib > 0 {
        let mib = stack_mib;
        std::thread::Builder::new()
            .stack_size(mib * 1024 * 1024)
            .spawn(move || run(html_path, want))
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    run(html_path, want);
}

fn run(html_path: String, want: usize) {

    let html = std::fs::read_to_string(&html_path).expect("reading page.html");
    eprintln!("parsed {} bytes of HTML from disk", html.len());

    let arena = mistilteinn::html::parse_html(&html);
    eprintln!("{} arena nodes", arena.len());

    let scripts = arena.extract_scripts_with_nonce();
    eprintln!("{} inline script(s)", scripts.len());
    let (script, _nonce) = &scripts[want];
    eprintln!(
        "script {want} is {} bytes: {:?}",
        script.len(),
        &script[..script.len().min(120)]
    );

    let arena = Rc::new(arena);
    let mut js = mistilteinn::js::init_js_engine_with_arena(arena.clone());
    let _canvases: mistilteinn::js::canvas::SharedCanvases = Default::default();
    mistilteinn::js::canvas::set_active_canvases(Some(_canvases.clone()));
    mistilteinn::js::storage::set_active_storage(Some(
        mistilteinn::browser::storage::PageStorage::default(),
    ));

    eprintln!("evaluating script {want}...");
    mistilteinn::js::execute_script(&mut js, script);
    eprintln!("script {want} done");

    // And the rest, one at a time, so the first heavy script is named too.
    for (i, (script, _)) in scripts.iter().enumerate().skip(want + 1) {
        eprintln!("evaluating script {i} ({} bytes)...", script.len());
        mistilteinn::js::execute_script(&mut js, script);
    }
    eprintln!("all scripts done");
}