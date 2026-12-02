#!/usr/bin/env bash
# 配布用の Linux 版を作る。手元のパスを実行ファイルに残さない。
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
export RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$HOME/.cargo/registry/src=cargo --remap-path-prefix=$HOME/.rustup=rustup --remap-path-prefix=$root=hisyocode"
cargo build --release -p hisyocode -p hisyocode-server --target-dir target/dist
out=target/dist/pkg && rm -rf "$out" && mkdir -p "$out"
cp target/dist/release/hisyocode target/dist/release/hisyocode-server LICENSE "$out/"
case $(uname -m) in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) echo "未対応の CPU です: $(uname -m)" >&2; exit 1 ;;
esac
archive=target/dist/hisyocode-linux-$arch.tar.gz
tar -C "$out" -czf "$archive" .
echo "$archive"
