#!/usr/bin/env bash
# リリースへ配布物と SHA256SUMS を追加する。
set -euo pipefail

merge_checksums() {
    local old_sums=$1 output=$2
    shift 2
    local file basename hash
    local -a files=("$@")
    local -a names=()
    local line old_name
    local tmp

    for file in ${files[@]+"${files[@]}"}; do
        names+=("$(basename "$file")")
    done

    tmp=$(mktemp)
    if [[ -f $old_sums ]]; then
        while IFS= read -r line; do
            old_name=${line#*  }
            [[ $old_name != "$line" ]] || continue
            local replaced=false
            for basename in ${names[@]+"${names[@]}"}; do
                if [[ $old_name == "$basename" ]]; then
                    replaced=true
                    break
                fi
            done
            [[ $replaced == true ]] || printf '%s\n' "$line" >> "$tmp"
        done < "$old_sums"
    fi

    for file in ${files[@]+"${files[@]}"}; do
        basename=$(basename "$file")
        if command -v sha256sum >/dev/null 2>&1; then
            hash=$(sha256sum -- "$file")
        else
            hash=$(shasum -a 256 -- "$file")
        fi
        hash=${hash%% *}
        printf '%s  %s\n' "$hash" "$basename" >> "$tmp"
    done

    LC_ALL=C sort -k2,2 "$tmp" > "$output"
    rm -f "$tmp"
}

main() {
    if (( $# < 2 )); then
        printf '使い方: scripts/release-upload.sh <tag> <file>...\n' >&2
        return 2
    fi

    local tag=$1 repo=${GITHUB_REPOSITORY:-coil398/hisyocode}
    shift
    local -a files=("$@") flags=() required_assets=(
        hisyocode-macos-arm64.zip
        hisyocode-windows-x86_64.zip
        hisyocode-windows-arm64.zip
        hisyocode-linux-x86_64.tar.gz
        hisyocode-linux-arm64.tar.gz
    )
    local sums existing=false asset latest=true
    tmp_dir=''

    printf 'release_upload.start tag=%s files=%s\n' "$tag" "${#files[@]}" >&2
    tmp_dir=$(mktemp -d)
    trap 'rm -rf "$tmp_dir"' EXIT

    if gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
        existing=true
    else
        [[ $tag == *-* ]] && flags+=(--prerelease)
        gh release create "$tag" --repo "$repo" --title "$tag" --generate-notes --latest=false ${flags[@]+"${flags[@]}"}
    fi
    printf 'release_upload.release_created=%s\n' "$([[ $existing == true ]] && printf false || printf true)" >&2

    sums="$tmp_dir/SHA256SUMS"
    local old_sums="$tmp_dir/old-SHA256SUMS"
    local release_assets=''
    if [[ $existing == true ]]; then
        release_assets=$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')
    fi
    if printf '%s\n' "$release_assets" | grep -Fxq SHA256SUMS; then
        gh release download "$tag" --repo "$repo" --pattern SHA256SUMS --dir "$tmp_dir"
        mv "$tmp_dir/SHA256SUMS" "$old_sums"
    fi
    merge_checksums "$old_sums" "$sums" ${files[@]+"${files[@]}"}
    gh release upload "$tag" ${files[@]+"${files[@]}"} "$sums" --repo "$repo" --clobber
    printf 'release_upload.uploaded=%s\n' "$((${#files[@]} + 1))" >&2

    release_assets=$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')
    if [[ $tag != *-* ]]; then
        for asset in "${required_assets[@]}"; do
            if ! printf '%s\n' "$release_assets" | grep -Fxq "$asset"; then
                latest=false
                break
            fi
        done
        if [[ $latest == true ]]; then
            gh release edit "$tag" --repo "$repo" --latest
        fi
    else
        latest=false
    fi
    printf 'release_upload.latest=%s\n' "$latest" >&2
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
