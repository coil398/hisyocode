#!/usr/bin/env bash
# macOS 版を作る。zip と、リリース共通の SHA256SUMS.txt に加えるハッシュ行を出す。
# Developer ID で署名する場合は HISYOCODE_MACOS_SIGN_IDENTITY に証明書名を渡す。
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ $(uname -s) != Darwin ]]; then
  echo 'macOS 上で実行してください' >&2
  exit 1
fi
arch=${1:-$(uname -m)}
case "$arch" in
  arm64|aarch64) arch=aarch64 ;;
  x86_64) ;;
  *) echo "使い方: $0 [aarch64|x86_64]" >&2; exit 1 ;;
esac

target="$arch-apple-darwin"
dist="$PWD/target/dist"
asset="hisyocode-macos-$arch.zip"
package=$(cargo pkgid --locked -p hisyocode)
version=${package##*@}
export RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$HOME/.cargo/registry/src=cargo --remap-path-prefix=$HOME/.rustup=rustup --remap-path-prefix=$PWD=hisyocode"
echo "dist.start target=$target version=$version asset=$asset" >&2
cargo build --release --locked -p hisyocode -p hisyocode-server --target "$target" --target-dir "$dist"

stage=$(mktemp -d "$dist/.macos-$arch.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
bundle="$stage/Hisyocode.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp "$dist/$target/release/"{hisyocode,hisyocode-server} "$bundle/Contents/MacOS/"
cp LICENSE "$bundle/Contents/Resources/"
cat > "$bundle/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>hisyocode</string>
  <key>CFBundleIdentifier</key><string>com.coil398.hisyocode</string>
  <key>CFBundleName</key><string>Hisyocode</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version%%[-+]*}</string>
  <key>CFBundleVersion</key><string>${version%%[-+]*}</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
identity=${HISYOCODE_MACOS_SIGN_IDENTITY:--}
sign_args=(--force --sign "$identity")
if [[ $identity != - ]]; then
  sign_args+=(--options runtime --timestamp)
fi
/usr/bin/codesign "${sign_args[@]}" "$bundle/Contents/MacOS/hisyocode-server"
/usr/bin/codesign "${sign_args[@]}" "$bundle"
/usr/bin/codesign --verify --deep --strict "$bundle"
/usr/bin/ditto -c -k --keepParent "$bundle" "$stage/$asset"
mv -f "$stage/$asset" "$dist/$asset"
echo "dist.done asset=$dist/$asset" >&2
(cd "$dist" && shasum -a 256 "$asset")
