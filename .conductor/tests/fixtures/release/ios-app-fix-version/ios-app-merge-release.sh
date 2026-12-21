#!/usr/bin/env bash
# The step of a downstream iOS repo's own release-merge (fixture, #3842): refuses a PR head that isn't
# the approved one, runs its checks (`merge-release.py --check`: MARKETING_VERSION matches the
# branch, main has nothing the branch lacks, no merge commits), then its merge.
# Env: PR_NUMBER, REPO, APPROVED_HEAD, DRY_RUN.
set -euo pipefail
head=$(gh pr view "${PR_NUMBER}" --repo "${REPO}" --json headRefOid -q .headRefOid)
if [ "${head}" != "${APPROVED_HEAD}" ]; then
  echo "FLOW_STOP: release not merged: the PR head is not the approved one" >&2
  exit 1
fi
./scripts/merge-release.py --check
if [ "${DRY_RUN:-}" = "true" ]; then
  echo "[dry run] would run ./scripts/merge-release.py" >&2
else
  ./scripts/merge-release.py
fi
printf '<<<FLOW_OUTPUT>>>\n{"markers": ["merged"], "context": "merged by merge-release.py"}\n<<<END_FLOW_OUTPUT>>>\n'
