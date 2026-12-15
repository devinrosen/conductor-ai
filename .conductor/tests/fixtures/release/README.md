# Release workflow fixtures (#3842)

What `test-release.sh` feeds the `release` workflow's scripts to show that two other repos' release
processes fit the base's hooks and `[release]` settings, without copying the workflow. They are not
those repos' real files: their hooks are follow-up issues in each repo.

- `conductor-mobile-ios/`: `release/X.Y.Z` and a GitHub milestone (the defaults), a person tests the
  build on a real iPhone before approving (`check_before_merge`), a version commit that sets only
  `MARKETING_VERSION` (`release-version.sh`, what its `hook-release-version` would run, on the sample
  `project.pbxproj`), and the tag, GitHub release and milestone done by hand after the merge
  (`after_merge`).
- `aperture-live-ios/`: `release/X.Y` (or `X.Y.Z` for a patch), no GitHub milestone (`milestone = ""`:
  its releases are Jira Fix Versions), App Store submission before the merge, and its own merge
  script: `release-merge.wf` replaces the base's, and runs `aperture-merge-release.sh`, which runs
  `scripts/merge-release.py --check` and then `scripts/merge-release.py` (`merge-release.py` here is a
  stub that records its calls).
