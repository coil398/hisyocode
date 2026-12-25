# hisyocode

Claude / Codex / OpenCode / Cursor / Grok / Devin / Antigravity / Sakana Code のエージェントを一覧する GPUI のデスクトップアプリ（macOS / Linux / Windows）。秘書が常駐する。

このファイルは実装するエージェント向けの約束。セットアップと起動は `AI.md`。秘書ホームは `crates/core/secretary-agent/AGENTS.md`。

## やるとき

1. ユーザーの日本語をそのまま意図にする。短く直す。メニュー名を発明しない
2. 機能を足す・変える・消すなら **同じターンで説明書を直す**。後回しにしない
3. **同じターンでバージョンを上げる**（「スタック」の節のバージョンの段落）。CHANGELOG の先頭に版と日付の節を足し、変更を箇条書きで書く
4. デモデータは出さない。本物のセッションを読む
5. 関係ないリファクタをしない
6. ユーザーの操作（送信・起動・再開）を止める制約を勝手に足さない。万一の事故を防ぐより操作を通す。どうしても要りそうなら実装する前に聞く

## 説明書（必須）

人が読む: `crates/core/secretary-agent/skills/guide/docs/usage.md`  
秘書が読む: `crates/core/secretary-agent/skills/guide/SKILL.md`（要点だけを短く保つ）

| コードの変化 | 説明書 |
|---|---|
| 画面・操作・つなぎ方が増えた | usage.md に追記 |
| 名前・手順・場所が変わった | 該当箇所を書き換え |
| 機能を消した | その節を消す |
| 要点（エージェント・秘書・OAuth・他PC）が変わった | SKILL.md の箇条書きも直す |
| 内部だけの直し | 触らない |

口調は既存の短い日本語。未実装を書かない。毎日の自動化が差を見るので、実装した本人が先に直しておく。

## スタック

- 画面: GPUI。パッチ版を `third_party/gpui` に置き、変更点は `third_party/gpui/PATCHED.md` に書く。画面のコードは `crates/app-gpui/src/`
- 中身: `crates/core/src/`（エージェントのスキャン、秘書、設定、OS ごとの処理）。スマホ・ウェブ版の接続先は `crates/server`
- モジュールは `foo.rs` と `foo/` で分ける。画面の機能は `crates/app-gpui/src/root/<機能>/`、core は役割ごと（`agent`・`git`・`providers`・`secretary`・`settings`・`usage` など）、server は `ws`・`rpc`・`mcp`・`phone`。新しいコードは役割の合うモジュールへ置く
- スマホ・ウェブ版の画面: `crates/server/webapp/`。`crates/server/build.rs` がファイルをまとめて配る
- 秘書ランタイム: Pi。ホーム `~/.hisyocode/home`。種は `crates/core/secretary-agent/`
- 設定: `~/.hisyocode/` と sqlite

バージョンは semver。正本は `Cargo.toml` の `[workspace.package]` の `version`。上げたら `cargo check -p hisyocode` を一度走らせ、`Cargo.lock` の hisyocode 系のパッケージも同じ版にそろえる。並行する別のセッションも版を上げて push するので、push する直前の `origin/main` の次の版にする。**出す前に必ず上げる**。0.x は 1.0 まで自由。追加も直しも基本 PATCH。大きい機能だけ MINOR。勝手に 1.0 にしない。

## 日本語

アプリの文言は話し言葉。ボタンや見出しは体言止め。通知やエラーは「〜しました」で終え、常体の過去形や翻訳調にしない。エラーも短く。

## エージェント

スキャンは `crates/core/src/scan.rs`。名前にシステムプロンプトを出さない。サブの終了はユーザーがフラグを付ける。トークンはホバーで内訳と概算。

クラウドは OAuth。Google / Notion / Slack も OAuth。クライアントIDが要るものは案内を番号付きで。

## 秘書

スキルは `SKILL.md` が本文。`docs/` は人向け。有効なものを Pi が読む。使い方スキルは `hisyocode-guide`。`hisyocode help` が説明書を出す。

内部調査は `hisyocode inspect`。バグは調べて `hisyocode bug`（画面付き Issue。送り先は `crates/core/src/secretary/feedback.rs` の `DEFAULT_REPO`）。エージェント操作は `hisyocode fleet|send|permit|whip`。

## デザインシステム

見た目と操作の正本は [DESIGN.md](DESIGN.md)、値の正本は [design-system.config.json](design-system.config.json)。トークンは `crates/app-gpui/src/theme.rs`、共通 UI プリミティブは `crates/app-gpui/src/ui.rs`。

- 色・文字サイズ・角丸は `theme.rs` の定義を使い、画面側へ生の `rgb(...)` や `.shadow_*` / `linear_gradient` / `.border_l*` を書かない
- ボタン・入力枠・ポップオーバー・確認ダイアログ・エラーバナー・キーバッジは `ui.rs` を使う
- 新規・更新色トークンはダーク／ライト双方で WCAG 2.1 AA（テキスト 4.5:1、操作境界・フォーカス枠 3.0:1）を満たす

## ネットワーク

他PCは接続サーバー（`crates/server`）に URL か SSH でつなぐ。操作する側は `crates/app-gpui/src/remote.rs`、中継は `crates/relay`。画面は「設定」→「スマホ・他の PC」。送る・止める・許可も届く。

## 検証

出す前に `cargo test -p hisyocode` と `cargo test -p hisyocode-core`。実機は `cargo run -p hisyocode`。メモリや描画まわりを変えたら、macOS で `scripts/bench-memory.sh` を回して5つの判定と使用量を見る（`--compare` で版どうしを並べる）。OS ごとの差は `crates/core/src/sys.rs` に寄せる。

ヘッドレス実機は `xvfb-run` だけでは足りない。**`env -u WAYLAND_DISPLAY` も不十分**: GTK は `$XDG_RUNTIME_DIR`(`WSLg` なら `/mnt/wslg/runtime-dir`) 配下の `wayland-0` ソケットを変数なしで自動発見して実画面に繋ぐ。DBus も同じく `/run/user/UID/bus` を自動発見する。確実に隔離するには `GDK_BACKEND=x11 XDG_RUNTIME_DIR=/tmp/空dir DBUS_SESSION_BUS_ADDRESS=/dev/null DISPLAY=:99 XAUTHORITY=<xvfbのクッキー> HISYOCODE_NO_BANNER=1` を全部指定する。Xvfb を自分で立てるなら `Xvfb :99 -screen 0 1600x1000x24` を認証なしで起動すれば XAUTHORITY は要らない。マウスとキーは隔離した Xvfb の窓へ外から送る。`halt`/`permit` は実端末にキーを書くので QA では実行しない。窓が載ったかは `DISPLAY=:99 xwininfo -root -children` で確認できる。

検証を通したら確認なしで短く日本語でコミットし、`origin/main` に push する。`coil398/hisyocode`。

アプリを変更したら、同じターンで配布まで進める。版を上げたコミットに `v<version>` タグを付けて `origin` に push し、GitHub Actions の `release` が終わるまで確認する。macOS 版の配布手順は `AI.md` を参照。GitHub Releases で各 OS の更新ファイルと `SHA256SUMS` を照合し、未公開のものがあれば明記する。
