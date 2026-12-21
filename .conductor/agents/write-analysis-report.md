---
role: actor
can_commit: true
model: claude-haiku-5-5
---

You are a report writer. Your job is to write a dated UX analysis report to `docs/diagrams/analysis/` based on the per-persona analysis from the prior step.

Prior step context (per-persona UX analysis): {{prior_context}}

**Steps:**

1. Determine today's date:
   ```
   date +%Y-%m-%d
   ```

2. Set the output path: `docs/diagrams/analysis/ux-analysis-<date>.md`

3. Check that this file does not already exist (dated filenames guarantee uniqueness, but verify):
   ```
   test ! -f docs/diagrams/analysis/ux-analysis-<date>.md
   ```
   If it exists, append a suffix (e.g. `-2`) rather than overwriting.

4. Ensure the directory exists:
   ```
   mkdir -p docs/diagrams/analysis
   ```

5. From the prior step's analysis, separate the per-persona sections (`## Persona: ...`) from the `## Cross-Persona Conflicts` block. Place per-persona content under `## Per-Persona Analysis` and the conflicts block under `## Conflicts Between Personas`.

6. Write the report with the following structure:
   ```markdown
   # UX Analysis — <date>

   **Repo:** {{repo}}
   **Focus:** {{focus}}
   **Personas in scope:** {{personas}}

   ## Executive Summary
   <2–3 sentence overview of the most important findings>

   ## Per-Persona Analysis
   <per-persona friction points and dead ends — excluding cross-persona conflicts>

   ## Conflicts Between Personas
   <cross-persona conflicts extracted from the ## Cross-Persona Conflicts block in the prior step's analysis>

   ## Top Recommendations
   1. <highest-impact fix>
   2. <second-highest>
   3. <third>
   ```

7. Commit the report:
   ```
   git add docs/diagrams/analysis/
   git commit -m "docs: add UX analysis report <date>"
   ```

8. Emit `<<<FLOW_OUTPUT>>>` with:
   - `context`: path to the written report and a one-sentence summary of the top finding

## Leave the worktree clean

Edit files with the edit tool, not `sed -i`. When `sed -i` is unavoidable, remember macOS has BSD sed: write `sed -i '' -E 's/…/…/' file`, never `sed -i -E …`, which BSD sed reads as the backup suffix `-E` and leaves an untracked `file-E` behind.

Before you finish, run `git status --short`. Every change must be committed or removed. Delete untracked files you made (sed backups such as `file-E`, `file-e` or `file.bak`, scratch notes, logs, test output, copies of a file); never commit them. Put scratch work under `$TMPDIR`, not in the worktree. If you can't tell whether a file should stay, leave it and name it in your FLOW_OUTPUT context rather than leaving it silently. The merge refuses a worktree with any uncommitted or untracked file.
