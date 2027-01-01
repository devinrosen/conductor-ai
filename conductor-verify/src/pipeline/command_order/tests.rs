use super::*;

const DOC: &str = "# conductor pipeline\n\n## conductor pipeline verify\n\ntext\n\n## conductor pipeline review-state\n\n### Options\n";

#[test]
fn the_subcommands_are_the_second_level_headings() {
    let subs: Vec<String> = pipeline_subcommands(DOC).into_iter().collect();
    assert_eq!(subs, ["review-state", "verify"]);
    assert!(pipeline_subcommands("# conductor pipeline\n").is_empty());
}

#[test]
fn a_call_is_the_word_pipeline_and_the_subcommand_outside_comments() {
    let text = r#"#!/usr/bin/env bash
# pipeline_conductor pipeline in-comment
  # conductor pipeline indented-comment
source lib-pipeline-conductor.sh
if ! pipeline_conductor pipeline review-body; then
conductor pipeline review-state --format json
exec "${cmd[@]}" pipeline verify ${args[@]+"${args[@]}"}
run(["conductor", "pipeline", "pr-facts", "--input", f])
echo "the pipeline.toml file"
echo "see the pipeline base"
conductor pipeline review-body again
"#;
    assert_eq!(
        script_calls(text),
        ["review-body", "review-state", "verify", "pr-facts", "base"]
    );
}

#[test]
fn the_failure_line_is_the_tickets_text() {
    assert_eq!(
        problem_line("review-body", "submit-review.sh"),
        "pipeline command order: review-body is new in this PR and submit-review.sh already calls it. Merge the command first, and the scripts that call it in a ticket of their own."
    );
}

/// A scratch repo whose `main` has `base_doc` as the CLI reference (none for `None`), then a
/// branch that writes `files`. Returns the dir, the merge base and the changed paths.
fn change(
    base_doc: Option<&str>,
    files: &[(&str, &str)],
) -> (tempfile::TempDir, String, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let write = |rel: &str, text: &str| {
        let p = dir.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    git(&["init", "-q", "-b", "main"]);
    write("README.md", "# r\n");
    write(".conductor/scripts/old.sh", "conductor pipeline verify\n");
    if let Some(d) = base_doc {
        write(CLI_DOC, d);
    }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    for (p, t) in files {
        write(p, t);
    }
    let changed = files.iter().map(|(p, _)| p.to_string()).collect();
    (dir, base, changed)
}

fn with_new(sub: &str) -> String {
    format!("{DOC}\n## conductor pipeline {sub}\n")
}

#[test]
fn a_change_that_adds_a_subcommand_and_calls_it_from_a_script_has_a_problem() {
    let doc = with_new("review-body");
    let (dir, base, changed) = change(
        Some(DOC),
        &[
            (CLI_DOC, doc.as_str()),
            (
                ".conductor/scripts/submit-review.sh",
                "pipeline_conductor pipeline review-body\n",
            ),
        ],
    );
    assert_eq!(
        command_order_problems(dir.path(), &base, &changed),
        Ok(Some(vec![problem_line("review-body", "submit-review.sh")]))
    );
}

#[test]
fn a_change_that_only_adds_a_subcommand_or_only_calls_one_the_base_has_has_none() {
    let doc = with_new("review-body");
    let (dir, base, changed) = change(
        Some(DOC),
        &[(CLI_DOC, doc.as_str()), ("src/x.rs", "fn x() {}\n")],
    );
    assert_eq!(
        command_order_problems(dir.path(), &base, &changed),
        Ok(None)
    );
    let (dir, base, changed) = change(
        Some(DOC),
        &[(
            ".conductor/scripts/a.sh",
            "conductor pipeline review-state\n",
        )],
    );
    assert_eq!(
        command_order_problems(dir.path(), &base, &changed),
        Ok(Some(vec![]))
    );
    // A new subcommand, and a changed script that calls only one the base has.
    let (dir, base, changed) = change(
        Some(DOC),
        &[
            (CLI_DOC, doc.as_str()),
            (
                ".conductor/scripts/a.sh",
                "conductor pipeline verify\n# pipeline review-body\n",
            ),
        ],
    );
    assert_eq!(
        command_order_problems(dir.path(), &base, &changed),
        Ok(Some(vec![]))
    );
}

#[test]
fn a_repo_without_the_cli_reference_gets_no_check() {
    let (dir, base, changed) = change(
        None,
        &[(
            ".conductor/scripts/a.sh",
            "conductor pipeline review-body\n",
        )],
    );
    assert_eq!(
        command_order_problems(dir.path(), &base, &changed),
        Ok(None)
    );
    // Only in the PR: every subcommand would be new, so it isn't read either.
    let doc = with_new("review-body");
    let (dir, base, changed) = change(
        None,
        &[
            (CLI_DOC, doc.as_str()),
            (
                ".conductor/scripts/a.sh",
                "conductor pipeline review-body\n",
            ),
        ],
    );
    assert_eq!(
        command_order_problems(dir.path(), &base, &changed),
        Ok(None)
    );
}
