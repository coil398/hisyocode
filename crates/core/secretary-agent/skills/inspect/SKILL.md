---
name: 内部状態
description: エージェントの親子・jsonl・fleet の中身を見て、つながってるか調べる
---

親子やエージェントの食い違いを聞かれたら先に `hisyocode inspect`。特定のエージェントは `hisyocode inspect <id>`。

出力の見方:
- `trees` 親と子供。`via` が `jsonl` ならファイルに親IDがある。`guess` は cwd と開始時刻で結んだ。
- `orphans` 親IDがあるのに親エージェントが見つからない。
- `loose` サブなのに親が空。

jsonl を自分で見るときは inspect の `path`。先頭の `session_meta` に `thread_id` / `parent_thread_id` があることが多い。推測が違うと思ったらその値を言う。

エージェントの一覧だけなら `hisyocode fleet`。中を書き換えない。
