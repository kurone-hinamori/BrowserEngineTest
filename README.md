# BrowserEngineTest

HTML パーサー、CSS、レイアウト、描画までを Rust で自作した実験的なブラウザエンジンです。
WebView は使っていません。

元は「Mistilteinn」(v0.1〜v0.3.0) として開発していました。2026年12月に Mistilteinn が
Chromium ベースのブラウザへ方針転換したため、独自エンジンの成果をこのリポジトリに保存しています。
そのため、クレート名や実行ファイル名は `mistilteinn` のままです。

- 保存時点の最終状態: タグ `engine-final`
- マージしなかった古い試作: `archive/*` ブランチ
- 設計の概要: [CLAUDE.md](CLAUDE.md)

```bash
cargo run
cargo test
```
