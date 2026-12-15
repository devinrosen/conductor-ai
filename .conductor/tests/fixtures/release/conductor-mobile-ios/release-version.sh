#!/usr/bin/env bash
# The script a conductor-mobile-ios hook-release-version would run (fixture, #3842): sets only
# MARKETING_VERSION in the Xcode project and commits `release: X.Y.Z`. The build number
# (CURRENT_PROJECT_VERSION) stays 1. Idempotent: no commit when the version is already set.
# Env: VERSION, PBXPROJ (default Conductor.xcodeproj/project.pbxproj).
set -euo pipefail
VERSION="${VERSION:?}"
PBXPROJ="${PBXPROJ:-Conductor.xcodeproj/project.pbxproj}"
tmp="${PBXPROJ}.tmp"
sed "s/MARKETING_VERSION = [^;]*;/MARKETING_VERSION = ${VERSION};/" "${PBXPROJ}" > "${tmp}"
mv "${tmp}" "${PBXPROJ}"
if git diff --quiet -- "${PBXPROJ}"; then
  context="MARKETING_VERSION is already ${VERSION}; no commit."
else
  git add -- "${PBXPROJ}"
  git commit -q -m "release: ${VERSION}"
  context="Set MARKETING_VERSION to ${VERSION} and committed release: ${VERSION}."
fi
printf '<<<FLOW_OUTPUT>>>\n{"markers": [], "context": "%s"}\n<<<END_FLOW_OUTPUT>>>\n' "${context}"
