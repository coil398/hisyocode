#!/usr/bin/env bash
# 作った hisyocode.app を /Applications に入れ替える。
# macOS のアクセシビリティなどの許可は、許可したときの署名の指定要件に結び付く。
# 今入っている版の指定要件を満たさない .app（仮署名・別の鍵）では入れ替えない。
set -euo pipefail
cd "$(dirname "$0")/.."
source=${1:-target/dist/hisyocode.app}
dest=${HISYOCODE_INSTALL_DEST:-/Applications/hisyocode.app}

designated() { /usr/bin/codesign -d -r- "$1" 2>&1 | sed -n 's/^designated => //p'; }

[[ -d "$source" ]] || { echo "入れる .app がありません: $source" >&2; exit 1; }
/usr/bin/codesign --verify --deep --strict "$source" || { echo "署名を確認できません: $source" >&2; exit 1; }
new_req=$(designated "$source")
if [[ -z "$new_req" && "${HISYOCODE_ALLOW_ADHOC:-}" != 1 ]]; then
    echo "仮署名の .app なので入れ替えません。scripts/sign-mac.sh で署名してください（入れ替えると macOS の許可が外れます）" >&2
    exit 1
fi
if [[ -d "$dest" ]]; then
    old_req=$(designated "$dest")
    if [[ -n "$old_req" ]] && ! /usr/bin/codesign --verify --deep --strict -R "=$old_req" "$source" 2>/dev/null; then
        echo "今入っている版と署名が違うので入れ替えません（入れ替えると macOS の許可が外れます）" >&2
        echo "今の版: $old_req" >&2
        echo "新しい版: ${new_req:-仮署名}" >&2
        exit 1
    fi
    [[ -n "$old_req" ]] || echo "今の版は仮署名です。入れ替えたあと、macOS の許可を一度だけ付け直してください" >&2
fi

# 起動中の .app を消すと OS の画面が開かなくなるため、隠しフォルダに残し、使われなくなったら次の入れ替えで消す。
parent=$(dirname "$dest")
stage=$(mktemp -d "$parent/.hisyocode-install-XXXXXX")
trap 'rm -rf "$stage"' EXIT
/usr/bin/ditto "$source" "$stage/hisyocode.app"
/usr/bin/codesign --verify --deep --strict "$stage/hisyocode.app"
parked="$parent/.hisyocode-old"
backup_dir=
if [[ -d "$dest" ]]; then
    mkdir -p "$parked"
    backup_dir=$(mktemp -d "$parked/XXXXXX")
    mv "$dest" "$backup_dir/hisyocode.app"
fi
if ! mv "$stage/hisyocode.app" "$dest"; then
    if [[ -n "$backup_dir" && -d "$backup_dir/hisyocode.app" ]]; then mv "$backup_dir/hisyocode.app" "$dest"; fi
    echo "入れ替えに失敗しました。元の版に戻しました" >&2
    exit 1
fi
shopt -s nullglob
for parked_app in "$parked"/*/hisyocode.app; do
    if [[ -z $(/usr/sbin/lsof -t +D "$parked_app" 2>/dev/null || true) ]]; then
        rm -rf "${parked_app%/hisyocode.app}"
    fi
done
rmdir "$parked" 2>/dev/null || true
installed_req=$(designated "$dest")
if [[ "$installed_req" != "$new_req" ]]; then
    echo "入れ替えたあとの署名が想定と違います: $installed_req" >&2
    exit 1
fi
# 配布用の複製が Spotlight などから起動しないよう、登録を外す。
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -u "$source" >/dev/null 2>&1 || true
# 端末の hisyocode run / say / wait 用に、PATH にある ~/.local/bin から本体へつなぐ。別のファイルがあれば触らない。
bin_dir=${HISYOCODE_BIN_DIR:-$HOME/.local/bin}
link="$bin_dir/hisyocode"
if [[ ! -e "$link" || -L "$link" ]]; then
    mkdir -p "$bin_dir"
    ln -sfn "$dest/Contents/MacOS/hisyocode" "$link"
fi
printf 'install_mac.done dest=%s requirement=%s\n' "$dest" "${installed_req:-adhoc}" >&2
