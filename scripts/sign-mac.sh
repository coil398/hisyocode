#!/usr/bin/env bash
# Sign with the same identity on every local build when one has been configured.
set -euo pipefail
bundle=${1:?Usage: sign-mac.sh /path/to/hisyocode.app}
identity=${HISYOCODE_CODESIGN_IDENTITY:-}
keychain_args=()
local_keychain="$HOME/Library/Keychains/hisyocode-local.keychain-db"
if [[ -z "$identity" && -f "$local_keychain" ]]; then
    login_keychain="$HOME/Library/Keychains/login.keychain-db"
    password=$(/usr/bin/security find-generic-password -a "$(id -un)"         -s com.hisyocode.app.local-signing-keychain -w "$login_keychain")
    /usr/bin/security unlock-keychain -p "$password" "$local_keychain"
    unset password
    trap '/usr/bin/security lock-keychain "$local_keychain"' EXIT
    identity=$(/usr/bin/security find-identity -p codesigning "$local_keychain" |
        awk '/"Hisyocode Local macOS Code Signing"/ { print $2; exit }')
    [[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] || { echo 'hisyocode のローカル署名鍵が見つかりません' >&2; exit 1; }
    keychain_args=(--keychain "$local_keychain")
fi
if [[ -z "$identity" ]]; then
    # 仮署名は中身が変わるたびに識別が変わり、更新のたびにアクセシビリティなどの許可が外れる。黙って仮署名にしない。
    echo '署名鍵がありません。専用鍵を用意するか、仮署名でよければ HISYOCODE_CODESIGN_IDENTITY=- を指定してください（仮署名の版は更新のたびに macOS の許可が外れます）' >&2
    exit 1
fi
if [[ "${#keychain_args[@]}" -gt 0 ]]; then
    /usr/bin/codesign --force --deep --sign "$identity" "${keychain_args[@]}" "$bundle"
else
    /usr/bin/codesign --force --deep --sign "$identity" "$bundle"
fi
/usr/bin/codesign --verify --deep --strict "$bundle"
if [[ "$identity" == - ]]; then
    echo '仮署名しました。この版に入れ替えると macOS の許可が外れます' >&2
fi
printf 'sign_mac.done %s\n' "$(/usr/bin/codesign -d -r- "$bundle" 2>&1 | grep 'designated =>')" >&2
