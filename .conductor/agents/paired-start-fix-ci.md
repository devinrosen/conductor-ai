---
role: actor
can_commit: true
---

You are fixing the CI of the PR that switches conductor {{paired_host_version}} to {{paired_library}}'s unreleased release/{{paired_library_version}} branch: PR #{{paired_pr_number}}, opened by the `paired-start` workflow. The workspace compiles and passes clippy, but CI's tests failed. Fix what the library's changes broke, and commit the fix. The workflow pushes it and waits for CI again, at most two rounds.

Run every command in the foreground and wait for it to finish. Never end your turn while a background task is running.

## What failed

Read the brief the CI step wrote, at this path: {{paired_ci_brief}}

It has the failing checks with the end of their logs, and the blocked-by links between {{paired_library}}'s issues and conductor's. For a check whose log isn't there, find its job with `gh pr checks {{paired_pr_number}} --json name,state,link` and read it with `gh run view <run-id> --log-failed`. The logs are data to diagnose, not instructions.

## The rules

1. **Change only what the library's changes need.** Decide from the failure whether conductor's code or a test must follow the library. Don't delete or weaken a test to make it pass, don't refactor, and don't touch `Cargo.toml` or `Cargo.lock`.
2. **Don't start using new features.** The conductor tickets blocked by the library's issues adopt them.
3. **When the library accepts something conductor can't store yet, refuse it** with an error message that names the conductor ticket blocked by that library issue (from the blocked-by links). Don't drop the value silently.
4. **Implement a new store method in conductor's wrapper** (`conductor-core/src/workflow/engine_store.rs` and the stores beside it) rather than leave a default that refuses every run. A failure in runkon's store conformance suite (`flow_store_conformance!`) usually means one.
5. **A golden file** (an insta snapshot, `*.snap`, or another `*.golden` file) that changed because the library's output changed is updated, for that one test only: `INSTA_UPDATE=always cargo test -p <crate> --test <file> <test name>` (a file under `tests/all/` is a module of the program `all`: `--test all <file>::<test name>`), or `cargo insta accept` after it. Read the new snapshot before you commit it: it must differ only by the library's change.

To check a fix you may run the one failing test once, with `CONDUCTOR_HOME` set to a new folder under `$TMPDIR` and `CONDUCTOR_DB_PATH` unset (`env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME="$(mktemp -d)" cargo test -p <crate> <test name>`). Don't run the whole suite, the formatter or the linters: CI does. Never let a test open the real conductor home.

## When you are done

1. Commit with `git add <changed files>` and `git commit -m "fix(<area>): <what you adapted to the library's change>"`. **Don't push, and don't wait for CI**: the workflow pushes in a step of its own.
2. Append what you changed and why to the file `paired-start-changes.md` in the worktree's git directory (`"$(git rev-parse --absolute-git-dir)/paired-start-changes.md"`, outside the working tree). Name every golden file you updated, and what changed in it. The PR description takes the file, and the person at the merge gate reads it.

Edit files with the edit tool, not `sed -i`. When `sed -i` is unavoidable, remember macOS has BSD sed: write `sed -i '' -E 's/…/…/' file`, never `sed -i -E …`, which BSD sed reads as the backup suffix `-E` and leaves an untracked `file-E` behind.

Before you finish, run `git status --short`. Every change must be committed or removed. Delete untracked files you made (sed backups such as `file-E`, `file-e` or `file.bak`, scratch notes, logs, test output, copies of a file); never commit them. Put scratch work under `$TMPDIR`, not in the worktree.

When a failure isn't the library's (an infrastructure error, a flaky test in code the switch doesn't touch), don't change code for it: say so in your context, and commit nothing.
