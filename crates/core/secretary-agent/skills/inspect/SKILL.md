---
name: hisyocode-inspect
description: 秘書のスキャン結果でエージェントの親子関係や一覧との食い違いを調べる。
---

`hisyocode inspect` で `trees`（親と直下の子）、`orphans`（親 ID はあるが見つからない）、`loose`（種別があり親 ID が空）を見る。

`hisyocode inspect '<ID>'` では `agent`、`parent`、`children`、`resolved` が出る。親 ID が空なら `resolved` は `null`。スキャン時点の情報として扱い、元の記録が必要なら `path` が指すファイルを確かめる。
