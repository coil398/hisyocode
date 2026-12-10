# AI セットアップ

人間にコマンドを渡さない。このファイルを上から実行する。完了は hisyocode の窓が開いていること。

対象は macOS、Linux、Windows。Windows は WSL からではなく、Windows 上の PowerShell でビルド・起動する。リポジトリは `https://github.com/coil398/hisyocode`。

## 方針

- ツールが無ければ自分で入れる
- 失敗したら自分で直して続きから再開する
- Xcode 本体は入れない。Command Line Tools だけ
- Rust は stable。gpui は新しい toolchain が要る。1.85 では足りない

## 1. リポジトリ

すでに `hisyocode` の中にいるならその場で続ける。いなければ:

```
gh auth status || gh auth login
gh repo clone coil398/hisyocode
cd hisyocode
```

## 2. ツール

macOS では `scripts/setup.sh` を実行する。実行ビットが無ければ `zsh scripts/setup.sh`。

入るもの:

- Xcode Command Line Tools
- Homebrew
- Rust（`rustup` の stable）
- GitHub CLI（`gh`）

`gh auth status` が失敗したら `gh auth login` を対話で終わらせる。

Linux のビルド依存。root があれば:

```
sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig1-dev libfreetype-dev libx11-xcb-dev libxcb1-dev libssl-dev pkg-config clang libzstd-dev libwebkit2gtk-4.1-dev
```

Linux の配布版を起動するには WebKitGTK 4.1 が必要。Ubuntu / Debian のパッケージ名は `libwebkit2gtk-4.1-0`。

Rust は `rustup` の stable。`gh` も入れる。古ければ `rustup update`。1.85 では足りない。

ディスプレイが無い確認には `xvfb` と `x11-utils`（`xwininfo`）も要る。

## Windows

