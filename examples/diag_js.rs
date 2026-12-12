//! Minimal check: does evaluating one trivial script overflow the stack on
//! the main thread, and does a spawned thread with a bigger stack survive it?

fn eval_one() {
    let mut ctx = mistilteinn::js::init_js_engine();
    mistilteinn::js::execute_script(&mut ctx, "var aPageStart = (new Date()).getTime();");
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "main".into());
    match mode.as_str() {
        "main" => {
            println!("evaluating on the main thread...");
            eval_one();
            println!("ok on main thread");
        }
        "thread" => {
            let size: usize = std::env::args()
                .nth(2)
                .and_then(|s| s.parse().ok())
                .unwrap_or(32 * 1024 * 1024);
            println!("evaluating on a spawned thread with {size} bytes of stack...");
            std::thread::Builder::new()
                .stack_size(size)
                .spawn(move || {
                    eval_one();
                    println!("ok on spawned thread ({size} bytes)");
                })
                .unwrap()
                .join()
                .unwrap();
        }
        other => {
            eprintln!("unknown mode {other}");
            std::process::exit(2);
        }
    }
}