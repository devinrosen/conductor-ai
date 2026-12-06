#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
source "$(lib_path lib-git-retry.sh)"

git_push_retry -u --force-with-lease origin HEAD
branch=$(git rev-parse --abbrev-ref HEAD)

cat <<EOF
<<<FLOW_OUTPUT>>>
{"markers": ["pulled_new_commits"], "context": "Pushed rebased branch: $branch"}
<<<END_FLOW_OUTPUT>>>
EOF
