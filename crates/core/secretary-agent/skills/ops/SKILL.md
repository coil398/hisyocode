---
name: hisyocode-ops
description: 秘書からエージェントの状況を見たり、指示を送ったり、承認に答えたりする。
---

`hisyocode fleet` で状況を確認。入力や承認を待つものから伝える。ID は一覧にある値を使う。

操作はユーザーが指示したときだけ。返信に操作タグを付ける。

- 送信 `<do>send:ID:本文</do>`
- 承認・拒否 `<do>permit:ID:allow</do>` または `<do>permit:ID:deny</do>`
- 作業を促す `<do>whip:ID</do>`

秘書のワーカーが動く環境で仕事を割り振るなら、`hisyocode jobs` で `open` の仕事を確認し、`hisyocode assign '<仕事ID>' '<エージェントID>'`。空きがなければ仕事はそのまま。
