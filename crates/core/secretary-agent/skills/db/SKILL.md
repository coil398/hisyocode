---
name: hisyocode-db
description: 秘書から SQLite を読み、稼働中の SqueueLite ゲートウェイに更新を送る。
---

読み取りは `hisyocode sql '<DBパス>' '<SELECT文>'`。手元の `sqlite3` を読み取り専用で実行する。

書き込みは `hisyocode sqlw '<SQL文>'`。`state/squeuelite.sock` で対象 DB のゲートウェイが動いていること。結果は JSON-RPC の応答で確認する。削除など元に戻せない更新は依頼されたときだけ。
