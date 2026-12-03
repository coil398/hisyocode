#!/usr/bin/env bash
# packaging.sh の出力を、仮の SHA256SUMS で確かめる。
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

assets=(hisyocode-macos-arm64.zip hisyocode-macos-x86_64.zip hisyocode-windows-x86_64.zip hisyocode-windows-arm64.zip hisyocode-linux-x86_64.tar.gz hisyocode-linux-arm64.tar.gz)
hashes=()
for i in "${!assets[@]}"; do
    hash=$(printf '%s' "${assets[$i]}" | sha256sum | cut -d' ' -f1)
    hashes+=("$hash")
    printf '%s  %s\n' "$hash" "${assets[$i]}"
done > "$tmp/SHA256SUMS"

scripts/packaging.sh v1.2.3 "$tmp/SHA256SUMS" "$tmp/out" > /dev/null
out=$tmp/out
win=$out/winget/manifests/c/coil398/hisyocode/1.2.3

fail() { echo "失敗: $1" >&2; exit 1; }
has() { grep -qF -- "$2" "$1" || fail "$1 に「$2」がありません"; }

has "$out/hisyocode.rb" "version \"1.2.3\""
has "$out/hisyocode.rb" "arm:   \"${hashes[0]}\""
has "$out/hisyocode.rb" "intel: \"${hashes[1]}\""
has "$out/hisyocode.json" "${hashes[2]}"
has "$out/hisyocode.json" "${hashes[3]}"
has "$out/hisyocode.json" 'v$version/hisyocode-windows-arm64.zip'
python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["version"]=="1.2.3"; assert set(d["architecture"])=={"64bit","arm64"}; assert set(d["autoupdate"]["architecture"])=={"64bit","arm64"}' "$out/hisyocode.json"
has "$out/PKGBUILD" "pkgver=1.2.3"
has "$out/PKGBUILD" "depends=('webkit2gtk-4.1' 'gtk3' 'libsoup3'"
has "$out/PKGBUILD" "sha256sums_x86_64=('${hashes[4]}')"
has "$out/PKGBUILD" "sha256sums_aarch64=('${hashes[5]}')"
has "$win/coil398.hisyocode.installer.yaml" "InstallerSha256: ${hashes[2]^^}"
has "$win/coil398.hisyocode.installer.yaml" "InstallerSha256: ${hashes[3]^^}"
has "$win/coil398.hisyocode.installer.yaml" "Architecture: arm64"
has "$win/coil398.hisyocode.yaml" "PackageVersion: 1.2.3"
has "$win/coil398.hisyocode.locale.ja-JP.yaml" "PackageLocale: ja-JP"
has "$out/nix/package.nix" "sha256 = \"${hashes[4]}\""
has "$out/nix/package.nix" "sha256 = \"${hashes[5]}\""
has "$out/nix/package.nix" 'sources.${stdenv.hostPlatform.system}'
has "$out/nix/package.nix" 'wrapProgram $out/bin/$bin'
has "$out/nix/flake.nix" 'callPackage ./package.nix'
python3 -I - "$win" <<'PY'
import pathlib, sys, re
for path in pathlib.Path(sys.argv[1]).glob("*.yaml"):
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if line and not re.match(r"^(\s*- |\s+\S|[A-Za-z]+:)", line):
            sys.exit(f"{path}:{number} がYAMLの形ではありません")
PY
for file in "$out"/PKGBUILD "$out"/hisyocode.rb "$out"/nix/*.nix; do
    ! grep -q '__\|\$version\b' "$file" || [[ $file == *hisyocode.json ]] || fail "$file に展開されていない変数があります"
done
bash -n "$out/PKGBUILD" || fail "PKGBUILD の構文が壊れています"
if scripts/packaging.sh 1.2.3 /dev/null "$tmp/none" 2>/dev/null; then fail "SHA-256 が無いのに成功しました"; fi
echo "packaging-test: ok"
