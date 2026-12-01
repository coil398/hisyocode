# hisyocode

Claude / Codex / OpenCode / Cursor / Grok / Devin のエージェントを一覧する Tauri 2 アプリ。秘書が常駐する。

このファイルは実装するエージェント向けの約束。セットアップと起動は `AI.md`。秘書ホームは `src-tauri/secretary-agent/AGENTS.md`。

## やるとき

1. ユーザーの日本語をそのまま意図にする。短く直す。メニュー名を発明しない
2. 機能を足す・変える・消すなら **同じターンで説明書を直す**。後回しにしない
3. **同じターンでバージョンを上げる**。普通は `npm run ver patch`。まとまった機能だけ `npm run ver minor`。CHANGELOG の `-` を中身に書き換える。ファイル4つを手でずらさない
4. デモデータは出さない。本物のセッションを読む
5. 関係ないリファクタをしない
6. ユーザーの操作（送信・起動・再開）を止める制約を勝手に足さない。ロック、「すでに起動している」のような拒否、二重起動防止など。万一の事故を防ぐより操作を通す。どうしても要りそうなら実装する前に聞く

## 説明書（必須）

人が読む: `crates/core/secretary-agent/skills/guide/docs/usage.md`  
秘書が読む: `src-tauri/secretary-agent/skills/guide/SKILL.md`（短い。1200字以内を目安）

| コードの変化 | 説明書 |
|---|---|
| 画面・操作・つなぎ方が増えた | usage.md に追記 |
| 名前・手順・場所が変わった | 該当箇所を書き換え |
| 機能を消した | その節を消す |
| 要点（エージェント・秘書・OAuth・他PC）が変わった | SKILL.md の箇条書きも直す |
| 内部だけの直し | 触らない |

口調は既存の短い日本語。未実装を書かない。毎日の自動化が差を見るので、実装した本人が先に直しておく。

## スタック

- フロント: React / Vite / Tailwind。`src/components/hisyocode/`
- ネイティブ: Tauri 2。`src-tauri/src/`
- 秘書ランタイム: Pi。ホーム `~/.hisyocode/home`。種は `src-tauri/secretary-agent/`
- 設定: `~/.hisyocode/` と sqlite。ウィジェットは `widgets.json`

バージョンは semver。`package.json` `Cargo.toml` `tauri.conf.json` `src/lib/hisyocode/version.ts` を揃える。**出す前に必ず上げる**。`npm run ver patch|minor`。0.x は 1.0 まで自由。追加も直しも基本 PATCH。大きい機能だけ MINOR。勝手に 1.0 にしない。`check:rust` が揃っているか見る。

## 日本語

話し言葉。ボタンや見出しは体言止め。通知やエラーは「圧縮しました」「送信できませんでした」のように「〜しました」で終える。「圧縮した」のような常体の過去形にしない。「済み」「許可待ち」みたいな翻訳調にしない。エラーも短く。

## エージェント

スキャンは `src-tauri/src/scan.rs`。名前にシステムプロンプト（`skills_instructions` 等）を出さない。サブの終了はユーザーがフラグを付ける。トークンはホバーで内訳と概算。

クラウドは OAuth。Google / Notion / Slack も OAuth。クライアントIDが要るものは案内を番号付きで。

## ウィジェット

右レール。DnD で並べ替え。新しいカードは `CATALOG` と rust の `ALL` の両方。設定はカード内の歯車を優先。

リンクはアプリ内ミニブラウザ。⌘/Ctrl クリックだけ外。

## 秘書

スキルは `SKILL.md` が本文。`docs/` は人向け。ON のものだけ会話に載る。使い方スキルは `hisyocode-guide`。`hisyocode help` が説明書を出す。

内部調査は `hisyocode inspect`。バグは調べて `hisyocode bug`（画面付き Issue。送り先は `feedback.rs` の `DEFAULT_REPO`）。エージェント操作は `hisyocode fleet|send|permit|whip`。

## デザインシステム

見た目と操作の正本は [DESIGN.md](DESIGN.md)、値の正本は [design-system.config.json](design-system.config.json)。トークンは `crates/app-gpui/src/theme.rs`、共通 UI プリミティブは `crates/app-gpui/src/ui.rs`。

- 色・文字サイズ・角丸は `theme.rs` の定義を使い、画面側へ生の `rgb(...)` や `.shadow_*` / `linear_gradient` / `.border_l*` を書かない
- ボタン・入力枠・ポップオーバー・確認ダイアログ・エラーバナー・キーバッジは `ui.rs` を使う
- 新規・更新色トークンはダーク／ライト双方で WCAG 2.1 AA（テキスト 4.5:1、操作境界・フォーカス枠 3.0:1）を満たす

## ネットワーク

他PCは bridge。名前と IP を出す。送る・止める・許可も届く。

## 検証

出す前に `npx tsc --noEmit` と `npm run check:rust`。rust の cargo は glib 等が無い環境では `SKIP_CARGO=1`。Linux のローカル sysroot を使うなら `source scripts/linux-sysroot-env.sh` で glib 判定と cargo が通る。実機は `npx tauri dev`（macOS / Linux）。OS ごとの差は `src-tauri/src/sys.rs` に寄せる。古い dev が残っていても 8480 は起動スクリプトが空ける。

ヘッドレス実機は `xvfb-run` だけでは足りない。**`env -u WAYLAND_DISPLAY` も不十分**: GTK は `$XDG_RUNTIME_DIR`(`WSLg` なら `/mnt/wslg/runtime-dir`) 配下の `wayland-0` ソケットを変数なしで自動発見して実画面に繋ぐ。DBus も同じく `/run/user/UID/bus` を自動発見する。確実に隔離するには `GDK_BACKEND=x11 XDG_RUNTIME_DIR=/tmp/空dir DBUS_SESSION_BUS_ADDRESS=/dev/null DISPLAY=:99 XAUTHORITY=<xvfbのクッキー> HISYOCODE_NO_BANNER=1` を全部指定する。Xvfb を自分で立てるなら `Xvfb :99 -screen 0 1600x1000x24` を認証なしで起動すれば XAUTHORITY は要らない。マウスとキーは隔離した Xvfb の窓へ外から送る。`halt`/`permit` は実端末にキーを書くので QA では実行しない。窓が載ったかは `DISPLAY=:99 xwininfo -root -children` で確認できる。

コミットは短く日本語。`main` に push。`coil398/hisyocode`。
