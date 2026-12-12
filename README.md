# BrowserEngineTest

HTML パーサー、CSS、レイアウト、描画までを Rust で自作した実験的なブラウザエンジンです。
WebView は使っていません。

元は「Mistilteinn」(v0.1〜v0.3.0) として開発していました。2026年12月に Mistilteinn が
Chromium ベースのブラウザへ方針転換したため、独自エンジンの成果をこのリポジトリに保存しています。

2026年12月に、ユーザーに見える名称（ウィンドウタイトル・実行ファイル・インストーラー）を
`aruto` に改めました。内部の名称は互換性のため `mistilteinn` のままです:
クレート名、内部 URL スキーム (`mistilteinn://`)、環境変数 `MISTILTEIN_URL`、
プロファイルディレクトリ (`%APPDATA%\Mistilteinn`)。

- 保存時点の最終状態: タグ `engine-final`
- マージしなかった古い試作: `archive/*` ブランチ
- 設計の概要: [CLAUDE.md](CLAUDE.md)

```bash
cargo run
cargo test
```
