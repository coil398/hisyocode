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
    [[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] || { echo 'hisyocodeのローカル署名鍵が見つからない' >&2; exit 1; }
    keychain_args=(--keychain "$local_keychain")
fi
identity=${identity:--}
if [[ "${#keychain_args[@]}" -gt 0 ]]; then
    /usr/bin/codesign --force --deep --sign "$identity" "${keychain_args[@]}" "$bundle"
else
    /usr/bin/codesign --force --deep --sign "$identity" "$bundle"
fi
/usr/bin/codesign --verify --deep --strict "$bundle"
