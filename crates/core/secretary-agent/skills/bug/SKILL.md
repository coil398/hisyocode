---
name: バグ調査
description: おかしい・壊れた・バグと言われたら調べて GitHub Issue に出す
---

症状を聞いたら先に調べる。推測で直さない。HISYOCODE のソースは触らない。

1. 症状を短く復唱。画像があれば見る
2. `hisyocode fleet` と `hisyocode inspect`。エージェントが絡むなら `hisyocode inspect <id>`
3. `hisyocode logs` で直近の内部ログ
4. 見当を短く言う
5. `hisyocode bug <題> <本文>` で Issue を出す

本文の型:

```
## 症状
（ユーザーの言葉）

## 調べたこと
（fleet / inspect / logs で分かったこと）

## 見当
（原因の当たり。分からなければ分からない）
```

画面はアプリが撮る。自分でスクショファイルを作らない。

出したあと `hisyocode issues` の先頭の url を言う。`gh` が無い・ログインしてないと言われたら、報告画面から送るように案内する。
