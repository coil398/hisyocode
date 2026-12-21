# DeepSeek ハーネスの接続設定の調査記録

2026-12-21、実装前のコミット `8eb9e3cd` を確認した。

- [設定ファイル](https://github.com/coil398/hisyocode/blob/8eb9e3cd/crates/core/src/deepseek_config.rs#L14) は `~/.hisyocode/deepseek.json`。DeepSeek 公式、DeepInfra、OpenCode Go、Command Code、カスタムのプリセットを持つ。複数の URL・キー・モデル設定は `backends` に同時に保存できた。
- [設定画面](https://github.com/coil398/hisyocode/blob/8eb9e3cd/crates/app-gpui/src/settings.rs#L3764) ではプリセットのボタンを押すと `active_backend` が切り替わった。接続先と実行先の選択は同じ操作で、任意の接続先を追加する操作はなかった。
- [ターンの実行処理](https://github.com/coil398/hisyocode/blob/8eb9e3cd/crates/core/src/agent/deepseek/mod.rs#L552) は `active_backend` の URL とキーだけを解決した。設定済みキー、環境変数、該当プロバイダーの OpenCode 認証の順でキーを探した。料金順の選択や別 API への再試行はなかった。
