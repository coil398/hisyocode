# hisyocode

アプリで始めたスレッドだけを出す。会話の確認・送信・承認ができるデスクトップアプリ。macOS / Linux / Windows で動く。Windows では、この PC と WSL のどちらのエージェントも使える。WSL はなくても動く。

Windows と Linux の配布版（x86_64）は [ダウンロードページ](https://coil398.github.io/hisyocode/) から。

プロバイダーの認証は、各 CLI のログインか環境変数の API キー（`OPENAI_API_KEY` / `XAI_API_KEY`）だけ。他ツールの認証ファイルは読まない。クラウドエージェントの一覧はない。

**AI へ:** [AI.md](./AI.md) を読んで、書いてある手順を最後まで自分で実行する。人にコマンドをコピーさせない。実装の約束は [AGENTS.md](./AGENTS.md)。機能を変えたら [使い方](./crates/core/secretary-agent/skills/guide/docs/usage.md) も同じターンで直す。

```
zsh scripts/setup.sh
cargo run -p hisyocode
```

Command Line Tools が必要。Xcode 本体は不要。

macOS のビルドは `cargo build --workspace --locked`。既存の設定や作業データを使わない一時 HOME でのテスト・起動手順は [AI.md の「起動」](./AI.md#3-起動)。Finder からの起動と外部 CLI の確認は、シェルからの起動とは分けて行う。

テストは `cargo test --workspace`。

cargo workspace。

| path | package |
| --- | --- |
| `crates/core` | `hisyocode-core` |
| `crates/app-gpui` | `hisyocode` |
| `crates/server` | `hisyocode-server` |
| `crates/relay` | `hisyocode-relay` |
| `crates/voice` | `hisyocode-voice` |

`hisyocode` がデスクトップ。窓のタイトルは hisyocode。標準サイズは 960×720、最小は 720×480。左にスレッド一覧、右に詳細と会話、下に入力欄。上の ＋ で新規スレッド、検索または Ctrl+K でコマンドパレット。設定または Ctrl+, で設定を開き、左のカテゴリや検索から各項目を選ぶ。

設定の「プラグイン」で Dot を有効にすると、左サイドバーから「ChatGPTで開く」を選んで ChatGPT の Dot 一覧を開ける。

シェルは会話上部の `>_` で開き、ログインはアプリ内の端末欄で行う。詳しい操作は [使い方](./crates/core/secretary-agent/skills/guide/docs/usage.md)。

Rust は stable。gpui は新しい toolchain がいる。1.85 では足りない。Linux のビルド依存と、ディスプレイがないときの確認は [AI.md](./AI.md)。

バージョンは [semver](https://semver.org/lang/ja/)。正本はルートの [Cargo.toml](./Cargo.toml) にある `[workspace.package] version`。0.x は追加も直しも基本 PATCH。まとまった機能だけ MINOR。変更履歴は [変更](./CHANGELOG.md)。

遠隔の待ち受けは IP とポートの HTTP。このサーバー自体は HTTPS に対応しない。HTTPS にするときは `tailscale serve` か、証明書を入れたプロキシを手前に置く。平文の HTTP は、この PC、LAN、tailnet のように信頼できるネットワークだけで使う。

## アイコン

- 操作アイコンは Lucide（ISC、Feather 由来の部分は MIT）。[ライセンス](./crates/app-gpui/assets/icons/LICENSE-lucide)
- プロバイダーのロゴは Lobe Icons（MIT、© LobeHub）。[ライセンス](./crates/app-gpui/assets/providers/LICENSE-lobe-icons)
