#!/usr/bin/env bash
# Fail if a diff adds lines that look like secrets or match a private deny-list.
# Usage: scripts/guard-diff.sh [git diff args]   (default: --cached)
# Private patterns (one ERE per line) are read from $HISYOCODE_GUARD_DENYLIST,
# default ~/.config/hisyocode-guard/denylist. That file never lives in this repo.
set -euo pipefail
if [ "$#" -eq 0 ]; then
  args=(--cached)
else
  args=("$@")
fi
secret='ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abprs]-[A-Za-z0-9-]+|sk-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|BEGIN [A-Z ]*PRIVATE KEY'
list="${HISYOCODE_GUARD_DENYLIST:-$HOME/.config/hisyocode-guard/denylist}"
pat="$secret"
if [ -f "$list" ]; then
  while IFS= read -r p || [ -n "$p" ]; do
    if [ -n "$p" ]; then
      pat="$pat|$p"
    fi
  done < "$list"
fi
added=$(git diff "${args[@]}" -U0 --no-color | grep -E '^\+' | grep -vE '^\+\+\+ (b/|/dev/null)' || true)
hits=$(printf '%s\n' "$added" | grep -inE "$pat" || true)
if [ -n "$hits" ]; then
  echo "guard: blocked lines:" >&2
  printf '%s\n' "$hits" >&2
  exit 1
fi
echo "guard: clean"
