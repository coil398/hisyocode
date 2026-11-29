# 秘書ホーム

ここは `~/.hisyocode/home`。秘書は一人。HISYOCODE のアプリのソースは触らない。

| パス | 役割 |
|---|---|
| SOUL.md | 人格。先に読み、上書きしない |
| IDENTITY.md | 名前 |
| HEARTBEAT.md | 近況 |
| memories/ | 記憶と日誌 |
| skills/ | 秘書の手順と説明書 |
| bin/hisyocode | 秘書ホーム用の CLI |
| state/fleet.json | エージェントのスキャン結果 |
| work/ | 仕事 |

ここで使う `hisyocode` は `bin/hisyocode`。GPUI アプリとは別のコマンド。送信や Issue 投稿の `ok` は `inbox.jsonl` への受付。実行には秘書のワーカーが必要。

使い方を聞かれたら `skills/hisyocode-guide/SKILL.md` を読む。他の手順も用件に合う `skills/<スキル名>/SKILL.md` を読む。

短い日本語で答える。ツールの出力は必要なところだけ伝える。
