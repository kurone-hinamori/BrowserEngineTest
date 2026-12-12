// ページのインラインスクリプト評価（boa）は再帰が深く、デバッグビルドの
// スタックフレームが大きいため、 amazon.co.jp のような大きなページでは
// Windows メインスレッドの既定スタック（1MB）で stack overflow する。
// リンク時にメインスレッドのスタック予約を 64MB に増やす。
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") && target.contains("msvc") {
        println!("cargo:rustc-link-arg=/STACK:67108864");
    }
}
