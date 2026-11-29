# hisyocode

Claude Code / Codex / OpenCode / Cursor / Grok のセッションを一覧するアプリ。起動はリポジトリのルート。画面は GPUI の最小の窓。セッション一覧などは後のマイルストーン。

```
cd ../..
zsh scripts/setup.sh
cargo run -p hisyocode
```

Command Line Tools が必要。Xcode 本体は不要。

窓は 960x600。タイトルは hisyocode。中はタイトルとバージョンだけ。

手順の全体は [../../AI.md](../../AI.md)。実装の約束は [../../AGENTS.md](../../AGENTS.md)。機能を変えたら [使い方](../../crates/core/secretary-agent/skills/guide/docs/usage.md) も同じターンで直す。
