---
name: SqueueLite
description: 複数エージェントの SQLite 書き込みは squeuelite。読みは sqlite3
---

coil398/squeuelite-rs。ジョブキューではない。SQLite の単一ライター。

読む: `hisyocode sql <db> <SELECT…>`
書く: `hisyocode sqlw <SQL>` — gateway があれば JSON-RPC。ソケットは `state/squeuelite.sock`。

gateway 例:
`squeuelite-gateway --db <db> --socket ~/.hisyocode/home/state/squeuelite.sock`

スキーマ変更は gateway を通さない。sqlite3 で先に作る。壊す更新はユーザーがやれと言ったときだけ。
