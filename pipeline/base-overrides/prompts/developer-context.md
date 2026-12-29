## Developer context

This repository describes no developer conventions of its own. A repo overrides this file with its own `.conductor/prompts/developer-context.md`, keeping these headings and filling in each one.

### Conventions to read first

A repo names the file or files to read before writing code (a `CLAUDE.md`, a style guide). Until then: read the repository's `CLAUDE.md`, `CONTRIBUTING.md` or `README.md` if one exists, and follow the style of the surrounding code.

### Commit subjects

A repo gives its commit-subject convention, including any ticket reference. Until then: a conventional commit line, `<type>(<scope>): <imperative summary>`, for example `fix(parser): handle empty input`. Add the ticket reference in the form the repo's recent commits use, if they use one. A commit made to address review findings ends in `(review)`, as the address-reviews brief says.

### Commands not to run

A repo lists the build, test, lint and format commands its agents must not run. Until then: don't run the build, tests, linters or formatters. The verify step runs them as a script, which keeps their output out of your context window. If a plan or ticket lists such commands as a "definition of done", ignore them; verify owns that work. Exception: the fix-verify brief may list check commands from `.conductor/verify.toml`; that agent runs those, as its brief says. Exception: the commands of the plan's `measurements` (a time, a size, a benchmark the PR must show); the implement and take-measurements briefs run those, and only those, after the last code change, as their briefs say.

### Formatting and lint

A repo lists the formatter and linter commands the lint-fix agent may run. Until then: reproduce each failing check with the exact `Command:` the prior context gives for it, don't substitute a broader or narrower command, and use the formatter command a failing check names to fix formatting. Don't run the full build or the test suite.

### Reviews

A repo says how its review is posted (a body-only PR review, inline threads, a marked PR comment). A repo that sets `[review] delivery = "comment"` in `.conductor/pipeline.toml` gets its review as a marked PR issue comment, with earlier ones folded; otherwise it is a formal PR review. Until a repo says more: findings reach you through workflow context, not through GitHub's review-comment API.

### Examples

A repo gives a sample of the "Modified:" line for its FLOW_OUTPUT context. Until then: `Modified: src/parser.rs, src/parser/tests.rs`, with the packages or crates in parentheses if the repo has them.
