# iPhone 版 hisyocode

iPhone のカメラで PC の「設定」→「スマホ・他の PC」→「スマホをつなぐ」の QR を読むと、Safari から使える[ウェブアプリ](../crates/core/secretary-agent/skills/guide/docs/usage.md#ウェブアプリ)が開く。

## Mac でビルド

1. Xcode 16 以降 で `phone/HisyocodePhone.xcodeproj` を開く。
2. `phone/Config.xcconfig` で `HISYOCODE_BUNDLE_ID` を自分の Bundle ID に設定する。共有拡張の Bundle ID は `<Bundle ID>.share`、App Group は `group.<Bundle ID>`、キーチェーン共有は `<Bundle ID>.shared`。Apple Developer のアカウントで App Group を有効にする。
3. `HisyocodePhone` と `HisyocodeShare` の両ターゲットの **Signing & Capabilities** で自動署名を有効にし、Apple Account の Team を選ぶ。
4. iOS 17 以降の iPhone または iPad を接続して、実行先に選び **Run**。iPhone が求めたらデベロッパモードを有効にする。

共有 JSON と通信モデルのテストは Mac のターミナルから実行する。

```sh
cd phone/HisyocodeKit
swift test
```

## PC をつなぐ

1. PC の「設定」→「スマホ・他の PC」で「スマホをつなぐ」を押す。
2. iPhone の「PC を追加」で「QR を読む」。PC の QR の下にある「コピー」で取った URL を貼り付けてもつなげる。ローカルネットワークと、QR を使う場合はカメラの利用を許可する。
3. 左上の PC メニューで切り替える。別の端末をつなぐときは PC でもう一度「スマホをつなぐ」。解除は PC の「つないだスマホ」で「外す」。

平文 HTTP は信頼できる LAN 内で使う。PC と iPhone を同じ Tailscale ネットワークにつなぐ場合は、PC の「設定」→「スマホ・他の PC」→「詳細設定」で HTTPS 証明書が使える Tailscale のアドレスを選んで QR を読む。端末キーは iPhone の Keychain に保存する。

## スレッド

- プロジェクト見出しの ＋ で新規。モデルと写真はプロバイダーが対応している場合に選べる。
- 実行中の送信は PC 側の接続サーバーで待機する。「今すぐ送る」は実行中のターンに差し込むか、対応するプロバイダーで中断して次に送る。接続サーバーを停止する前にキューを確認する。
- スレッド右上の「差分」で、スレッドの作業フォルダが属する Git リポジトリの現在の変更を見る。同じ作業ツリーを使うスレッドでは差分を共有する。

## 作業フォルダ

スレッド右上のフォルダのボタンで、そのスレッドの作業フォルダを開く。「ファイル」でフォルダをたどって読む。会話のファイル名のリンクからも開ける。「ターミナル」は作業フォルダのシェルで、入力・コピー・貼り付けができる。閉じても PC に残る。「変更」でブランチ・PR とチェック・変更したファイルを見て、コミットと push ができる。オープンな PR から新しいスレッドも始められる。

## iPad のキーボード

| 操作 | キー |
|---|---|
| スレッドを検索 | ⌘K |
| スレッドを切り替え（一覧の上から 1〜9 番目） | ⌘1〜⌘9 |
| 送る | ⌘Return |
| 今すぐ送る | ⇧⌘Return |
| 停止 | ⌘. |
| 許可 / 拒否 | ⌘Y / ⌘Delete |
| 作業フォルダ / 差分 | ⌘E / ⌘D |

## 共有メニュー

ほかのアプリの共有メニューで「HISYOCODE」を選ぶと、会話の一覧が出る。押した会話へ画像（4 枚まで）・テキスト・URL・テキストファイルを送る。先にアプリで PC をつなぐ。

## 通知

iPhone の「接続」→「通知」で「バックグラウンド更新」をオンにする。通知の許可と、iOS の「App のバックグラウンド更新」が必要。更新時刻は iOS が決める。完了・失敗・要対応の通知を開くと、そのスレッドに移る。

### APNs

1. Apple Developer Program の App ID で Push Notifications を有効にする。App ID と `HISYOCODE_BUNDLE_ID` を揃える。
2. `Config.xcconfig` の `HISYOCODE_PUSH_ENTITLEMENTS` と `HISYOCODE_ENTITLEMENTS` を `HisyocodePhone/Push.entitlements` に設定する。実機での開発署名は `HISYOCODE_APNS_ENVIRONMENT = development`。配布署名は `production`。Xcode のプロビジョニングプロファイルを確認してビルドする。
3. 接続サーバーを動かす PC に APNs の `.p8` を置く。次の形式で設定 JSON を作り、PC の「設定」→「スマホ・他の PC」→「詳細設定」→「APNs 設定を開く」で選ぶ。`sandbox` は開発署名なら `true`、配布署名なら `false`。Windows のパスは JSON 内で `C:/...` のように書ける。鍵はリポジトリの外に置く。

```json
{
  "keyPath": "/absolute/path/to/AuthKey_KEYID.p8",
  "keyId": "KEYID12345",
  "teamId": "TEAMID1234",
  "bundleId": "example.hisyocode.phone",
  "sandbox": true
}
```

4. iPhone の「接続」→「通知」で「プッシュ通知」をオンにする。PC が接続を受け付けている間、完了・失敗・承認待ちを APNs 経由で送る。「接続」の PC ごとの通知欄で受け取る種類を選ぶ。PC で無効にするには「プッシュ通知 (APNs)」の「解除」を押す。

[APNs の鍵と署名](https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns) · [バックグラウンド更新](https://developer.apple.com/documentation/uikit/using-background-tasks-to-update-your-app)


### Live Activities のサーバー連携

ActivityKit を使う iOS クライアントは、表示を開始した会話の `key` と、アクティビティ用の 16 進プッシュトークン `token` を `phone.liveActivity` に送る。トークンが変わったら同じ会話キーで登録し直す。終了を依頼するときは `token: null` を送る。サーバーも会話の完了・失敗・中断などに合わせて表示を終了する。

`aps.content-state` のフィールドは `phase`、`startedAtMs`、`approvalCount`、`commands`、`files`。開始時刻があるときは UNIX エポックからのミリ秒で届く。通常の通知と共通の APNs 設定を使う。Live Activities の表示には ActivityKit とウィジェットを実装したクライアントが必要。
