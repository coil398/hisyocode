#!/usr/bin/env bash
# 配布用の Linux 版を作る。手元のパスを実行ファイルに残さない。
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
export RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$HOME/.cargo/registry/src=cargo --remap-path-prefix=$HOME/.rustup=rustup --remap-path-prefix=$root=hisyocode"
cargo build --release -p hisyocode -p hisyocode-server --target-dir target/dist
out=target/dist/pkg && rm -rf "$out" && mkdir -p "$out"
cp target/dist/release/hisyocode target/dist/release/hisyocode-server LICENSE "$out/"
tar -C "$out" -czf target/dist/hisyocode-linux-x86_64.tar.gz .
echo target/dist/hisyocode-linux-x86_64.tar.gz
