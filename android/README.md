# Android 版 hisyocode

PC の hisyocode に QR でつなぎ、会話の送信・承認・通知・共有メニューからの添付ができる。

## ビルド

1. Android Studio（Ladybug 以降）で `android/` を開く。JDK 17 を使う。
2. Android 8.0（API 26）以降の端末かエミュレーターを選び **Run**。

コマンドラインでは、Android Studio の Gradle か `gradle wrapper` で作った wrapper を使う。

```sh
cd android
./gradlew :app:testDebugUnitTest :app:assembleDebug
```

## PC をつなぐ

1. PC の「設定」→「スマホ・他の PC」で「スマホをつなぐ」の「つなぐ」を押す。
2. Android の「QR を読む」で PC の QR を読む。QR の下の「コピー」で取った URL を貼ってもつなげる。
3. 右上のメニューで PC の切り替え・追加ができる。「この PC を外す」で解除する。PC の「つないだスマホ」からも外せる。

端末キーは Android Keystore の鍵で暗号化して保存する。平文 HTTP は信頼できる LAN 内で使う。

## 通知

一覧の「通知」をオンにして通知を許可する。完了・失敗・要対応を約 15 分ごとに確かめて通知する。更新間隔は Android が決める。通知を開くと、そのスレッドに移る。

## 共有メニュー

ほかのアプリの共有メニューで「HISYOCODE」を選ぶと、会話の一覧が出る。押した会話へ画像（4 枚まで）・テキスト・テキストファイルを送る。
