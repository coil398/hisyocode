#!/usr/bin/env bash
# macOS の配布用バンドルを作る。
set -euo pipefail
cd "$(dirname "$0")/.."

render_iconset() {
    local iconset=$1 assets=crates/app-gpui/assets
    local points scale pixels source suffix
    mkdir -p "$iconset"
    for points in 16 32 128 256 512; do
        source="$assets/logo-macos.svg"
        if (( points <= 32 )); then
            source="$assets/logo-macos-small.svg"
        fi
        for scale in 1 2; do
            pixels=$((points * scale))
            suffix=""
            if (( scale == 2 )); then
                suffix="@2x"
            fi
            rsvg-convert -w "$pixels" -h "$pixels" -o "$iconset/icon_${points}x${points}${suffix}.png" "$source"
        done
    done
}

if [[ $(uname -s) != Darwin ]]; then
    echo "macOS で実行してください" >&2
    exit 1
fi
if ! command -v rsvg-convert >/dev/null; then
    echo "rsvg-convert が必要です。brew install librsvg を実行してください" >&2
    exit 1
fi

SECONDS=0
dist=target/dist
out="$dist/hisyocode.app"
version=$(cargo pkgid -p hisyocode)
version=${version##*[@#]}
printf 'dist_mac.start version=%s arch=%s output=%s\n' "$version" "$(uname -m)" "$out" >&2
# 手元のパスを実行ファイルに残さない。
root=$PWD
export RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$HOME/.cargo/registry/src=cargo --remap-path-prefix=$HOME/.rustup=rustup --remap-path-prefix=$root=hisyocode"
cargo build --release -p hisyocode -p hisyocode-server --target-dir "$dist"

stage=$(mktemp -d "$dist/mac.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
contents="$stage/hisyocode.app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources"
cp "$dist/release/hisyocode" "$dist/release/hisyocode-server" "$contents/MacOS/"
cp LICENSE "$contents/Resources/"
render_iconset "$stage/hisyocode.iconset"
iconutil -c icns -o "$contents/Resources/hisyocode.icns" "$stage/hisyocode.iconset"

cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.hisyocode.app</string>
    <key>CFBundleName</key>
    <string>hisyocode</string>
    <key>CFBundleExecutable</key>
    <string>hisyocode</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>CFBundleURLName</key>
            <string>com.hisyocode.app</string>
            <key>CFBundleURLSchemes</key>
            <array><string>hisyocode</string></array>
        </dict>
    </array>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleIconFile</key>
    <string>hisyocode.icns</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>音声入力で話した内容を文字にするために使います</string>
</dict>
</plist>
EOF

# リンカーの署名は実行ファイル単体だけなので、Info.plist と同梱物ごと封をする。
scripts/sign-mac.sh "$stage/hisyocode.app"
rm -rf "$out"
mv "$stage/hisyocode.app" "$out"
# Spotlight などから開いたときに /Applications の版ではなくこの複製が起動しないよう、登録を外す。
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -u "$out" >/dev/null 2>&1 || true
# アプリ内更新が落とす配布物。.app ごと固め、実行権限と属性を保つ。
zip="$dist/hisyocode-macos-$(uname -m).zip"
rm -f "$zip"
ditto -c -k --keepParent "$out" "$zip"
printf 'dist_mac.done output=%s zip=%s elapsed_s=%s\n' "$out" "$zip" "$SECONDS" >&2
(cd "$dist" && shasum -a 256 "${zip##*/}")
