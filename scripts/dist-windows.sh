#!/usr/bin/env bash
# 配布用の Windows 版（x86_64 / arm64）を作る。Windows 上の Git Bash で実行する。
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
export RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$HOME/.cargo/registry/src=cargo --remap-path-prefix=$HOME/.rustup=rustup --remap-path-prefix=$root=hisyocode"
case $(rustc -vV | sed -n 's/^host: //p') in
    x86_64-pc-windows-*) arch=x86_64 ;;
    aarch64-pc-windows-*) arch=arm64 ;;
    *) echo "Windows で実行してください" >&2; exit 1 ;;
esac
cargo build --release -p hisyocode -p hisyocode-server --target-dir target/dist
out=target/dist/pkg && rm -rf "$out" && mkdir -p "$out"
cp target/dist/release/hisyocode.exe target/dist/release/hisyocode-server.exe LICENSE "$out/"
archive=target/dist/hisyocode-windows-$arch.zip
rm -f "$archive"
powershell.exe -NoProfile -Command "Compress-Archive -Path '$out/*' -DestinationPath '$archive'"
echo "$archive"
