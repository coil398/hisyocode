# macOS 版 hisyocode

GPUI のデスクトップアプリ。プロジェクトごとのスレッド、エージェントとの会話・承認、Git 差分、端末、PC や iPhone との接続を使える。

Command Line Tools を用意し、リポジトリのルートで実行する。

```sh
zsh scripts/setup.sh
cargo run -p hisyocode --release
```

設定と操作は [使い方](../../crates/core/secretary-agent/skills/guide/docs/usage.md)。iPhone 版のビルドと接続は [iPhone 版 README](../../phone/README.md)。
