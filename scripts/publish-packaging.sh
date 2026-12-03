#!/usr/bin/env bash
# 生成したパッケージ定義を公開先リポジトリへ push する。
# 使い方: scripts/publish-packaging.sh <リポジトリ owner/name> <トークン> <バージョン> <コピー元=コピー先>...
# winget-pkgs は fork へ push して本体へ PR を出す: WINGET_UPSTREAM=microsoft/winget-pkgs
set -euo pipefail
repo=${1:?公開先（owner/name）}
token=${2:?トークン}
version=${3:?バージョン}
shift 3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git clone --depth 1 "https://x-access-token:$token@github.com/$repo.git" "$work/repo"
for pair in "$@"; do
    src=${pair%%=*}
    dest=$work/repo/${pair#*=}
    mkdir -p "$(dirname "$dest")"
    rm -rf "$dest"
    cp -R "$src" "$dest"
done
cd "$work/repo"
git add -A
if git diff --cached --quiet; then
    echo "変更はありません"
    exit 0
fi
branch=main
if [[ -n ${WINGET_UPSTREAM:-} ]]; then
    branch=hisyocode-$version
fi
git checkout -B "$branch"
git -c user.name=hisyocode-release -c user.email=release@users.noreply.github.com commit -m "hisyocode $version"
if [[ -n ${WINGET_UPSTREAM:-} ]]; then git push --force origin "$branch"; else git push origin "$branch"; fi
if [[ -n ${WINGET_UPSTREAM:-} ]]; then
    export GH_TOKEN=$token
    if [[ -z $(gh pr list -R "$WINGET_UPSTREAM" --head "${repo%%/*}:$branch" --state open --json number --jq '.[].number') ]]; then
        gh pr create -R "$WINGET_UPSTREAM" --head "${repo%%/*}:$branch" --title "New version: coil398.hisyocode version $version" --body "hisyocode $version"
    fi
fi
