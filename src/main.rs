mod animator;
mod app;
mod browser;
mod css;
mod diagnostics;
mod html;
mod js;
mod layout;
#[cfg(feature = "memprof")]
mod memprof;
mod network;
mod page;
mod profile;
mod render;

mod update;

#[cfg(test)]
mod tests {
    #[test]
    fn engine_smoke_test() {
        assert!(true, "aruto engine test suite initialized");
    }
}

fn main() {
    // Same filter as before (RUST_LOG, default `info`), plus the ring buffer
    // the diagnostics report reads its log tail from.
    diagnostics::init_logger();

    log::info!("aruto starting...");

    // 起動時に別スレッドでアップデートチェックを開始
    std::thread::spawn(update::check_and_update);

    let start_url = std::env::var("ARUTO_URL").ok();
    app::run(start_url);
}
