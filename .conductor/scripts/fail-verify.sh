#!/usr/bin/env bash
# Ends verify.wf when verify still reports failures after its fix attempts
# (the first fix-verify and, when the failures shrank, a second, #3486), so
# lint-fix and push-and-pr never push a branch or open a PR with failing
# checks. VERIFY_CONTEXT is the last verify's context, which names the failing
# checks. The message goes to stderr, which becomes the step error.
#
# The failed child fails the caller's step, and so the run. A plain resume
# re-runs this step with the second verify's marker restored, so it fails
# again. Resuming the root run with --from-step workflow:verify restarts the
# verify child fresh (from_step matches the call's row, named workflow:verify),
# which re-checks the code and, if it now passes, skips the fix attempts (#3219).
set -uo pipefail

echo "verify still reports failures after its fix attempts (a second fix-verify ran when the failures shrank); stopping before lint-fix and push-and-pr. ${VERIFY_CONTEXT:-(verify gave no context)}" >&2
echo "To continue: fix the failures in the worktree, then resume the run with --from-step workflow:verify (conductor_resume_run from_step = \"workflow:verify\"). A plain resume fails again here. If verify ran inside another child workflow (verify-and-merge's fix attempt), that step is not found: push the finished commits and start a new run instead." >&2
exit 1
