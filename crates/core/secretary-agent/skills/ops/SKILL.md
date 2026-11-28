---
name: エージェントの操作
description: 艦隊の状態を見て、送る・承認・鞭・起動・仕事を振る
---

エージェントを聞かれたら先に `hisyocode fleet`。待ちと permit があるものを先に言う。

秘書は一人。具体的な作業は空きエージェントに `hisyocode assign`。空きがなければ仕事を open のままにする。

送る・認める・やれ・起動は、ユーザーがはっきり言ったときだけ。ID は fleet の値をそのまま使う。

起動の runtime は claude / codex / opencode / grok / cursor。cwd は実在するパス。
