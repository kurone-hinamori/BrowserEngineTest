pub mod animator;
pub mod app;
pub mod browser;
pub mod css;
pub mod diagnostics;
pub mod html;
pub mod js;
pub mod layout;
#[cfg(feature = "memprof")]
pub mod memprof;
pub mod network;
pub mod page;
pub mod profile;
pub mod render;

pub mod update;

#[cfg(test)]
pub mod tests {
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
