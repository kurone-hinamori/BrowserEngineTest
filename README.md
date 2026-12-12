# BrowserEngineTest

HTML パーサー、CSS、レイアウト、描画までを Rust で自作した実験的なブラウザエンジンです。
WebView は使っていません。

元は「Mistilteinn」(v0.1〜v0.3.0) として開発していました。2026年12月に Mistilteinn が
Chromium ベースのブラウザへ方針転換したため、独自エンジンの成果をこのリポジトリに保存しています。

2026年12月に、ユーザーに見える名称（ウィンドウタイトル・実行ファイル・インストーラー）を
`aruto` に改めた後、内部名称も全面的に `aruto` へ改称しました:
クレート名、内部 URL スキーム (`aruto://`)、環境変数 `ARUTO_URL` / `ARUTO_GEOLOCATION`、
プロファイルディレクトリ (`%APPDATA%\aruto`)、インストーラーのレジストリキー。
インストーラーは新しい UpgradeCode とコンポーネント GUID を使うため、旧 Mistilteinn の
インストールを置き換え・削除しません。旧プロファイル（`%APPDATA%\Mistilteinn`）の
ブックマークやクッキーは自動では移らず、aruto は旧データを読みません。

- 保存時点の最終状態: タグ `engine-final`
- マージしなかった古い試作: `archive/*` ブランチ
- 設計の概要: [CLAUDE.md](CLAUDE.md)

```bash
cargo run
cargo test
```
