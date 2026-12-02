#!/usr/bin/env bash
# 公開済みの配布物から、パッケージマネージャー用の定義（Homebrew cask・Scoop・AUR）を作る。
# 使い方: scripts/packaging.sh <バージョン> <SHA256SUMS のパス> <出力先>
set -euo pipefail
version=${1:?バージョン（例 0.9.60）}
sums=${2:?SHA256SUMS のパス}
out=${3:?出力先}
version=${version#v}
base="https://github.com/coil398/hisyocode/releases/download/v$version"

sum() {
    local hash
    hash=$(awk -v name="$1" '{ n = $2; sub(/^\*/, "", n) } n == name { print $1 }' "$sums")
    [[ -n $hash ]] || { echo "SHA-256 が見つかりません: $1" >&2; exit 1; }
    printf '%s' "$hash"
}

mkdir -p "$out"

cat > "$out/hisyocode.rb" <<RUBY
cask "hisyocode" do
  arch arm: "arm64", intel: "x86_64"

  version "$version"
  sha256 arm:   "$(sum hisyocode-macos-arm64.zip)",
         intel: "$(sum hisyocode-macos-x86_64.zip)"

  url "$base/hisyocode-macos-#{arch}.zip"
  name "hisyocode"
  desc "AI エージェントを一覧する常駐アプリ"
  homepage "https://github.com/coil398/hisyocode"

  app "hisyocode.app"
end
RUBY

cat > "$out/hisyocode.json" <<JSON
{
    "version": "$version",
    "description": "AI エージェントを一覧する常駐アプリ",
    "homepage": "https://github.com/coil398/hisyocode",
    "license": "MIT",
    "architecture": {
        "64bit": {
            "url": "$base/hisyocode-windows-x86_64.zip",
            "hash": "$(sum hisyocode-windows-x86_64.zip)"
        },
        "arm64": {
            "url": "$base/hisyocode-windows-arm64.zip",
            "hash": "$(sum hisyocode-windows-arm64.zip)"
        }
    },
    "bin": ["hisyocode.exe", "hisyocode-server.exe"],
    "shortcuts": [["hisyocode.exe", "hisyocode"]],
    "checkver": "github",
    "autoupdate": {
        "architecture": {
            "64bit": { "url": "https://github.com/coil398/hisyocode/releases/download/v\$version/hisyocode-windows-x86_64.zip" },
            "arm64": { "url": "https://github.com/coil398/hisyocode/releases/download/v\$version/hisyocode-windows-arm64.zip" }
        }
    }
}
JSON

cat > "$out/PKGBUILD" <<'PKG'
pkgname=hisyocode-bin
pkgdesc='AI エージェントを一覧する常駐アプリ'
url='https://github.com/coil398/hisyocode'
license=('MIT')
arch=('x86_64' 'aarch64')
provides=('hisyocode')
conflicts=('hisyocode')
PKG
cat >> "$out/PKGBUILD" <<PKG
pkgver=$version
pkgrel=1
source_x86_64=("hisyocode-\$pkgver-x86_64.tar.gz::$base/hisyocode-linux-x86_64.tar.gz")
source_aarch64=("hisyocode-\$pkgver-arm64.tar.gz::$base/hisyocode-linux-arm64.tar.gz")
sha256sums_x86_64=('$(sum hisyocode-linux-x86_64.tar.gz)')
sha256sums_aarch64=('$(sum hisyocode-linux-arm64.tar.gz)')
noextract=("hisyocode-\$pkgver-x86_64.tar.gz" "hisyocode-\$pkgver-arm64.tar.gz")
PKG
cat >> "$out/PKGBUILD" <<'PKG'

package() {
    local archive
    archive=$(ls "$srcdir"/hisyocode-"$pkgver"-*.tar.gz)
    tar -xzf "$archive" -C "$srcdir"
    install -Dm755 "$srcdir/hisyocode" "$pkgdir/usr/bin/hisyocode"
    install -Dm755 "$srcdir/hisyocode-server" "$pkgdir/usr/bin/hisyocode-server"
    install -Dm644 "$srcdir/LICENSE" "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
PKG
echo "$out"
