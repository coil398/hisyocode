#!/usr/bin/env bash
# 秘密情報の混入を手元で調べる。全ブランチの履歴と、まだコミットしていない変更を gitleaks で見る。
set -euo pipefail
cd "$(dirname "$0")/.."
command -v gitleaks >/dev/null || { echo "gitleaks が無い: https://github.com/gitleaks/gitleaks" >&2; exit 2; }
gitleaks detect --source . --log-opts="--all" --redact --no-banner
gitleaks protect --source . --redact --no-banner
