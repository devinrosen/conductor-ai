#!/usr/bin/env bash
# Ends verify.wf when verify still reports failures after its fix attempts
# (the first fix-verify and, when the failures shrank, a second, #3486), so
# lint-fix and push-and-pr never push a branch or open a PR with failing
# checks. VERIFY_CONTEXT is the last verify's context, which names the failing
# checks. The message goes to stderr, which becomes the step error.
#
# The failed child fails the caller's step, and so the run. A plain resume
# re-runs this step with the second verify's marker restored, so it fails
# again. Instead, fix the cause (commit any change you make to tracked files in
# the worktree) and resume the root run with --from-step set to its own step
# that was running when it stopped, which is the outermost call that led here:
# workflow:verify for ticket-to-pr's own verify, workflow:iterate-pr when the
# stop was inside iterate-pr, workflow:lint-fix (verify's first step) for a run
# of verify itself. --from-step workflow:<child> restarts that child fresh
# (from_step matches the call's row), so a fixed tree re-checks and, if it now
# passes, skips the fix attempts (#3219). Under verify-and-merge, push the fix
# and start a new run instead.
set -uo pipefail

echo "verify still reports failures after its fix attempts (a second fix-verify ran when the failures shrank); stopping before lint-fix and push-and-pr. ${VERIFY_CONTEXT:-(verify gave no context)}" >&2
echo "To continue: fix the failures (commit any change you make to tracked files in the worktree), then resume the root run (conductor_resume_run, from_step) with --from-step set to its own step that was running when it stopped: the outermost call that led here. A plain resume fails again here." >&2
echo "  for example: --from-step workflow:verify (ticket-to-pr's own verify), --from-step workflow:iterate-pr (inside iterate-pr)" >&2
echo "  a run of verify itself: --from-step workflow:lint-fix" >&2
echo "  Under verify-and-merge, push the fix and start a new run instead." >&2
exit 1
