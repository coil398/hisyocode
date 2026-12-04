#!/usr/bin/env bash
# 公開済みの配布物から、パッケージマネージャー用の定義（Homebrew cask・Scoop・AUR・WinGet・Nix）を作る。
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

mac_arm=$(sum hisyocode-macos-arm64.zip)
mac_intel=$(sum hisyocode-macos-x86_64.zip)
win_x64=$(sum hisyocode-windows-x86_64.zip)
win_arm=$(sum hisyocode-windows-arm64.zip)
linux_x64=$(sum hisyocode-linux-x86_64.tar.gz)
linux_arm=$(sum hisyocode-linux-arm64.tar.gz)

mkdir -p "$out"

cat > "$out/hisyocode.rb" <<RUBY
cask "hisyocode" do
  arch arm: "arm64", intel: "x86_64"

  version "$version"
  sha256 arm:   "$mac_arm",
         intel: "$mac_intel"

  url "$base/hisyocode-macos-#{arch}.zip"
  name "hisyocode"
  desc "AI エージェントを一覧する常駐アプリ"
  homepage "https://github.com/coil398/hisyocode"

  auto_updates true

  app "hisyocode.app"
  binary "#{appdir}/hisyocode.app/Contents/MacOS/hisyocode"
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
            "hash": "$win_x64"
        },
        "arm64": {
            "url": "$base/hisyocode-windows-arm64.zip",
            "hash": "$win_arm"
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
depends=('webkit2gtk-4.1' 'gtk3' 'libsoup3' 'glib2' 'alsa-lib' 'libxkbcommon-x11' 'libxcb' 'gcc-libs')
provides=('hisyocode')
conflicts=('hisyocode')
PKG
cat >> "$out/PKGBUILD" <<PKG
pkgver=$version
pkgrel=1
source_x86_64=("hisyocode-\$pkgver-x86_64.tar.gz::$base/hisyocode-linux-x86_64.tar.gz")
source_aarch64=("hisyocode-\$pkgver-arm64.tar.gz::$base/hisyocode-linux-arm64.tar.gz")
sha256sums_x86_64=('$linux_x64')
sha256sums_aarch64=('$linux_arm')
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

manifests="$out/winget/manifests/c/coil398/hisyocode/$version"
mkdir -p "$manifests"
win_x64_upper=${win_x64^^}
win_arm_upper=${win_arm^^}

cat > "$manifests/coil398.hisyocode.yaml" <<YAML
PackageIdentifier: coil398.hisyocode
PackageVersion: $version
DefaultLocale: ja-JP
ManifestType: version
ManifestVersion: 1.6.0
YAML

cat > "$manifests/coil398.hisyocode.installer.yaml" <<YAML
PackageIdentifier: coil398.hisyocode
PackageVersion: $version
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
- RelativeFilePath: hisyocode.exe
  PortableCommandAlias: hisyocode
- RelativeFilePath: hisyocode-server.exe
  PortableCommandAlias: hisyocode-server
Commands:
- hisyocode
- hisyocode-server
Installers:
- Architecture: x64
  InstallerUrl: $base/hisyocode-windows-x86_64.zip
  InstallerSha256: $win_x64_upper
- Architecture: arm64
  InstallerUrl: $base/hisyocode-windows-arm64.zip
  InstallerSha256: $win_arm_upper
ManifestType: installer
ManifestVersion: 1.6.0
YAML

cat > "$manifests/coil398.hisyocode.locale.ja-JP.yaml" <<YAML
PackageIdentifier: coil398.hisyocode
PackageVersion: $version
PackageLocale: ja-JP
Publisher: coil398
PublisherUrl: https://github.com/coil398
PackageName: hisyocode
PackageUrl: https://github.com/coil398/hisyocode
License: MIT
LicenseUrl: https://github.com/coil398/hisyocode/blob/v$version/LICENSE
ShortDescription: AI エージェントを一覧する常駐アプリ
ReleaseNotesUrl: https://github.com/coil398/hisyocode/releases/tag/v$version
ManifestType: defaultLocale
ManifestVersion: 1.6.0
YAML

mkdir -p "$out/nix"
cat > "$out/nix/package.nix" <<NIX
{ lib, stdenv, fetchurl, autoPatchelfHook, makeWrapper
, libxkbcommon, wayland, vulkan-loader, fontconfig, freetype
, libx11, libxcb, openssl, zstd
, gtk3, webkitgtk_4_1, glib, libsoup_3, cairo, pango, gdk-pixbuf, atk, alsa-lib }:

let
  sources = {
    x86_64-linux = {
      url = "$base/hisyocode-linux-x86_64.tar.gz";
      sha256 = "$linux_x64";
    };
    aarch64-linux = {
      url = "$base/hisyocode-linux-arm64.tar.gz";
      sha256 = "$linux_arm";
    };
  };
  source = sources.\${stdenv.hostPlatform.system}
    or (throw "未対応の環境です: \${stdenv.hostPlatform.system}");
  runtimeLibs = [ libxkbcommon wayland vulkan-loader fontconfig freetype libx11 libxcb openssl zstd
    gtk3 webkitgtk_4_1 glib libsoup_3 cairo pango gdk-pixbuf atk alsa-lib ];
in
stdenv.mkDerivation {
  pname = "hisyocode";
  version = "$version";

  src = fetchurl { inherit (source) url sha256; };
  sourceRoot = ".";

  nativeBuildInputs = [ autoPatchelfHook makeWrapper ];
  buildInputs = [ stdenv.cc.cc.lib ] ++ runtimeLibs;

  installPhase = ''
    runHook preInstall
    install -Dm755 hisyocode \$out/bin/hisyocode
    install -Dm755 hisyocode-server \$out/bin/hisyocode-server
    install -Dm644 LICENSE \$out/share/licenses/hisyocode/LICENSE
    for bin in hisyocode hisyocode-server; do
      wrapProgram \$out/bin/\$bin --prefix LD_LIBRARY_PATH : \${lib.makeLibraryPath runtimeLibs}
    done
    runHook postInstall
  '';

  meta = {
    description = "AI エージェントを一覧する常駐アプリ";
    homepage = "https://github.com/coil398/hisyocode";
    license = lib.licenses.mit;
    platforms = builtins.attrNames sources;
    mainProgram = "hisyocode";
  };
}
NIX

cat > "$out/nix/flake.nix" <<'NIX'
{
  description = "hisyocode";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = forAll (pkgs: rec {
        hisyocode = pkgs.callPackage ./package.nix { };
        default = hisyocode;
      });
    };
}
NIX
echo "$out"