Visual Studio Build Tools の C++ build tools と Windows SDK が必要。Rust は [rustup.rs](https://rustup.rs) の `rustup-init.exe` で入れる（既定の MSVC toolchain）。

Windows の repo root（例: `C:\Users\<you>\hisyocode`）で PowerShell を開き、実行する:

```
cargo run -p hisyocode
```

WSL/Linux からのクロスビルドは使えない。Windows manifest と HLSL shader が正しく組み込まれない。

WSLg の Linux 窓は使えない。Windows 版から WSL でスレッドを始められる。操作に使うシェルは会話上部の `>_` で開く。

## 3. 起動

リポジトリのルートで:

```
cargo run -p hisyocode
```

初回の Rust ビルドは数分かかる。960x600 の窓が開くまで待つ。タイトルは hisyocode。タイトルとバージョンが出る。開いたら完了。

止め方は Ctrl+C。次からは同じディレクトリで `cargo run -p hisyocode` だけ。

macOS で `.app` を作って起動する場合は `brew install librsvg` を実行してから、以下を実行する。

```bash
bash scripts/dist-mac.sh && open target/dist/hisyocode.app
```

テスト:

```
cargo test --workspace
```

macOS のテストと起動確認は一時 HOME と作業フォルダを使う。Cargo と Rustup の保存先は現在の設定を引き継ぐ。

```
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
test_home="$(mktemp -d)"
test_repo="$test_home/作業 フォルダ"
mkdir -p "$test_repo"
HOME="$test_home" CARGO_HOME="$cargo_home" RUSTUP_HOME="$rustup_home" cargo test --workspace --locked
HOME="$test_home" CARGO_HOME="$cargo_home" RUSTUP_HOME="$rustup_home" HISYOCODE_RESIDENT_APPLY=0 cargo run -p hisyocode -- --open "$test_repo"
```

画面で設定、パレット、新規作業フォルダ、戻る操作を確認する。通常シェルで `pwd` と日本語の出力も確認する。配布アプリをFinderから起動した環境では、設定した外部CLIの起動も確認する。Finder起動はターミナルのPATHを引き継がないため、ターミナルからの確認だけで代用しない。

## 4. ディスプレイが無い Linux

`Xvfb` を `:99` で起動する。`XDG_RUNTIME_DIR` は空のディレクトリ。

```
Xvfb :99 &
mkdir -p /tmp/hisyocode-xdg
DISPLAY=:99 XDG_RUNTIME_DIR=/tmp/hisyocode-xdg DBUS_SESSION_BUS_ADDRESS=/dev/null cargo run -p hisyocode
```

別の端末で:

```
DISPLAY=:99 xwininfo -root -children
```

960x600 の `hisyocode` が出ていれば開いている。

Xvfb 上で画素を取ると黒になる。未解決。

## 5. 動いたあとのこと

- 画面は最小の窓。セッション一覧などは後のマイルストーン
- workspace は `crates/core`（`hisyocode-core`）、`crates/app-gpui`（`hisyocode`）、`crates/server`（`hisyocode-server`）、`crates/relay`（`hisyocode-relay`）
- 操作説明は `crates/core/secretary-agent/skills/guide/docs/usage.md`。機能を足す・変える・消すなら同じターンでこのファイルを直す。エージェント向けの約束は `AGENTS.md`
- バージョンの正本はルート `Cargo.toml` の `[workspace.package] version`。今は `0.8.67`。0.x は追加も直しも基本 PATCH。大きい機能だけ MINOR。タグは `v0.8.60` の形。勝手に 1.0 にしない。履歴は `CHANGELOG.md`

## うまくいかないとき

- `xcode-select` のダイアログが出た → インストール完了後に `scripts/setup.sh` を再実行
- `gh` が 403 → `gh auth login`。このリポジトリは private
- `Could not compile` で Rust が古い → `rustup update` のあと `cargo run -p hisyocode`

- アプリが固まる・おかしい → `~/.hisyocode/debug/log.jsonl` を読む（Windows は `%USERPROFILE%\.hisyocode\debug\log.jsonl`、WSL からは `/mnt/c/Users/<you>/.hisyocode/debug/log.jsonl`）。`ui.stall` に止まった処理名、`ui.span` に遅い処理、`err` に失敗が出る。書き方は `hisyocode_core::dlog`（`kv`・`err`・`slow`）。本文や秘密は書かない。種類の一覧は usage.md の「ログ」

## 秘密情報の確認

出す前に `scripts/leaks.sh` を回す。配布用の Linux 版は `scripts/dist-linux.sh` で作る。gitleaks で全ブランチの履歴と未コミットの変更を見る。

### macOS ビルドの署名

`scripts/dist-mac.sh` は `HISYOCODE_CODESIGN_IDENTITY` を指定すると毎回その署名を使う。
この Mac 用の専用鍵を設定済みの環境では、未指定でも専用鍵を使う。
鍵がない環境では止まる。仮署名でよいときだけ `HISYOCODE_CODESIGN_IDENTITY=-` を指定する。

macOS のアクセシビリティなどの許可は、許可したときの署名の指定要件（`codesign -d -r-` の `designated =>`）に結び付く。
仮署名は中身が変わるたびに要件（cdhash）が変わるので、仮署名の版に入れ替えるたびに許可が外れる。

リリースは `scripts/release-upload.sh <tag> <file>...` で配布物を足す。CI はタグの push で Linux・Windows 版を足し、mac 版は手元で `scripts/dist-mac.sh` のあと同じスクリプトで足す。

- `/Applications` へは `scripts/install-mac.sh`（既定は `target/dist/hisyocode.app`）で入れる。今入っている版の要件を満たさない .app（仮署名・別の鍵）は入れない。rename で入れ替え、起動中の古い版は `/Applications/.hisyocode-old` に残し、使われなくなったら次の入れ替えで消す。`ditto` や `cp` で直接上書きしない
- `dist-mac.sh` と `install-mac.sh` は `target/dist` の .app の LaunchServices 登録を外す。`open` で直接開くと再び登録される
- アプリ内の更新も、ダウンロードした .app が今の .app の要件を満たさなければ入れ替えない（`release_update::same_signer`）
- 入れ替えても、起動中のプロセスは古い版のまま。新しい版になるのは再起動したとき
