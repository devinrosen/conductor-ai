use assert_cmd::prelude::*;
use predicates::prelude::*;
use std::process::Command;

use crate::common;
use common::conductor_cmd;
#[cfg(unix)]
use common::output_and_wait_for_all;
use conductor_core::test_helpers::{git_fixture, write_fixture};

#[test]
fn repo_list_empty() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["repo", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No repos registered"));
}

/// The query plan check sees the SQL of the binaries that tests start.
#[test]
fn a_spawned_conductor_records_its_sql() {
    let dir = tempfile::tempdir().unwrap();
    let records = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .env("CONDUCTOR_SQL_RECORD_DIR", records.path())
        .args(["repo", "list"])
        .assert()
        .success();
    let sql: String = std::fs::read_dir(records.path())
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(sql.contains("FROM repos"), "{sql}");
}

#[test]
fn repo_register_and_list() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();

    // Register a repo using a fake remote URL and an existing checkout dir
    conductor_cmd(dir.path())
        .args(["repo", "register", "https://github.com/example/myrepo.git"])
        .arg("--local-path")
        .arg(checkout.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("myrepo"));

    // A follow-up list should show the registered repo
    conductor_cmd(dir.path())
        .args(["repo", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("myrepo"));
}

/// `repo unregister` refuses a repo with a queued ticket, with exit 38 and the words the MCP
/// tool gives too; once the item is finished the repo goes, and the command says what went with
/// it (#4586).
#[test]
fn repo_unregister_refuses_a_repo_in_use_and_says_what_it_deleted() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .args(["repo", "register", "https://github.com/example/myrepo.git"])
        .arg("--local-path")
        .arg(checkout.path())
        .assert()
        .success();
    let item = {
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        let repo_id: String = conn
            .query_row("SELECT id FROM repos WHERE slug = 'myrepo'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conductor_core::queue::insert_item(&conn, &repo_id, "41")
    };

    conductor_cmd(home.path())
        .args(["repo", "unregister", "myrepo"])
        .assert()
        .code(38)
        .stderr(predicate::str::contains(
            "Error: myrepo is in use: queue item myrepo#41 (pending). Let them finish or cancel \
             them, then remove the repo.",
        ));
    conductor_cmd(home.path())
        .args(["repo", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("myrepo"));

    {
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        conductor_core::queue::edit_item(&conn, &item, |i| {
            i.state = conductor_core::queue::QueueState::Merged;
        })
        .unwrap();
    }
    conductor_cmd(home.path())
        .args(["repo", "unregister", "myrepo"])
        .assert()
        .success()
        .stdout(predicate::str::diff(
            "Unregistered repo: myrepo\nDeleted with it: 1 tickets, 0 worktree records, 0 \
             workflow runs, 0 agent runs. The folder on disk stays.\n",
        ));
    repo_list_is_empty(home.path());
}

fn repo_list_is_empty(home: &std::path::Path) {
    conductor_cmd(home)
        .args(["repo", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No repos registered"));
}

#[test]
fn repo_register_checkout_path_uses_it_as_local_path() {
    let home = tempfile::tempdir().unwrap();
    let co = tempfile::tempdir().unwrap();
    conductor_core::test_helpers::checkout_with_origin(
        co.path(),
        "https://github.com/example/qtest.git",
    );
    let canon = std::fs::canonicalize(co.path()).unwrap();
    conductor_cmd(home.path())
        .args(["repo", "register"])
        .arg(co.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("qtest"))
        .stdout(predicate::str::contains(
            "https://github.com/example/qtest.git",
        ))
        .stdout(predicate::str::contains(
            canon.to_string_lossy().to_string(),
        ));
}

#[test]
fn repo_register_checkout_without_origin_refuses() {
    let home = tempfile::tempdir().unwrap();
    let co = tempfile::tempdir().unwrap();
    conductor_core::test_helpers::git_fixture(co.path(), &["init", "-q"]);
    conductor_cmd(home.path())
        .args(["repo", "register"])
        .arg(co.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("--local-path"));
    repo_list_is_empty(home.path());
}

#[test]
fn repo_register_url_clones_into_derived_path() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let bare = conductor_core::test_helpers::bare_remote_with_commit(src.path(), "proj");
    conductor_cmd(home.path())
        .args(["repo", "register"])
        .arg(&bare)
        .assert()
        .success()
        .stdout(predicate::str::contains("proj"));
    assert!(home.path().join("workspaces/proj/main/.git").exists());
}

#[test]
fn repo_register_unreachable_url_records_nothing() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let missing = src.path().join("nope.git");
    conductor_cmd(home.path())
        .args(["repo", "register"])
        .arg(&missing)
        .assert()
        .failure();
    repo_list_is_empty(home.path());
}

#[test]
fn repo_register_missing_local_path_refuses() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .args(["repo", "register", "https://github.com/example/myrepo.git"])
        .arg("--local-path")
        .arg(src.path().join("absent"))
        .assert()
        .failure();
    repo_list_is_empty(home.path());
}

#[test]
fn worktree_list_empty() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["worktree", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No worktrees"));
}

#[test]
fn ticket_list_empty() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["tickets", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No tickets"));
}

#[test]
fn invalid_subcommand_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["foobar"])
        .assert()
        .failure();
}

/// Register repo `proj` from a local bare remote (cloned into
/// `home/workspaces/proj/main`) and give it ticket #42. Returns the ticket's ULID.
#[cfg(unix)]
fn register_repo_with_ticket(home: &std::path::Path, src: &std::path::Path) -> String {
    let bare = conductor_core::test_helpers::bare_remote_with_commit(src, "proj");
    conductor_cmd(home)
        .args(["repo", "register"])
        .arg(&bare)
        .assert()
        .success();
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let config = conductor_core::config::Config::default();
    let repo = conductor_core::repo::RepoManager::new(&conn, &config)
        .get_by_slug("proj")
        .unwrap();
    let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
    syncer
        .upsert_tickets(
            &repo.id,
            &[conductor_core::test_helpers::make_ticket("42", "Issue 42")],
        )
        .unwrap();
    syncer.get_by_source_id(&repo.id, "42").unwrap().id
}

#[cfg(unix)]
fn local_branch_exists(checkout: &std::path::Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .output()
        .unwrap()
        .status
        .success()
}

/// `worktree create --ticket <issue number>` links the ticket's ULID (#3712).
#[cfg(unix)]
#[test]
fn worktree_create_links_ticket_by_issue_number() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let ulid = register_repo_with_ticket(home.path(), src.path());

    conductor_cmd(home.path())
        .args([
            "worktree", "create", "proj", "fix-42-x", "--from", "main", "--ticket", "42",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Created worktree: fix-42-x"));

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let linked: Option<String> = conn
        .query_row(
            "SELECT ticket_id FROM worktrees WHERE slug = 'fix-42-x'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(linked.as_deref(), Some(ulid.as_str()));
    assert!(home.path().join("workspaces/proj/fix-42-x").exists());
}

/// An unknown `--ticket` fails before any git change: no branch, no directory (#3712).
#[cfg(unix)]
#[test]
fn worktree_create_unknown_ticket_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    register_repo_with_ticket(home.path(), src.path());

    conductor_cmd(home.path())
        .args([
            "worktree",
            "create",
            "proj",
            "fix-999-x",
            "--from",
            "main",
            "--ticket",
            "999",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no ticket 999 in proj"))
        .stderr(predicate::str::contains("conductor tickets sync proj"));

    let checkout = home.path().join("workspaces/proj/main");
    assert!(!local_branch_exists(&checkout, "fix/999-x"));
    assert!(!home.path().join("workspaces/proj/fix-999-x").exists());
}

/// Register `proj` with PR #7 on branch `feature/pr-thing`, and put a `gh` in `stub` that
/// answers `pr view` with it.
#[cfg(unix)]
fn register_repo_with_pr(home: &std::path::Path, src: &std::path::Path, stub: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    register_repo_with_ticket(home, src);
    let bare = src.join("proj.git");
    git_fixture(&bare, &["branch", "feature/pr-thing", "main"]);
    let gh = stub.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\ncase \"$1 $2\" in\n  \"pr view\") echo 'feature/pr-thing|main|example/proj|false' ;;\n  *) echo '[]' ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// With `--from-pr` the branch comes from the PR, so git never checks the name (#3793).
#[cfg(unix)]
#[test]
fn worktree_create_from_pr_refuses_a_name_that_leaves_the_workspace() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    register_repo_with_pr(home.path(), src.path(), stub.path());

    let mut cmd = Command::cargo_bin("conductor").unwrap();
    common::apply_fixed_env(&mut cmd, home.path(), &[stub.path()])
        .args(["worktree", "create", "proj", "x/../../../y"])
        .args(["--from-pr", "7"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("use \"x-y\""));

    // Where `workspaces/proj/feat-x/../../../y` resolves to.
    assert!(!home.path().join("y").exists());
    let workspace: Vec<_> = std::fs::read_dir(home.path().join("workspaces/proj"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(workspace, ["main"]);
    let checkout = home.path().join("workspaces/proj/main");
    assert!(!local_branch_exists(&checkout, "feature/pr-thing"));
}

/// Only the worktree's name may not contain `/`; the PR's branch may (#3793).
#[cfg(unix)]
#[test]
fn worktree_create_from_pr_accepts_a_branch_with_a_slash() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    register_repo_with_pr(home.path(), src.path(), stub.path());

    let mut cmd = Command::cargo_bin("conductor").unwrap();
    common::apply_fixed_env(&mut cmd, home.path(), &[stub.path()])
        .args(["worktree", "create", "proj", "pr-7-thing"])
        .args(["--from-pr", "7"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Created worktree: feat-pr-7-thing (feature/pr-thing)",
        ));
    assert!(home.path().join("workspaces/proj/feat-pr-7-thing").exists());
}

/// `worktree delete` without a terminal (#4827): a worktree with work is refused with exit 39 and
/// the `--discard-work` wording, and stays; `--discard-work` deletes it; one without work is
/// deleted without a question.
#[cfg(unix)]
#[test]
fn worktree_delete_refuses_unsaved_work_without_a_terminal_unless_discard_work() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    register_repo_with_ticket(home.path(), src.path());
    for name in ["feat-x", "feat-y"] {
        conductor_cmd(home.path())
            .args(["worktree", "create", "proj", name, "--from", "main"])
            .assert()
            .success();
    }
    let folder = home.path().join("workspaces/proj/feat-x");
    write_fixture(&folder, "notes.txt", "draft");
    git_fixture(
        &folder,
        &["commit", "-q", "--allow-empty", "-m", "try another parser"],
    );

    // stdin is no terminal here: the command never waits for an answer.
    conductor_cmd(home.path())
        .args(["worktree", "delete", "proj", "feat-x"])
        .assert()
        .code(39)
        .stderr(predicate::str::contains(
            "Error: feat-x has 1 uncommitted file and 1 commit that is on no remote. Push or \
             save them, or delete it with --discard-work.",
        ))
        .stderr(predicate::str::contains("[y/N]").not());
    assert!(folder.exists());
    assert!(local_branch_exists(
        &home.path().join("workspaces/proj/main"),
        "feat/x"
    ));

    conductor_cmd(home.path())
        .args(["worktree", "delete", "proj", "feat-x", "--discard-work"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Worktree feat-x marked as abandoned ✓",
        ));
    assert!(!folder.exists());

    conductor_cmd(home.path())
        .args(["worktree", "delete", "proj", "feat-y"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Worktree feat-y marked as abandoned ✓",
        ))
        .stderr(predicate::str::contains("[y/N]").not());

    // Deleted already: refused, also with --discard-work.
    conductor_cmd(home.path())
        .args(["worktree", "delete", "proj", "feat-y", "--discard-work"])
        .assert()
        .code(39)
        .stderr(predicate::str::contains(
            "Error: feat-y is abandoned already: there is nothing to delete.",
        ));
}

#[test]
fn worktree_create_stack_rejects_empty_tickets() {
    let dir = tempfile::tempdir().unwrap();
    // Omitting --tickets produces an empty vec and triggers the "at least one ticket" guard
    conductor_cmd(dir.path())
        .args([
            "worktree",
            "create-stack",
            "some-repo",
            "--root-branch",
            "main",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("at least one ticket"));
}

#[test]
fn worktree_create_stack_fails_on_unknown_repo() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args([
            "worktree",
            "create-stack",
            "nonexistent-repo",
            "--root-branch",
            "main",
            "--tickets",
            "123",
        ])
        .assert()
        .failure();
}

#[test]
fn workflow_review_show_unknown_run_fails() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["workflow", "review-show", "01HXXXXXXXXXXXXXXXXXXXXXXX"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not found"));
}

#[test]
fn workflow_review_show_needs_a_selector() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["workflow", "review-show"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("run id"));
}

#[test]
fn workflow_validate_requires_name_or_all() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "either <NAME>, --all or --templates must be provided",
        ));
}

#[test]
fn workflow_validate_all_no_workflows_found() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("No workflow files found"));
}

#[test]
fn workflow_validate_unknown_gate_type_fails() {
    let dir = tempfile::tempdir().unwrap();
    let wf_dir = dir.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(
        wf_dir.join("gated.wf"),
        "workflow gated {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  gate bogus_gate {\n    prompt = \"ok?\"\n    timeout = \"1h\"\n    on_timeout = fail\n  }\n}\n",
    )
    .unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("bogus_gate"));
}

/// From runkon 0.14.0-alpha a block key the engine doesn't read is a parse error, so a
/// typo or a key from a newer engine fails validation instead of being dropped (#3744).
#[test]
fn workflow_validate_unknown_block_key_fails_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    let wf_dir = dir.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(
        wf_dir.join("gated.wf"),
        "workflow gated {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  gate human_approval {\n    prompt = \"ok?\"\n    on_rejekt = continue\n  }\n}\n",
    )
    .unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "unknown option `on_rejekt` on a human_approval gate",
        ))
        .stdout(predicate::str::contains("on_reject"));
}

/// An optional hook that no layer fills passes validation and is listed as info (#3544).
#[test]
fn workflow_validate_lists_an_unfilled_hook_as_info() {
    let dir = tempfile::tempdir().unwrap();
    let wf_dir = dir.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(
        wf_dir.join("hooked.wf"),
        "workflow hooked {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call workflow hook-after-pr { optional = true }\n}\n",
    )
    .unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "hooked",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  hooked"))
        .stdout(predicate::str::contains("info:"))
        .stdout(predicate::str::contains("hook-after-pr"));
}

#[test]
fn workflow_validate_templates_pass() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--templates",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  template:ticket-to-pr"));
}

/// Create a temp dir with a valid `hello` workflow + script fixture.
fn setup_valid_workflow_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let wf_dir = dir.path().join(".conductor").join("workflows");
    let scripts_dir = dir.path().join(".conductor").join("scripts");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::create_dir_all(&scripts_dir).unwrap();
    let script = scripts_dir.join("greet.sh");
    std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        wf_dir.join("hello.wf"),
        "workflow hello {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  script greet {\n    run = \".conductor/scripts/greet.sh\"\n  }\n}\n",
    )
    .unwrap();
    dir
}

#[test]
fn workflow_validate_all_pass() {
    let dir = setup_valid_workflow_fixture();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  hello"));
}

/// #3470: a static validate never creates the database.
#[test]
fn workflow_validate_static_without_database_creates_none() {
    let fixture = setup_valid_workflow_fixture();
    let home = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--templates",
            "--path",
            fixture.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  hello"));
    assert!(!home.path().join("conductor.db").exists());
}

/// #3470: a static validate leaves an older or newer database as it found it.
#[test]
fn workflow_validate_static_leaves_database_untouched() {
    let fixture = setup_valid_workflow_fixture();
    let home = tempfile::tempdir().unwrap();
    // Any database command creates and migrates the home database.
    conductor_cmd(home.path())
        .args(["repo", "list"])
        .assert()
        .success();
    let db = home.path().join("conductor.db");
    let version = |db: &std::path::Path| -> i64 {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let current = version(&db);
    for set_to in [current - 1, current + 1] {
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.pragma_update(None, "journal_mode", "delete").unwrap();
            conn.execute(
                "UPDATE _conductor_meta SET value = ?1 WHERE key = 'schema_version'",
                [set_to.to_string()],
            )
            .unwrap();
        }
        let before = std::fs::read(&db).unwrap();
        conductor_cmd(home.path())
            .args([
                "workflow",
                "validate",
                "--all",
                "--templates",
                "--path",
                fixture.path().to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("PASS  hello"));
        assert_eq!(version(&db), set_to);
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }
}

/// The schema versions of the database at `db`: conductor's and each runkon store's.
fn schema_versions(db: &std::path::Path) -> Vec<(String, Option<i64>)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut out = vec![(
        "conductor".to_string(),
        conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .ok(),
    )];
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name GLOB 'runkon_*_schema_versions' ORDER BY name",
        )
        .unwrap();
    let tables: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|t| t.unwrap())
        .collect();
    for t in tables {
        let v = conn
            .query_row(&format!("SELECT MAX(version) FROM \"{t}\""), [], |r| {
                r.get(0)
            })
            .unwrap();
        out.push((t, v));
    }
    out
}

/// #4752: the queue's build of a base branch answers the `conductor pipeline` subcommands the
/// scripts call, and that build may have a newer schema than the real database. So each of them
/// leaves a database one schema version older than the binary as it found it: conductor's and
/// the runkon stores' versions, and the file's bytes. `bump` and `smoke`, which migrate, are
/// called by no script.
#[cfg(unix)]
#[test]
fn pipeline_subcommands_the_scripts_call_leave_the_schema_version_alone() {
    use conductor_core::pipeline::command_order::{pipeline_subcommands, script_calls, CLI_DOC};
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let known = pipeline_subcommands(&std::fs::read_to_string(root.join(CLI_DOC)).unwrap());
    let mut called: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(root.join(".conductor/scripts")).unwrap() {
        let path = entry.unwrap().path();
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for sub in script_calls(&text) {
            if known.contains(&sub) && !called.contains(&sub) {
                called.push(sub);
            }
        }
    }
    called.sort();
    assert!(
        called.len() > 10,
        "the scan found the scripts' calls: {called:?}"
    );
    for migrates in ["bump", "smoke"] {
        assert!(
            !called.iter().any(|s| s == migrates),
            "a script calls `pipeline {migrates}`, which opens the database for writing"
        );
    }

    let home = tempfile::tempdir().unwrap();
    for args in [&["repo", "list"][..], &["queue", "status"][..]] {
        let _ = conductor_cmd(home.path())
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
    }
    let db = home.path().join("conductor.db");
    {
        // The binary is the newer build: every version one older than it knows.
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "journal_mode", "delete").unwrap();
        conn.execute(
            "UPDATE _conductor_meta SET value = CAST(CAST(value AS INTEGER) - 1 AS TEXT) \
             WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        for (table, _) in schema_versions(&db).into_iter().skip(1) {
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |r| {
                    r.get(0)
                })
                .unwrap();
            if rows > 1 {
                conn.execute(
                    &format!(
                        "DELETE FROM \"{table}\" WHERE version = (SELECT MAX(version) FROM \"{table}\")"
                    ),
                    [],
                )
                .unwrap();
            }
        }
    }
    let versions = schema_versions(&db);
    let bytes = std::fs::read(&db).unwrap();
    let work = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(work.path())
        .status()
        .unwrap()
        .success());
    for sub in &called {
        // What runs a check runs only its plan or its summary here.
        let extra: &[&str] = match sub.as_str() {
            "verify" => &["--summary"],
            "acceptance-checks" => &["--part", "checks", "--list"],
            _ => &[],
        };
        let mut cmd = conductor_cmd(home.path());
        cmd.current_dir(work.path())
            .env("PRIOR_CONTEXTS", "[]")
            .args(["pipeline", sub.as_str()])
            .args(extra);
        let out = output_and_wait_for_all(cmd, std::time::Duration::from_secs(120));
        assert_eq!(
            schema_versions(&db),
            versions,
            "`pipeline {sub}` changed a schema version: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            std::fs::read(&db).unwrap() == bytes,
            "`pipeline {sub}` changed the database: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn workflow_diagram_draws_a_file_as_mermaid_and_json() {
    let fixture = setup_valid_workflow_fixture();
    let home = tempfile::tempdir().unwrap();
    let file = fixture.path().join(".conductor/workflows/hello.wf");
    conductor_cmd(home.path())
        .current_dir(fixture.path())
        .args(["workflow", "diagram", "--file"])
        .arg(&file)
        .assert()
        .success()
        .stdout(predicate::str::starts_with("flowchart TD"))
        .stdout(predicate::str::contains("greet"));
    let out = conductor_cmd(home.path())
        .current_dir(fixture.path())
        .args(["workflow", "diagram", "--format", "json", "--file"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let graph: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(graph["name"], "hello");
    // It only reads: no database is created.
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn workflow_diagram_fails_on_a_file_that_does_not_parse() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = dir.path().join("broken.wf");
    std::fs::write(&file, "workflow broken { not valid").unwrap();
    conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["workflow", "diagram", "--file"])
        .arg(&file)
        .assert()
        .failure()
        .stderr(predicate::str::contains("broken"));
}

#[test]
fn workflow_diagram_by_name_and_an_unknown_name() {
    let fixture = setup_valid_workflow_fixture();
    let home = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .args(["repo", "register", "https://github.com/example/myrepo.git"])
        .arg("--local-path")
        .arg(fixture.path())
        .assert()
        .success();
    conductor_cmd(home.path())
        .args(["workflow", "diagram", "hello", "myrepo"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("flowchart TD"));
    conductor_cmd(home.path())
        .args(["workflow", "diagram", "no-such-workflow", "myrepo"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no-such-workflow"));
}

#[test]
fn workflow_validate_single_pass() {
    let dir = setup_valid_workflow_fixture();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "hello",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  hello"));
}

#[test]
fn workflow_validate_fail_missing_agent() {
    let dir = tempfile::tempdir().unwrap();
    let wf_dir = dir.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    std::fs::write(
        wf_dir.join("bad.wf"),
        "workflow bad {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call nonexistent-agent {}\n}\n",
    )
    .unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "bad",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("FAIL  bad"))
        .stdout(predicate::str::contains("missing agent"));
}

#[test]
fn workflow_validate_all_failure_exit_code_and_summary() {
    let dir = setup_valid_workflow_fixture();
    // Add a second workflow that references a missing agent.
    let wf_dir = dir.path().join(".conductor").join("workflows");
    std::fs::write(
        wf_dir.join("broken.wf"),
        "workflow broken {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call nonexistent-agent {}\n}\n",
    )
    .unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("FAIL  broken"))
        .stdout(predicate::str::contains("1/2 workflow(s) passed"));
}

#[test]
fn workflow_validate_all_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    let wf_dir = dir.path().join(".conductor").join("workflows");
    std::fs::create_dir_all(&wf_dir).unwrap();
    // Write an unparseable workflow file.
    std::fs::write(wf_dir.join("garbage.wf"), "this is not valid syntax {{{\n").unwrap();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("FAIL"));
}

/// Register `wt_dir` as repo `r` with an active worktree `wt` in the isolated
/// database under `home`, so `workflow run hello r wt` can resolve its target.
#[cfg(unix)]
fn register_worktree_fixture(home: &std::path::Path, wt_dir: &std::path::Path) {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let config = conductor_core::config::Config::default();
    let wt_path = wt_dir.to_str().unwrap();
    let repo = conductor_core::repo::RepoManager::new(&conn, &config)
        .register("r", wt_path, "https://github.com/example/r.git", None)
        .unwrap();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
         VALUES (?1, ?2, 'wt', 'feat/wt', ?3, 'active', '2026-01-01T00:00:00Z')",
        rusqlite::params![conductor_core::new_id(), repo.id, wt_path],
    )
    .unwrap();
}

/// The `hello` fixture plus workflow `needs-ticket`, which declares `ticket_id
/// required`, registered as repo `r` with worktree `wt` (see
/// [`register_worktree_fixture`]) and tickets #7 and #8. The repo gets a
/// non-GitHub remote, so a run never calls `gh`. When `linked`, `wt` is linked to
/// #7. Returns the fixture and the ULIDs of #7 and #8.
#[cfg(unix)]
fn needs_ticket_fixture(
    home: &std::path::Path,
    linked: bool,
) -> (tempfile::TempDir, String, String) {
    let dir = setup_valid_workflow_fixture();
    std::fs::write(
        dir.path().join(".conductor/workflows/needs-ticket.wf"),
        "workflow needs-ticket {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  inputs {\n    ticket_id required\n  }\n  script greet {\n    run = \".conductor/scripts/greet.sh\"\n  }\n}\n",
    )
    .unwrap();
    register_worktree_fixture(home, dir.path());
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    conn.execute(
        "UPDATE repos SET remote_url = '/tmp/not-github.git' WHERE slug = 'r'",
        [],
    )
    .unwrap();
    let repo =
        conductor_core::repo::RepoManager::new(&conn, &conductor_core::config::Config::default())
            .get_by_slug("r")
            .unwrap();
    let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
    syncer
        .upsert_tickets(
            &repo.id,
            &[
                conductor_core::test_helpers::make_ticket("7", "Issue 7"),
                conductor_core::test_helpers::make_ticket("8", "Issue 8"),
            ],
        )
        .unwrap();
    let t7 = syncer.get_by_source_id(&repo.id, "7").unwrap().id;
    let t8 = syncer.get_by_source_id(&repo.id, "8").unwrap().id;
    if linked {
        conn.execute(
            "UPDATE worktrees SET ticket_id = ?1 WHERE slug = 'wt'",
            [&t7],
        )
        .unwrap();
    }
    (dir, t7, t8)
}

/// The stored `ticket_id` input and `ticket_id` column of run `run_id`.
#[cfg(unix)]
fn run_ticket_ids(home: &std::path::Path, run_id: &str) -> (Option<String>, Option<String>) {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let (inputs, column): (String, Option<String>) = conn
        .query_row(
            "SELECT inputs, ticket_id FROM workflow_runs WHERE id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let inputs: serde_json::Value = serde_json::from_str(&inputs).unwrap();
    (inputs["ticket_id"].as_str().map(str::to_string), column)
}

/// #3971: a run on a worktree linked to a ticket fills a required `ticket_id`
/// input from it, as smokes do.
#[cfg(unix)]
#[test]
fn workflow_run_fills_ticket_id_input_from_the_linked_worktree() {
    let home = tempfile::tempdir().unwrap();
    let (_dir, t7, _t8) = needs_ticket_fixture(home.path(), true);

    let (code, run_id, summary) = run_wait_json(home.path(), &["needs-ticket", "r", "wt"]);
    assert_eq!(code, Some(0), "summary: {summary}");
    assert_eq!(summary["outcome"], "completed");
    let (input, column) = run_ticket_ids(home.path(), &run_id);
    assert_eq!(input.as_deref(), Some(t7.as_str()));
    assert_eq!(column.as_deref(), Some(t7.as_str()));
}

/// #3971: a `--workflow-run` launch fills `ticket_id` from the linked ticket of the
/// prior run's worktree.
#[cfg(unix)]
#[test]
fn workflow_run_targeting_a_prior_run_fills_ticket_id_input() {
    let home = tempfile::tempdir().unwrap();
    let (_dir, t7, _t8) = needs_ticket_fixture(home.path(), true);
    let (_code, prior_id, _summary) = run_wait_json(home.path(), &["needs-ticket", "r", "wt"]);

    let (code, run_id, summary) =
        run_wait_json(home.path(), &["needs-ticket", "--workflow-run", &prior_id]);
    assert_eq!(code, Some(0), "summary: {summary}");
    assert_eq!(summary["outcome"], "completed");
    let (input, column) = run_ticket_ids(home.path(), &run_id);
    assert_eq!(input.as_deref(), Some(t7.as_str()));
    assert_eq!(column.as_deref(), Some(t7.as_str()));
}

/// #3971: an explicit `ticket_id` input naming the linked ticket still runs.
#[cfg(unix)]
#[test]
fn workflow_run_accepts_a_ticket_id_input_matching_the_linked_ticket() {
    let home = tempfile::tempdir().unwrap();
    let (_dir, t7, _t8) = needs_ticket_fixture(home.path(), true);

    let (code, run_id, summary) = run_wait_json(
        home.path(),
        &["needs-ticket", "r", "wt", "--input", "ticket_id=7"],
    );
    assert_eq!(code, Some(0), "summary: {summary}");
    assert_eq!(summary["outcome"], "completed");
    let (_input, column) = run_ticket_ids(home.path(), &run_id);
    assert_eq!(column.as_deref(), Some(t7.as_str()));
}

/// #3971 keeps #3953: an explicit `ticket_id` input naming another ticket than the
/// linked one is refused before any run row exists.
#[cfg(unix)]
#[test]
fn workflow_run_refuses_a_ticket_id_input_naming_another_ticket() {
    let home = tempfile::tempdir().unwrap();
    let (_dir, _t7, _t8) = needs_ticket_fixture(home.path(), true);

    conductor_cmd(home.path())
        .args(["workflow", "run", "needs-ticket", "r", "wt"])
        .args(["--input", "ticket_id=8"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("r#8"))
        .stderr(predicate::str::contains("r#7"));
    assert_eq!(workflow_run_count(home.path()), 0);
}

/// #3971: a worktree with no linked ticket still needs the `ticket_id` input.
#[cfg(unix)]
#[test]
fn workflow_run_on_an_unlinked_worktree_still_requires_ticket_id() {
    let home = tempfile::tempdir().unwrap();
    let (_dir, _t7, _t8) = needs_ticket_fixture(home.path(), false);

    conductor_cmd(home.path())
        .args(["workflow", "run", "needs-ticket", "r", "wt"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Missing required input: 'ticket_id'",
        ));
    assert_eq!(workflow_run_count(home.path()), 0);
}

/// `workflow run --background` starts the workflow in a separate, re-executed
/// process, prints only the run ID, and the run completes.
///
/// This covers the re-exec path from #3051 end to end. It does not reproduce the
/// original "locking protocol" failure (a forked child reusing the parent's
/// SQLite WAL state), which needed several long-running conductor processes
/// sharing the WAL and did not show up with an in-test writer.
///
/// The background tests wait for the detached process as well, before `home` is
/// removed: it still uses the database after the command returns (#4431).
#[cfg(unix)]
#[test]
fn workflow_run_background_prints_run_id_and_completes() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    let mut cmd = conductor_cmd(home.path());
    cmd.args(["workflow", "run", "hello", "r", "wt", "--background"]);
    let out = output_and_wait_for_all(cmd, BACKGROUND_TIMEOUT);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run_id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert_eq!(
        run_id.len(),
        26,
        "stdout must be just the run ID, got {run_id:?}"
    );

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        let status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = ?1",
                [&run_id],
                |r| r.get(0),
            )
            .unwrap();
        if !matches!(status.as_str(), "pending" | "running") || std::time::Instant::now() > deadline
        {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert_eq!(status, "completed");
}

/// How long the background tests wait for the run's detached process to end.
#[cfg(unix)]
const BACKGROUND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// `workflow run` accepts a worktree path as the target.
#[cfg(unix)]
#[test]
fn workflow_run_background_accepts_a_worktree_path() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    let mut cmd = conductor_cmd(home.path());
    cmd.args([
        "workflow",
        "run",
        "hello",
        "r",
        wt.path().to_str().unwrap(),
        "--background",
    ]);
    let out = output_and_wait_for_all(cmd, BACKGROUND_TIMEOUT);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim().len(), 26);
}

/// `workflow runs` resolves a worktree path target; an unknown path names the expected form.
#[cfg(unix)]
#[test]
fn workflow_runs_resolves_a_worktree_path() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    conductor_cmd(home.path())
        .args(["workflow", "runs", "r", wt.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("No workflow runs found."));
    conductor_cmd(home.path())
        .args(["workflow", "runs", "r", "/no/such/path"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("pass a worktree slug"));
}

/// An unknown worktree is reported with its cause, not as a silent child exit.
#[cfg(unix)]
#[test]
fn workflow_run_background_reports_unknown_worktree() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    let mut cmd = conductor_cmd(home.path());
    cmd.args([
        "workflow",
        "run",
        "hello",
        "r",
        "no-such-wt",
        "--background",
    ]);
    output_and_wait_for_all(cmd, BACKGROUND_TIMEOUT)
        .assert()
        .failure()
        .stderr(predicate::str::contains("worktree not found"))
        .stderr(predicate::str::contains("pass a worktree slug"));
}

/// Add workflow `name` to the `hello` fixture: one script step running `script`,
/// followed by `extra` (more workflow body lines).
#[cfg(unix)]
fn add_fixture_workflow(dir: &std::path::Path, name: &str, script: &str, extra: &str) {
    use std::os::unix::fs::PermissionsExt;
    let script_path = dir.join(".conductor/scripts").join(format!("{name}.sh"));
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join(".conductor/workflows").join(format!("{name}.wf")),
        format!(
            "workflow {name} {{\n  meta {{\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  script step-one {{\n    run = \".conductor/scripts/{name}.sh\"\n  }}\n{extra}}}\n"
        ),
    )
    .unwrap();
}

/// `workflow run … --wait --json`: the exit code, the run ID from the first
/// stdout line, and the `wait --json` summary that follows it.
#[cfg(unix)]
fn run_wait_json(
    home: &std::path::Path,
    args: &[&str],
) -> (Option<i32>, String, serde_json::Value) {
    run_wait_json_with(conductor_cmd(home), args)
}

/// [`run_wait_json`] with a `conductor` command the caller prepared.
#[cfg(unix)]
fn run_wait_json_with(mut cmd: Command, args: &[&str]) -> (Option<i32>, String, serde_json::Value) {
    let out = cmd
        .args(["workflow", "run"])
        .args(args)
        .args(["--wait", "--json", "--timeout", "120"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let (first, rest) = stdout.split_once('\n').unwrap_or_else(|| {
        panic!(
            "no run ID line; stdout: {stdout:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let id_line: serde_json::Value = serde_json::from_str(first)
        .unwrap_or_else(|e| panic!("first line {first:?} is not JSON: {e}"));
    let run_id = id_line["run_id"].as_str().unwrap().to_string();
    assert_eq!(run_id.len(), 26, "got {first:?}");
    let summary: serde_json::Value = serde_json::from_str(rest)
        .unwrap_or_else(|e| panic!("the rest {rest:?} is not the wait summary: {e}"));
    assert_eq!(summary["run_id"], run_id.as_str());
    (out.status.code(), run_id, summary)
}

/// The worktree a run targets (`workflow_runs.worktree_id`), and the id of the
/// registered worktree `slug`.
#[cfg(unix)]
fn run_and_wt_ids(home: &std::path::Path, run_id: &str, slug: &str) -> (Option<String>, String) {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let run_wt: Option<String> = conn
        .query_row(
            "SELECT worktree_id FROM workflow_runs WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .unwrap();
    let wt_id: String = conn
        .query_row("SELECT id FROM worktrees WHERE slug = ?1", [slug], |r| {
            r.get(0)
        })
        .unwrap();
    (run_wt, wt_id)
}

/// #3975: with no `<repo> <worktree>`, a run from inside a registered worktree
/// targets it and says so on stderr, keeping the run ID line first on stdout.
#[cfg(unix)]
#[test]
fn workflow_run_defaults_to_the_worktree_of_the_current_directory() {
    let home = tempfile::tempdir().unwrap();
    let (dir, t7, _t8) = needs_ticket_fixture(home.path(), true);

    let out = conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["workflow", "run", "needs-ticket"])
        .args(["--wait", "--json", "--timeout", "120"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        stderr.contains("Using worktree r/wt (from the current directory)"),
        "stderr: {stderr}"
    );
    let first = stdout.lines().next().unwrap();
    let id_line: serde_json::Value = serde_json::from_str(first).unwrap();
    let run_id = id_line["run_id"].as_str().unwrap();

    let (run_wt, wt_id) = run_and_wt_ids(home.path(), run_id, "wt");
    assert_eq!(run_wt.as_deref(), Some(wt_id.as_str()));
    let (input, column) = run_ticket_ids(home.path(), run_id);
    assert_eq!(input.as_deref(), Some(t7.as_str()));
    assert_eq!(column.as_deref(), Some(t7.as_str()));
}

/// #3975: outside every registered worktree, the missing target is an error that
/// suggests running inside one, and no run is created.
#[cfg(unix)]
#[test]
fn workflow_run_outside_a_worktree_suggests_running_inside_one() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());
    let elsewhere = tempfile::tempdir().unwrap();

    conductor_cmd(home.path())
        .current_dir(elsewhere.path())
        .args(["workflow", "run", "hello"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("inside a conductor worktree"));
    assert_eq!(workflow_run_count(home.path()), 0);
}

/// #3975: an explicit `<repo> <worktree>` wins over the worktree holding the
/// current directory.
#[cfg(unix)]
#[test]
fn workflow_run_explicit_repo_and_worktree_win_over_the_current_directory() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());
    let wt2 = setup_valid_workflow_fixture();
    {
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        let repo_id: String = conn
            .query_row("SELECT id FROM repos WHERE slug = 'r'", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES (?1, ?2, 'wt2', 'feat/wt2', ?3, 'active', '2026-01-01T00:00:00Z')",
            rusqlite::params![
                conductor_core::new_id(),
                repo_id,
                wt2.path().to_str().unwrap()
            ],
        )
        .unwrap();
    }

    let mut cmd = conductor_cmd(home.path());
    cmd.current_dir(wt2.path());
    let (code, run_id, summary) = run_wait_json_with(cmd, &["hello", "r", "wt"]);
    assert_eq!(code, Some(0), "summary: {summary}");
    let (run_wt, wt_id) = run_and_wt_ids(home.path(), &run_id, "wt");
    assert_eq!(run_wt.as_deref(), Some(wt_id.as_str()));
}

/// #3975: `--ticket` takes a ULID, `#N` (repo from the current directory),
/// `N --repo <repo>` and `<repo>#N`, and runs on that ticket with no worktree.
#[cfg(unix)]
#[test]
fn workflow_run_ticket_accepts_each_spec_form() {
    let home = tempfile::tempdir().unwrap();
    let (dir, t7, _t8) = needs_ticket_fixture(home.path(), false);
    let elsewhere = tempfile::tempdir().unwrap();

    let cases: [(&[&str], &std::path::Path); 4] = [
        (&["--ticket", t7.as_str()], elsewhere.path()),
        (&["--ticket", "#7"], dir.path()),
        (&["--ticket", "7", "--repo", "r"], elsewhere.path()),
        (&["--ticket", "r#7"], elsewhere.path()),
    ];
    for (flags, cwd) in cases {
        let mut cmd = conductor_cmd(home.path());
        cmd.current_dir(cwd);
        let mut args = vec!["needs-ticket"];
        args.extend_from_slice(flags);
        let (code, run_id, summary) = run_wait_json_with(cmd, &args);
        assert_eq!(code, Some(0), "{flags:?}: summary: {summary}");
        let (input, column) = run_ticket_ids(home.path(), &run_id);
        assert_eq!(input.as_deref(), Some(t7.as_str()), "{flags:?}");
        assert_eq!(column.as_deref(), Some(t7.as_str()), "{flags:?}");
        let (run_wt, _) = run_and_wt_ids(home.path(), &run_id, "wt");
        assert_eq!(run_wt, None, "{flags:?}: a ticket run has no worktree");
    }
}

/// #3975: a `<repo>#N` ticket whose repo disagrees with `--repo` is refused.
#[cfg(unix)]
#[test]
fn workflow_run_ticket_refuses_a_repo_mismatch() {
    let home = tempfile::tempdir().unwrap();
    let (_dir, _t7, _t8) = needs_ticket_fixture(home.path(), false);
    let elsewhere = tempfile::tempdir().unwrap();

    conductor_cmd(home.path())
        .current_dir(elsewhere.path())
        .args([
            "workflow",
            "run",
            "needs-ticket",
            "--ticket",
            "r#7",
            "--repo",
            "other",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "names repo r, but --repo is other",
        ));
    assert_eq!(workflow_run_count(home.path()), 0);
}

/// #3690: `run --wait --json` prints the run ID first, then `wait --json`'s
/// summary, and exits 0 when the run completes.
#[cfg(unix)]
#[test]
fn workflow_run_wait_json_reports_a_completed_run() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    let (code, _id, summary) = run_wait_json(home.path(), &["hello", "r", "wt"]);
    assert_eq!(code, Some(0), "summary: {summary}");
    assert_eq!(summary["outcome"], "completed");
}

#[cfg(unix)]
#[test]
fn workflow_run_wait_json_exits_1_for_a_failed_run() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    add_fixture_workflow(wt.path(), "fail", "#!/bin/sh\nexit 1\n", "");
    register_worktree_fixture(home.path(), wt.path());

    let (code, _id, summary) = run_wait_json(home.path(), &["fail", "r", "wt"]);
    assert_eq!(code, Some(1), "summary: {summary}");
    assert_eq!(summary["outcome"], "failed");
}

#[cfg(unix)]
#[test]
fn workflow_run_wait_json_exits_4_at_a_gate() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    add_fixture_workflow(
        wt.path(),
        "gated",
        "#!/bin/sh\necho hi\n",
        "  gate human_approval {\n    prompt     = \"Approve?\"\n    timeout    = \"1h\"\n    on_timeout = continue\n  }\n",
    );
    register_worktree_fixture(home.path(), wt.path());

    let (code, id, summary) = run_wait_json(home.path(), &["gated", "r", "wt"]);
    // Cancel first, so the detached engine never outlives the test.
    conductor_cmd(home.path())
        .args(["workflow", "cancel", &id])
        .assert()
        .success();
    assert_eq!(code, Some(4), "summary: {summary}");
    assert_eq!(summary["outcome"], "gate_waiting");
}

/// Text mode: the first line is `run_id: <id>`, then the text summary.
#[cfg(unix)]
#[test]
fn workflow_run_wait_text_prints_the_run_id_line_first() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    let out = conductor_cmd(home.path())
        .args(["workflow", "run", "hello", "r", "wt", "--wait"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = stdout.lines().next().unwrap_or_default();
    let id = first
        .strip_prefix("run_id: ")
        .unwrap_or_else(|| panic!("first line {first:?}"));
    assert_eq!(id.len(), 26);
    assert!(stdout.contains("outcome: completed"), "stdout: {stdout}");
}

#[test]
fn workflow_run_wait_conflicts_with_background() {
    let home = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .args([
            "workflow",
            "run",
            "hello",
            "r",
            "wt",
            "--wait",
            "--background",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
    conductor_cmd(home.path())
        .args(["workflow", "run", "hello", "r", "wt", "--json"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--wait"));
}

/// `--repo` used to ignore `--background`; it now honours `--wait` (#3690).
#[cfg(unix)]
#[test]
fn workflow_run_wait_works_for_a_repo_target() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    register_worktree_fixture(home.path(), wt.path());

    let (code, _id, summary) = run_wait_json(home.path(), &["hello", "--repo", "r"]);
    assert_eq!(code, Some(0), "summary: {summary}");
    assert_eq!(summary["outcome"], "completed");
}

/// The ephemeral `--pr <url>` run can't be detached: refused, not run in the
/// foreground. A bare number without a repo names the form that works.
#[test]
fn workflow_run_ephemeral_pr_refuses_background_and_wait() {
    let home = tempfile::tempdir().unwrap();
    for flag in ["--wait", "--background"] {
        conductor_cmd(home.path())
            .args([
                "workflow",
                "run",
                "hello",
                "--pr",
                "https://github.com/o/r/pull/1",
                flag,
            ])
            .assert()
            .failure()
            .stderr(predicate::str::contains("registered target"));
    }
    conductor_cmd(home.path())
        .args(["workflow", "run", "hello", "--pr", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<repo> --pr 1"));
}

/// Run the hidden `workflow launch-detached` with `spec` on stdin. Its notify fd
/// is 2, so what the child reports on the pipe arrives as the captured stderr.
/// That stderr also carries the child's log lines until it redirects its output,
/// so the reply is not necessarily the first line: use `launched_run_id`.
///
/// The shared helper pins `PATH` to `/usr/bin:/bin` so `claude`, `gh` and `tmux`
/// are missing, as on CI: a prerequisite warning must never reach the notify pipe.
#[cfg(unix)]
fn launch_detached(home: &std::path::Path, spec: &str) -> std::process::Output {
    launch_detached_with(conductor_cmd(home), spec)
}

/// [`launch_detached`] with a `conductor` command the caller prepared.
#[cfg(unix)]
fn launch_detached_with(mut cmd: Command, spec: &str) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = cmd
        .args(["workflow", "launch-detached", "--notify-fd", "2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(spec.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// The run ID from a launch reply: the first word of the line shaped like
/// `<run id> <version> <sha>`. Log lines can precede it on stderr. Panics with the
/// whole output when no line has that shape.
#[cfg(unix)]
fn launched_run_id(reply: &str) -> String {
    reply
        .lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            let id = words.next()?;
            (id.len() == 26 && words.next() == Some(env!("CARGO_PKG_VERSION")))
                .then(|| id.to_string())
        })
        .unwrap_or_else(|| panic!("no run ID line in the launch output: {reply:?}"))
}

/// The MCP server's launch path: the child reports the run ID and its build, and
/// the run completes in that process (#3124).
#[cfg(unix)]
#[test]
fn workflow_launch_detached_reports_run_id_and_build_and_completes() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let dir = wt.path().to_str().unwrap();
    let spec = serde_json::json!({
        "kind": "run",
        "workflow_name": "hello",
        "working_dir": dir,
        "repo_path": dir,
    });
    let out = launch_detached(home.path(), &spec.to_string());
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reply = String::from_utf8(out.stderr).unwrap();
    let run_id = launched_run_id(&reply);

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = ?1",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("no row for {run_id}: {e}; launch output: {reply:?}"));
    assert_eq!(status, "completed");
}

/// A run started through the MCP launch path with no inputs gets the declared
/// defaults: the substituted value reaches a script step's env and the run's
/// stored inputs include it (#3449).
#[cfg(unix)]
#[test]
fn workflow_launch_detached_applies_input_defaults() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let dir = wt.path().to_str().unwrap();
    let out_file = wt.path().join("seen.txt");
    let script = wt.path().join(".conductor/scripts/record.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s' \"$AUTO_REREVIEW\" > '{}'\n",
            out_file.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        wt.path().join(".conductor/workflows/defaults.wf"),
        "workflow defaults {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  inputs {\n    auto_rereview default = \"true\"\n  }\n  script record {\n    run = \".conductor/scripts/record.sh\"\n    env = { AUTO_REREVIEW = \"{{auto_rereview}}\" }\n  }\n}\n",
    )
    .unwrap();
    let spec = serde_json::json!({
        "kind": "run",
        "workflow_name": "defaults",
        "working_dir": dir,
        "repo_path": dir,
    });
    let out = launch_detached(home.path(), &spec.to_string());
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reply = String::from_utf8(out.stderr).unwrap();
    let run_id = launched_run_id(&reply);

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let (status, inputs): (String, String) = conn
        .query_row(
            "SELECT status, inputs FROM workflow_runs WHERE id = ?1",
            [&run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "true");
    let inputs: std::collections::HashMap<String, String> = serde_json::from_str(&inputs).unwrap();
    assert_eq!(
        inputs.get("auto_rereview").map(String::as_str),
        Some("true")
    );
}

/// The values of cargo's target folder variables a parent sets in the target folder tests
/// (#4673).
#[cfg(unix)]
const SHARED_TARGET_ENV: [(&str, &str); 2] = [
    ("CARGO_TARGET_DIR", "/tmp/shared-target"),
    ("CARGO_BUILD_TARGET_DIR", "/tmp/shared-build-target"),
];

/// Add workflow `target-env` to the fixture `dir`: its script step writes what it sees of
/// `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR` to `seen.txt`, and what a command it starts
/// with `CARGO_TARGET_DIR=own` sees to `own.txt`. Returns the paths of both files.
#[cfg(unix)]
fn add_target_env_workflow(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let seen = dir.join("seen.txt");
    let own = dir.join("own.txt");
    add_fixture_workflow(
        dir,
        "target-env",
        &format!(
            "#!/bin/sh\nprintf '%s %s' \"${{CARGO_TARGET_DIR-unset}}\" \"${{CARGO_BUILD_TARGET_DIR-unset}}\" > '{}'\nCARGO_TARGET_DIR=own sh -c 'printf %s \"$CARGO_TARGET_DIR\"' > '{}'\n",
            seen.display(),
            own.display()
        ),
        "",
    );
    (seen, own)
}

/// #4673: a detached run started with both target folder variables set in the parent doesn't
/// pass them on to its script steps, and a step that sets one for its own command still does.
#[cfg(unix)]
#[test]
fn a_background_run_drops_the_target_dir_variables_and_a_step_may_set_its_own() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let (seen, own) = add_target_env_workflow(wt.path());
    register_worktree_fixture(home.path(), wt.path());

    let mut cmd = conductor_cmd(home.path());
    cmd.envs(SHARED_TARGET_ENV)
        .args(["workflow", "run", "target-env", "r", "wt", "--background"]);
    output_and_wait_for_all(cmd, BACKGROUND_TIMEOUT)
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "unset unset");
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "own");
}

/// #4673: a detached engine started directly (the MCP server's `workflow launch-detached`, which
/// skips the parent's `spawn_detached`) drops both target folder variables at its start.
#[cfg(unix)]
#[test]
fn a_detached_engine_drops_the_target_dir_variables_at_its_start() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let (seen, _own) = add_target_env_workflow(wt.path());
    let dir = wt.path().to_str().unwrap();
    let spec = serde_json::json!({
        "kind": "run",
        "workflow_name": "target-env",
        "working_dir": dir,
        "repo_path": dir,
    });
    let mut cmd = conductor_cmd(home.path());
    cmd.envs(SHARED_TARGET_ENV);
    let out = launch_detached_with(cmd, &spec.to_string());
    let reply = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "stderr: {reply}");
    let run_id = launched_run_id(&reply);

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = ?1",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("no row for {run_id}: {e}; launch output: {reply:?}"));
    assert_eq!(status, "completed");
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "unset unset");
}

/// #4673: a run in the calling process keeps the target folder variables of the shell that
/// started it.
#[cfg(unix)]
#[test]
fn an_in_process_run_keeps_the_target_dir_variables() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let (seen, own) = add_target_env_workflow(wt.path());
    register_worktree_fixture(home.path(), wt.path());

    let out = conductor_cmd(home.path())
        .envs(SHARED_TARGET_ENV)
        .args(["workflow", "run", "target-env", "r", "wt"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        "/tmp/shared-target /tmp/shared-build-target"
    );
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "own");
}

/// Start `conductor queue run --foreground` in `home` with `envs` set, stop it once it has
/// started, and return its stdout, with its pid masked, and its stderr. Panics when it hasn't
/// exited after a minute, after killing it, so the home is never removed under it (#4431), and
/// when it exited with anything but 0: launchd starts its agent again after an error (#4597).
#[cfg(unix)]
fn queue_run_foreground_until_stopped(
    home: &std::path::Path,
    envs: &[(&str, &str)],
) -> (String, String) {
    use std::io::{BufRead, Read};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let mut child = conductor_cmd(home)
        .envs(envs.iter().copied())
        .args(["queue", "run", "--foreground"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let stdout_reader = std::thread::spawn(move || {
        let mut lines = Vec::new();
        for line in stdout.lines() {
            let Ok(line) = line else { break };
            if line.starts_with("Queue runner starting") {
                let _ = started_tx.send(());
            }
            lines.push(line);
        }
        lines
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    let started = started_rx.recv_timeout(Duration::from_secs(60)).is_ok();
    // A stop asked for before the runner holds its claim can be cleared by its start: ask again
    // until it has exited.
    let mut exited = false;
    while started && Instant::now() < deadline {
        let _ = conductor_cmd(home).args(["queue", "stop"]).output();
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if exited {
            break;
        }
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "queue run --foreground did not stop; stdout: {:?}\nstderr: {}",
            stdout_reader.join().unwrap(),
            stderr_reader.join().unwrap()
        );
    }
    // `try_wait` already reaped it; waiting again returns the same status and keeps the child
    // waited on along every path.
    let status = child.wait().unwrap();
    let pid = format!("(pid {},", child.id());
    let stdout: String = stdout_reader
        .join()
        .unwrap()
        .iter()
        .map(|line| format!("{}\n", line.replace(&pid, "(pid _,")))
        .collect();
    let stderr = stderr_reader.join().unwrap();
    assert_eq!(
        status.code(),
        Some(0),
        "a stopped runner exits with 0; stdout: {stdout}\nstderr: {stderr}"
    );
    (stdout, stderr)
}

/// #4597: `queue run --foreground` exits with 0 after `queue stop`, so its launchd agent
/// doesn't start it again.
#[cfg(unix)]
#[test]
fn queue_run_foreground_exits_with_0_after_queue_stop() {
    let home = tempfile::tempdir().unwrap();
    // The helper asserts the exit status.
    let (stdout, _) = queue_run_foreground_until_stopped(home.path(), &[]);
    assert!(stdout.contains("Queue runner stopped."), "{stdout}");
}

/// #4597: with another runner holding the queue, `queue run --foreground` says so and exits with
/// 0, so the launchd agent that starts at a login while a detached runner runs isn't started
/// again and again.
#[cfg(unix)]
#[test]
fn queue_run_foreground_exits_with_0_when_another_runner_is_running() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("conductor.db");
    let conn = conductor_core::test_helpers::open_test_db_file(&db);
    // This test's process, which is alive, holds the claim.
    let pid = std::process::id();
    let (hour, now) = (chrono::Duration::hours(1), chrono::Utc::now());
    conductor_core::queue::seed_runner_at(&conn, pid, "0.55.0", hour, now);
    drop(conn);

    let out = conductor_cmd(home.path())
        .args(["queue", "run", "--foreground"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let said = format!("Queue runner already running (pid {pid}); exiting.");
    assert!(stdout.contains(&said), "stdout: {stdout}\nstderr: {stderr}");
}

/// #4597: on anything but macOS, `queue service install`, `uninstall` and `status` exit with 34
/// and say that they need launchd, before the database is opened.
#[cfg(not(target_os = "macos"))]
#[test]
fn queue_service_commands_need_launchd() {
    let home = tempfile::tempdir().unwrap();
    for name in ["install", "uninstall", "status"] {
        let out = conductor_cmd(home.path())
            .args(["queue", "service", name])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(34), "{name}: {stderr}");
        assert!(out.stdout.is_empty(), "{name}: {out:?}");
        let expected = format!("`conductor queue service {name}` needs launchd");
        assert!(stderr.contains(&expected), "{stderr}");
        assert!(stderr.contains("which only macOS has"), "{stderr}");
    }
    let out = conductor_cmd(home.path())
        .args(["queue", "service", "status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(34), "{out:?}");
    let db = home.path().join("conductor.db");
    assert!(!db.exists(), "the database was opened");
}

/// #4673: `queue run --foreground` started with a target folder variable set says on stderr, in
/// one line, that it drops it, and says nothing without one. Its stdout is the same either way.
#[cfg(unix)]
#[test]
fn queue_run_says_on_stderr_when_it_drops_a_target_dir_variable() {
    let with_home = tempfile::tempdir().unwrap();
    let (with_out, with_err) =
        queue_run_foreground_until_stopped(with_home.path(), &SHARED_TARGET_ENV);
    let without_home = tempfile::tempdir().unwrap();
    let (without_out, without_err) = queue_run_foreground_until_stopped(without_home.path(), &[]);

    let notes: Vec<&str> = with_err
        .lines()
        .filter(|line| line.contains("CARGO_TARGET_DIR"))
        .collect();
    assert_eq!(notes.len(), 1, "stderr: {with_err}");
    assert!(
        notes[0].contains("CARGO_BUILD_TARGET_DIR") && notes[0].contains("its own target/"),
        "{}",
        notes[0]
    );
    assert!(
        !without_err.contains("CARGO_") && !without_err.contains("not passing"),
        "stderr: {without_err}"
    );
    assert!(
        with_out.starts_with("Queue runner starting (pid _,"),
        "{with_out}"
    );
    assert!(!with_out.contains("CARGO_"), "{with_out}");
    assert_eq!(with_out, without_out);
}

/// A workflow that does not exist is reported as an `ERROR:` line, not a silent exit.
#[cfg(unix)]
#[test]
fn workflow_launch_detached_reports_a_missing_workflow() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let dir = wt.path().to_str().unwrap();
    let spec = serde_json::json!({
        "kind": "run",
        "workflow_name": "no-such-workflow",
        "working_dir": dir,
        "repo_path": dir,
    });
    let out = launch_detached(home.path(), &spec.to_string());
    assert!(!out.status.success());
    let reply = String::from_utf8(out.stderr).unwrap();
    assert!(
        reply.lines().any(|l| l.starts_with("ERROR:")),
        "reply: {reply:?}"
    );
}

/// A resume of a run that doesn't exist is reported as an `ERROR:` line.
#[cfg(unix)]
#[test]
fn workflow_launch_detached_resume_reports_an_unknown_run() {
    let home = tempfile::tempdir().unwrap();
    let spec = serde_json::json!({"kind": "resume", "run_id": "01NOSUCHRUN0000000000000A"});
    let out = launch_detached(home.path(), &spec.to_string());
    assert!(!out.status.success());
    let reply = String::from_utf8(out.stderr).unwrap();
    assert!(
        reply.lines().any(|l| l.starts_with("ERROR:")),
        "reply: {reply:?}"
    );
}

/// A resume of a run that already completed can't be resumed: the child reports
/// the reason instead of exiting silently.
#[cfg(unix)]
#[test]
fn workflow_launch_detached_resume_reports_a_non_resumable_run() {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    let dir = wt.path().to_str().unwrap();
    let run_spec = serde_json::json!({
        "kind": "run", "workflow_name": "hello", "working_dir": dir, "repo_path": dir,
    });
    let out = launch_detached(home.path(), &run_spec.to_string());
    assert!(out.status.success());
    let reply = String::from_utf8(out.stderr).unwrap();
    let run_id = launched_run_id(&reply);

    let spec = serde_json::json!({"kind": "resume", "run_id": run_id});
    let out = launch_detached(home.path(), &spec.to_string());
    assert!(!out.status.success());
    let reply = String::from_utf8(out.stderr).unwrap();
    assert!(
        reply.lines().any(|l| l.starts_with("ERROR:")),
        "reply: {reply:?}"
    );
}

/// A spec the child can't parse is reported the same way.
#[cfg(unix)]
#[test]
fn workflow_launch_detached_reports_an_invalid_spec() {
    let home = tempfile::tempdir().unwrap();
    let out = launch_detached(home.path(), "not json");
    assert!(!out.status.success());
    let reply = String::from_utf8(out.stderr).unwrap();
    assert!(
        reply
            .lines()
            .any(|l| l.starts_with("ERROR:") && l.contains("launch spec")),
        "reply: {reply:?}"
    );
}

/// Insert a workflow run with the given status/timestamps into the test DB; returns its id.
fn insert_wait_run(
    home: &std::path::Path,
    status: &str,
    started_offset: &str,
    lease: &str,
) -> String {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let parent = conductor_core::agent::AgentManager::new(&conn)
        .create_run(None, "workflow", None)
        .unwrap();
    let run = conductor_core::workflow::create_workflow_run(
        &conn, "wait-wf", None, &parent.id, false, "manual", None,
    )
    .unwrap();
    conn.execute(
        &format!(
            "UPDATE workflow_runs SET status = ?1, \
             started_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','{started_offset}'), \
             lease_until = {lease} WHERE id = ?2"
        ),
        rusqlite::params![status, run.id],
    )
    .unwrap();
    if status == "running" {
        // Keep the startup reaper from failing a running run that has no active step.
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at) \
             VALUES (?1, ?2, 'busy', 'actor', 0, 'running', \
                     strftime('%Y-%m-%dT%H:%M:%SZ','now','-1 hours'))",
            rusqlite::params![conductor_core::new_id(), run.id],
        )
        .unwrap();
    }
    run.id.clone()
}

#[test]
fn workflow_wait_exit_codes() {
    let home = tempfile::tempdir().unwrap();
    let cases = [
        (
            "completed",
            "NULL",
            "-1 hours",
            vec![],
            Some(0),
            "outcome: completed",
        ),
        (
            "failed",
            "NULL",
            "-1 hours",
            vec![],
            Some(1),
            "outcome: failed",
        ),
        (
            "cancelled",
            "NULL",
            "-1 hours",
            vec![],
            Some(1),
            "outcome: cancelled",
        ),
        (
            "running",
            "datetime('now','+60 seconds')",
            "-1 hours",
            vec!["--timeout", "0"],
            Some(2),
            "outcome: timeout",
        ),
        (
            "running",
            "datetime('now','-300 seconds')",
            "-1 hours",
            vec!["--timeout", "30", "--stall-after", "10"],
            Some(3),
            "outcome: stalled",
        ),
    ];
    for (status, lease, started, extra, code, want) in cases {
        let id = insert_wait_run(home.path(), status, started, lease);
        conductor_cmd(home.path())
            .args(["workflow", "wait", &id])
            .args(&extra)
            .assert()
            .code(code.unwrap())
            .stdout(predicate::str::contains(want));
    }
}

#[test]
fn workflow_wait_stalled_json_explains_the_stall() {
    let home = tempfile::tempdir().unwrap();
    let id = insert_wait_run(
        home.path(),
        "running",
        "-1 hours",
        "datetime('now','-300 seconds')",
    );
    let out = conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--json", "--stall-after", "10"])
        .assert()
        .code(3)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["outcome"], "stalled");
    assert!(json["stall_reason"].is_string(), "got: {json}");
    assert!(json["last_signal_age_secs"].is_number());
    assert!(json["lease_age_secs"].is_number());
    assert_eq!(json["stall_after_secs"], 10);
}

#[test]
fn workflow_wait_gate_exit_code() {
    let home = tempfile::tempdir().unwrap();
    let id = insert_wait_run(
        home.path(),
        "running",
        "-1 hours",
        "datetime('now','+60 seconds')",
    );
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, started_at, context_out) \
         VALUES (?1, ?2, 'show-plan-decisions', 'script', 0, 'completed', \
                 strftime('%Y-%m-%dT%H:%M:%SZ','now','-1 minutes'), 'Q1\nDefault: D1')",
        rusqlite::params![conductor_core::new_id(), id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO workflow_run_steps \
         (id, workflow_run_id, step_name, role, position, status, started_at, gate_type) \
         VALUES (?1, ?2, 'human_review', 'gate', 1, 'waiting', \
                 strftime('%Y-%m-%dT%H:%M:%SZ','now'), 'human_review')",
        rusqlite::params![conductor_core::new_id(), id],
    )
    .unwrap();
    drop(conn);

    let out = conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--json"])
        .assert()
        .code(4)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["outcome"], "gate_waiting");
    assert_eq!(json["gates"][0]["step_name"], "human_review");
    assert_eq!(json["gates"][0]["run_id"], id.as_str());
    assert_eq!(json["gates"][0]["context"], "Q1\nDefault: D1");

    conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--through-gates", "--timeout", "0"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("outcome: timeout"));
}

#[test]
fn workflow_wait_json_output() {
    let home = tempfile::tempdir().unwrap();
    let id = insert_wait_run(home.path(), "failed", "-1 hours", "NULL");
    let out = conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--json"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["outcome"], "failed");
    assert_eq!(v["run_id"], id);
}

#[test]
fn workflow_wait_json_gives_a_review_that_asks_for_changes_with_exit_0() {
    let home = tempfile::tempdir().unwrap();
    let id = insert_wait_run(home.path(), "completed", "-1 hours", "NULL");
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    conn.execute(
        "UPDATE workflow_runs SET workflow_name = 'review-pr', \
         inputs = '{\"pr_number\":\"5\"}' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    for (pos, (name, out)) in [
        (
            "review-aggregator",
            r#"{"overall_approved":false,"blocking_findings":[{"file":"a.rs","line":3,"reviewer":"Security","message":"bad"},{"file":"b.rs","line":0,"reviewer":"DB","title":"no index"}]}"#,
        ),
        (
            "submit-review",
            r#"{"event":"REQUEST_CHANGES","overall_approved":false,"reviewed_sha":"abc"}"#,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, started_at, ended_at, \
              structured_output) \
             VALUES (?1, ?2, ?3, 'script', ?4, 'completed', \
                     strftime('%Y-%m-%dT%H:%M:%SZ','now','-50 minutes'), \
                     strftime('%Y-%m-%dT%H:%M:%SZ','now','-49 minutes'), ?5)",
            rusqlite::params![conductor_core::new_id(), id, name, pos as i64, out],
        )
        .unwrap();
    }
    drop(conn);

    let out = conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--json"])
        .assert()
        .code(0)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["outcome"], "completed");
    let review = &json["review"];
    assert_eq!(review["run_id"], id.as_str());
    assert_eq!(review["pr_number"], 5);
    assert_eq!(review["commit"], "abc");
    assert_eq!(review["approved"], false);
    assert_eq!(review["event"], "REQUEST_CHANGES");
    assert_eq!(
        review["blocking"],
        serde_json::json!([
            {"file": "a.rs", "line": 3, "reviewer": "Security", "text": "bad"},
            {"file": "b.rs", "line": null, "reviewer": "DB", "text": "no index"},
        ])
    );

    conductor_cmd(home.path())
        .args(["workflow", "wait", &id])
        .assert()
        .code(0)
        .stdout(predicate::str::contains(
            "review: changes requested, 2 blocking findings",
        ));
}

#[test]
fn workflow_wait_json_has_no_review_for_a_run_without_one() {
    let home = tempfile::tempdir().unwrap();
    let id = insert_wait_run(home.path(), "completed", "-1 hours", "NULL");
    let out = conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--json"])
        .assert()
        .code(0)
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["outcome"], "completed");
    assert!(
        !json.as_object().unwrap().contains_key("review"),
        "got: {json}"
    );
    conductor_cmd(home.path())
        .args(["workflow", "wait", &id])
        .assert()
        .code(0)
        .stdout(predicate::str::contains("review:").not());
}

#[test]
fn workflow_wait_unknown_run_fails() {
    let home = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .args(["workflow", "wait", "nope"])
        .assert()
        .failure();
}

// ---------------------------------------------------------------------------
// `conductor session hook`
// ---------------------------------------------------------------------------

/// Run `conductor session hook` with `stdin` as the payload. `claude_pid` sets
/// `CLAUDE_PID` (None removes it).
fn run_hook(
    home: &std::path::Path,
    attended: &str,
    claude_pid: Option<u32>,
    stdin: &[u8],
) -> std::process::Output {
    let mut cmd = assert_cmd::Command::from_std(conductor_cmd(home));
    cmd.args(["session", "hook"])
        .env("CLAUDE_CODE_SESSION_ATTENDED", attended)
        .write_stdin(stdin.to_vec());
    match claude_pid {
        Some(pid) => cmd.env("CLAUDE_PID", pid.to_string()),
        None => cmd.env_remove("CLAUDE_PID"),
    };
    cmd.output().unwrap()
}

fn payload(name: &str, extra: serde_json::Value) -> Vec<u8> {
    let mut v = serde_json::json!({
        "hook_event_name": name,
        "session_id": "sess-1",
        "cwd": "/tmp/ws/hook-wt",
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    serde_json::to_vec(&v).unwrap()
}

fn assert_silent_success(out: &std::process::Output) {
    assert!(out.status.success(), "exit status: {:?}", out.status);
    assert!(out.stdout.is_empty(), "stdout: {:?}", out.stdout);
    assert!(out.stderr.is_empty(), "stderr: {:?}", out.stderr);
}

fn run_status(conn: &rusqlite::Connection) -> String {
    conn.query_row(
        "SELECT status FROM agent_runs WHERE session_id = 'sess-1'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn session_hook_malformed_json_exits_zero_silently() {
    let dir = tempfile::tempdir().unwrap();
    conductor_core::test_helpers::seed_hook_db(dir.path());
    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        b"{not json SessionStart",
    );
    assert_silent_success(&out);
}

#[test]
fn session_hook_unattended_creates_no_database() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_hook(
        dir.path(),
        "0",
        Some(std::process::id()),
        &payload("SessionStart", serde_json::json!({})),
    );
    assert_silent_success(&out);
    assert!(!dir.path().join("conductor.db").exists());
}

#[test]
fn session_hook_without_database_creates_none() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload("SessionStart", serde_json::json!({})),
    );
    assert_silent_success(&out);
    assert!(!dir.path().join("conductor.db").exists());
}

#[test]
fn session_hook_records_start_and_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let conn = conductor_core::test_helpers::seed_hook_db(dir.path());

    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload("SessionStart", serde_json::json!({"source": "startup"})),
    );
    assert_silent_success(&out);
    assert_eq!(run_status(&conn), "idle");

    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload(
            "UserPromptSubmit",
            serde_json::json!({"prompt": "hello", "prompt_id": "p1"}),
        ),
    );
    assert_silent_success(&out);
    let (status, wt, pid, runtime): (String, String, i64, String) = conn
        .query_row(
            "SELECT status, worktree_id, subprocess_pid, runtime FROM agent_runs WHERE session_id = 'sess-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(status, "running");
    assert_eq!(wt, "w1");
    assert_eq!(pid, i64::from(std::process::id()));
    assert_eq!(runtime, "interactive");
}

#[test]
fn session_hook_oversized_post_tool_use_still_flips_to_running() {
    let dir = tempfile::tempdir().unwrap();
    let conn = conductor_core::test_helpers::seed_hook_db(dir.path());
    run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload("SessionStart", serde_json::json!({})),
    );
    run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload(
            "PermissionRequest",
            serde_json::json!({"tool_name": "Bash"}),
        ),
    );
    assert_eq!(run_status(&conn), "waiting_for_feedback");

    // tool_response comes last and is several MiB, so the 1 MiB cap cuts the JSON.
    let mut big = r#"{"hook_event_name":"PostToolUse","session_id":"sess-1","cwd":"/tmp/ws/hook-wt","tool_name":"Bash","tool_response":{"stdout":""#
        .as_bytes()
        .to_vec();
    big.extend(std::iter::repeat_n(b'x', 3 * 1024 * 1024));
    big.extend_from_slice(br#""}}"#);

    let out = run_hook(dir.path(), "1", Some(std::process::id()), &big);
    assert_silent_success(&out);
    assert_eq!(run_status(&conn), "running");
    let fb: String = conn
        .query_row("SELECT status FROM feedback_requests", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fb, "responded");
}

#[test]
fn session_hook_debug_env_reports_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    conductor_core::test_helpers::seed_hook_db(dir.path());
    let mut cmd = assert_cmd::Command::from_std(conductor_cmd(dir.path()));
    cmd.args(["session", "hook"])
        .env("CLAUDE_CODE_SESSION_ATTENDED", "1")
        .env("CONDUCTOR_SESSION_HOOK_DEBUG", "1")
        .write_stdin(&b"SessionStart {not json"[..]);
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.is_empty());
}

#[test]
fn session_open_is_listed_but_session_hook_is_hidden_from_help() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("session"));
    conductor_cmd(dir.path())
        .args(["session", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("open"))
        .stdout(predicate::str::contains("take-over"))
        .stdout(predicate::str::contains("hook").not());
}

#[test]
fn session_hook_spools_when_database_is_locked_then_drains_on_next_hook() {
    let dir = tempfile::tempdir().unwrap();
    let conn = conductor_core::test_helpers::seed_hook_db(dir.path());
    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload("SessionStart", serde_json::json!({})),
    );
    assert_silent_success(&out);

    // Another connection holds the write lock.
    let holder = rusqlite::Connection::open(dir.path().join("conductor.db")).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();

    let started = std::time::Instant::now();
    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload(
            "PermissionRequest",
            serde_json::json!({"tool_name": "Bash", "prompt_id": "p1"}),
        ),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "hook blocked for {:?}",
        started.elapsed()
    );
    assert_silent_success(&out);
    let spool = dir.path().join("session-spool/sess-1.jsonl");
    let text = std::fs::read_to_string(&spool).unwrap();
    assert_eq!(text.lines().count(), 1);
    let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(line["v"], 1);
    assert_eq!(line["hook_event_name"], "PermissionRequest");

    holder.execute_batch("ROLLBACK").unwrap();

    // The next hook drains the spooled event first, then applies its own.
    let out = run_hook(
        dir.path(),
        "1",
        Some(std::process::id()),
        &payload(
            "PostToolUse",
            serde_json::json!({"tool_name": "Bash", "prompt_id": "p1"}),
        ),
    );
    assert_silent_success(&out);
    assert_eq!(run_status(&conn), "running");
    let fb: Vec<String> = conn
        .prepare("SELECT status FROM feedback_requests")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(fb, vec!["responded".to_string()]);
    assert!(!spool.exists());
}

#[test]
fn session_hook_ignores_main_checkout_and_inactive_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let conn = conductor_core::test_helpers::seed_hook_db(dir.path());
    conductor_core::test_helpers::insert_test_worktree(
        &conn,
        "w2",
        "r1",
        "merged-wt",
        "/tmp/ws/merged-wt",
    );
    conn.execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w2'", [])
        .unwrap();

    // A SessionStart in the main checkout is recorded (#3763); other events
    // there, and any event in an inactive worktree, are ignored.
    for (cwd, name) in [
        ("/tmp/hook-repo", "UserPromptSubmit"),
        ("/tmp/ws/merged-wt", "SessionStart"),
        ("/tmp/ws/merged-wt", "UserPromptSubmit"),
    ] {
        {
            let out = run_hook(
                dir.path(),
                "1",
                Some(std::process::id()),
                &payload(name, serde_json::json!({"cwd": cwd})),
            );
            assert_silent_success(&out);
        }
    }
    assert_eq!(
        conductor_core::test_helpers::count_rows(&conn, "agent_runs"),
        0
    );
    assert_eq!(
        conductor_core::test_helpers::count_rows(&conn, "agent_run_events"),
        0
    );
}

#[test]
fn session_hook_uses_claude_pid_when_present() {
    let dir = tempfile::tempdir().unwrap();
    let conn = conductor_core::test_helpers::seed_hook_db(dir.path());
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let out = run_hook(
        dir.path(),
        "1",
        Some(child.id()),
        &payload("SessionStart", serde_json::json!({})),
    );
    let pid: i64 = conn
        .query_row(
            "SELECT subprocess_pid FROM agent_runs WHERE session_id = 'sess-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_silent_success(&out);
    assert_eq!(pid, i64::from(child.id()));
}

#[test]
fn session_hook_falls_back_to_parent_pid() {
    let dir = tempfile::tempdir().unwrap();
    let conn = conductor_core::test_helpers::seed_hook_db(dir.path());
    let out = run_hook(
        dir.path(),
        "1",
        None,
        &payload("SessionStart", serde_json::json!({})),
    );
    assert_silent_success(&out);
    let pid: i64 = conn
        .query_row(
            "SELECT subprocess_pid FROM agent_runs WHERE session_id = 'sess-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pid, i64::from(std::process::id()));
}

/// A repo dir with a workflow that runs a script, then calls an agent. `PATH`
/// is pinned to `/usr/bin:/bin`, so no `claude` exists: a smoke run that tried
/// to start the agent would fail instead of stopping at it.
fn setup_smoke_fixture(body: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".conductor");
    for sub in ["workflows", "agents", "scripts"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::write(
        root.join("agents").join("some-agent.md"),
        "---\nrole: actor\n---\n\nDo the thing.\n",
    )
    .unwrap();
    let script = root.join("scripts").join("quiet.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    add_smoke_workflow(dir.path(), "smoke", body);
    dir
}

#[test]
fn workflow_validate_dry_run_stops_at_the_agent_step() {
    let dir = setup_smoke_fixture(
        "  script quiet {\n    run = \".conductor/scripts/quiet.sh\"\n  }\n  call some-agent\n",
    );
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "smoke",
            "--dry-run",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "stopped at agent step 'some-agent'",
        ));
}

#[test]
fn workflow_validate_dry_run_unknown_gate_type_fails() {
    let dir = setup_smoke_fixture(
        "  gate bogus_gate {\n    prompt = \"ok?\"\n    timeout = \"1h\"\n    on_timeout = fail\n  }\n",
    );
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "smoke",
            "--dry-run",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("bogus_gate"));
}

#[test]
fn workflow_validate_dry_run_passes_a_valid_gate() {
    let dir = setup_smoke_fixture(
        "  gate human_review {\n    prompt = \"ok?\"\n    timeout = \"1h\"\n  }\n",
    );
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "smoke",
            "--dry-run",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        // A smoke run is an engine dry run: the gate is auto-approved once the
        // engine has validated its type, and the gate-only workflow completes.
        .stdout(predicate::str::contains("ran to completion"));
}

#[test]
fn workflow_validate_input_requires_dry_run() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "smoke",
            "--input",
            "a=b",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--dry-run"));
}

/// A repo whose `hook-reviewers` workflow calls a reviewer agent not named `review-*` (#3565).
fn setup_misnamed_reviewer_fixture() -> tempfile::TempDir {
    let dir = setup_smoke_fixture("  call some-agent\n");
    let root = dir.path().join(".conductor");
    std::fs::create_dir_all(root.join("schemas")).unwrap();
    std::fs::write(
        root.join("schemas").join("review-findings.yaml"),
        "fields:\n  approved: boolean\n",
    )
    .unwrap();
    std::fs::write(
        root.join("agents").join("foo-check.md"),
        "---\nrole: reviewer\n---\n\nReview.\n",
    )
    .unwrap();
    add_smoke_workflow(
        dir.path(),
        "hook-reviewers",
        "  call foo-check { output = \"review-findings\" }\n",
    );
    dir
}

#[test]
fn workflow_validate_flags_a_misnamed_reviewer() {
    let dir = setup_misnamed_reviewer_fixture();
    conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "hook-reviewers",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("FAIL  hook-reviewers"))
        .stdout(predicate::str::contains("foo-check"));
}

#[test]
fn workflow_validate_json_flags_a_misnamed_reviewer() {
    let dir = setup_misnamed_reviewer_fixture();
    let out = conductor_cmd(dir.path())
        .args([
            "workflow",
            "validate",
            "hook-reviewers",
            "--dry-run",
            "--json",
            "--path",
            dir.path().to_str().unwrap(),
        ])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.contains("\"fail\"") && text.contains("foo-check"),
        "{text}"
    );
}

/// Add a second workflow file to a `setup_smoke_fixture` repo.
fn add_smoke_workflow(dir: &std::path::Path, name: &str, body: &str) {
    std::fs::write(
        dir.join(".conductor/workflows").join(format!("{name}.wf")),
        format!(
            "workflow {name} {{\n  meta {{\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n{body}\n}}\n"
        ),
    )
    .unwrap();
}

/// Register repo `r` at `repo_dir` and, optionally, worktree `wt` at a separate `wt_dir`.
/// Returns the worktree's id when one was registered.
fn register_repo_and_worktree_fixture(
    home: &std::path::Path,
    repo_dir: &std::path::Path,
    wt_dir: Option<&std::path::Path>,
) -> Option<String> {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let config = conductor_core::config::Config::default();
    let repo = conductor_core::repo::RepoManager::new(&conn, &config)
        .register(
            "r",
            repo_dir.to_str().unwrap(),
            "https://github.com/example/r.git",
            None,
        )
        .unwrap();
    wt_dir.map(|wt_dir| {
        let id = conductor_core::new_id();
        conn.execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES (?1, ?2, 'wt', 'feat/wt', ?3, 'active', '2026-01-01T00:00:00Z')",
            rusqlite::params![id, repo.id, wt_dir.to_str().unwrap()],
        )
        .unwrap();
        id
    })
}

fn add_repo_targeted_workflow(dir: &std::path::Path, name: &str) {
    std::fs::write(
        dir.join(".conductor/workflows").join(format!("{name}.wf")),
        format!(
            "workflow {name} {{\n  meta {{\n    trigger = \"manual\"\n    targets = [\"repo\"]\n  }}\n  call some-agent\n}}\n"
        ),
    )
    .unwrap();
}

/// Query one column of the single `workflow_runs` row.
fn only_run_column(home: &std::path::Path, column: &str) -> Option<String> {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    conn.query_row(&format!("SELECT {column} FROM workflow_runs"), [], |r| {
        r.get::<_, Option<String>>(0)
    })
    .unwrap()
}

#[test]
fn workflow_validate_from_main_checkout_and_subdir_passes() {
    let home = tempfile::tempdir().unwrap();
    let repo = setup_smoke_fixture("  call some-agent\n");
    register_repo_and_worktree_fixture(home.path(), repo.path(), None);
    let sub = repo.path().join(".conductor/workflows");
    for cwd in [repo.path(), sub.as_path()] {
        conductor_cmd(home.path())
            .current_dir(cwd)
            .args(["workflow", "validate", "smoke"])
            .assert()
            .success()
            .stdout(predicate::str::contains("PASS  smoke"));
    }
}

#[test]
fn workflow_validate_from_unregistered_dir_explains_the_options() {
    let home = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .current_dir(other.path())
        .args(["workflow", "validate", "smoke"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--path"))
        .stderr(predicate::str::contains("<repo> <worktree>"));
}

#[test]
fn workflow_validate_dry_run_from_main_checkout_smokes_a_repo_workflow() {
    let home = tempfile::tempdir().unwrap();
    let repo = setup_smoke_fixture("  call some-agent\n");
    add_repo_targeted_workflow(repo.path(), "repo-wf");
    let repo_id = {
        register_repo_and_worktree_fixture(home.path(), repo.path(), None);
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        conn.query_row("SELECT id FROM repos", [], |r| r.get::<_, String>(0))
            .unwrap()
    };
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["workflow", "validate", "repo-wf", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("SMOKE PASS  repo-wf"));
    assert_eq!(only_run_column(home.path(), "worktree_id"), None);
    assert_eq!(only_run_column(home.path(), "repo_id"), Some(repo_id));
}

#[test]
fn workflow_validate_dry_run_from_main_checkout_fails_a_worktree_workflow() {
    let home = tempfile::tempdir().unwrap();
    let repo = setup_smoke_fixture("  call some-agent\n");
    register_repo_and_worktree_fixture(home.path(), repo.path(), None);
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["workflow", "validate", "smoke", "--dry-run"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("needs a worktree"));
}

#[test]
fn workflow_validate_all_dry_run_from_main_checkout_skips_a_worktree_workflow() {
    let home = tempfile::tempdir().unwrap();
    let repo = setup_smoke_fixture("  call some-agent\n");
    add_repo_targeted_workflow(repo.path(), "repo-wf");
    register_repo_and_worktree_fixture(home.path(), repo.path(), None);
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["workflow", "validate", "--all", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("SMOKE SKIP  smoke"))
        .stdout(predicate::str::contains("SMOKE PASS  repo-wf"));
}

#[test]
fn workflow_validate_dry_run_path_to_a_worktree_records_its_id() {
    let home = tempfile::tempdir().unwrap();
    let repo = setup_smoke_fixture("  call some-agent\n");
    let wt = tempfile::tempdir().unwrap();
    let wt_id = register_repo_and_worktree_fixture(home.path(), repo.path(), Some(wt.path()));
    conductor_cmd(home.path())
        .args([
            "workflow",
            "validate",
            "smoke",
            "--dry-run",
            "--path",
            wt.path().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("SMOKE PASS  smoke"));
    assert_eq!(only_run_column(home.path(), "worktree_id"), wt_id);
}

fn smoke_args<'a>(dir: &'a tempfile::TempDir, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["workflow", "validate"];
    args.extend_from_slice(extra);
    args.extend(["--path", dir.path().to_str().unwrap()]);
    args
}

#[test]
fn workflow_validate_dry_run_named_workflow_fails_on_an_unfillable_required_input() {
    let dir = setup_smoke_fixture("  inputs {\n    target required\n  }\n  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["smoke", "--dry-run"]))
        .assert()
        .failure()
        .stdout(predicate::str::contains("SMOKE FAIL  smoke  start:"))
        .stdout(predicate::str::contains("Missing required input: 'target'"));
}

#[test]
fn workflow_validate_dry_run_all_skips_an_unfillable_required_input() {
    let dir = setup_smoke_fixture("  inputs {\n    target required\n  }\n  call some-agent\n");
    add_smoke_workflow(dir.path(), "plain", "  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all", "--dry-run"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("SMOKE SKIP  smoke"))
        .stdout(predicate::str::contains("SMOKE PASS  plain"));
}

#[test]
fn workflow_validate_dry_run_supplied_input_satisfies_a_required_input() {
    let dir = setup_smoke_fixture("  inputs {\n    target required\n  }\n  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(
            &dir,
            &["smoke", "--dry-run", "--input", "target=x"],
        ))
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "stopped at agent step 'some-agent'",
        ));
}

#[test]
fn workflow_validate_dry_run_unknown_ticket_id_input_is_not_linked_to_the_run() {
    // A `ticket_id` input naming no known ticket must stay a plain input: linking
    // it to the run would violate the workflow_runs.ticket_id foreign key.
    let dir = setup_smoke_fixture("  inputs {\n    ticket_id required\n  }\n  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(
            &dir,
            &["smoke", "--dry-run", "--input", "ticket_id=no-such-ticket"],
        ))
        .assert()
        .success()
        .stdout(predicate::str::contains("SMOKE PASS  smoke"));
}

#[test]
fn workflow_validate_dry_run_rejects_a_malformed_input() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(
            &dir,
            &["smoke", "--dry-run", "--input", "no-equals"],
        ))
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Invalid input format: 'no-equals'",
        ));
}

#[test]
fn workflow_validate_dry_run_with_templates_alone_is_rejected() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--templates", "--dry-run"]))
        .assert()
        .failure()
        .stderr(predicate::str::contains("templates can't be started"));
}

#[test]
fn workflow_validate_dry_run_all_exits_zero_when_every_workflow_passes_or_skips() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    add_smoke_workflow(
        dir.path(),
        "needs-input",
        "  inputs {\n    x required\n  }\n",
    );
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all", "--dry-run"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("SMOKE PASS  smoke"))
        .stdout(predicate::str::contains("SMOKE SKIP  needs-input"));
}

#[test]
fn workflow_validate_dry_run_all_exits_nonzero_when_one_workflow_fails() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    add_smoke_workflow(
        dir.path(),
        "bad-gate",
        "  gate bogus_gate {\n    prompt = \"ok?\"\n    timeout = \"1h\"\n    on_timeout = fail\n  }\n",
    );
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all", "--dry-run"]))
        .assert()
        .failure()
        .stdout(predicate::str::contains("SMOKE PASS  smoke"))
        .stdout(predicate::str::contains("bogus_gate"));
}

/// Every stdout line must be a JSON object: proves no human text leaks into `--json`.
fn json_lines(stdout: &[u8]) -> Vec<serde_json::Value> {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {l:?}"));
            assert!(v.is_object(), "{l}");
            v
        })
        .collect()
}

fn find_report<'a>(reports: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    reports
        .iter()
        .find(|r| r["workflow"] == name)
        .unwrap_or_else(|| panic!("no report for {name}: {reports:?}"))
}

#[test]
fn workflow_validate_dry_run_json_named_pass() {
    let dir = setup_smoke_fixture(
        "  script quiet {\n    run = \".conductor/scripts/quiet.sh\"\n  }\n  call some-agent\n",
    );
    let out = conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["smoke", "--dry-run", "--json"]))
        .output()
        .unwrap();
    assert!(out.status.success());
    let reports = json_lines(&out.stdout);
    assert_eq!(reports.len(), 1);
    let r = &reports[0];
    assert_eq!(r["workflow"], "smoke");
    assert_eq!(r["status"], "pass");
    assert!(r["run_id"].is_string(), "{r}");
    assert_eq!(r["stopped_at"]["workflow"], "smoke");
    assert_eq!(r["stopped_at"]["step"], "some-agent");
    assert_eq!(r["stopped_at"]["kind"], "agent");
    assert_eq!(r["warnings"], serde_json::json!([]));
    assert!(r["error"].is_null());
    assert_eq!(r["missing_inputs"], serde_json::json!([]));
}

#[test]
fn workflow_validate_dry_run_json_named_fail() {
    let dir = setup_smoke_fixture(
        "  gate bogus_gate {\n    prompt = \"ok?\"\n    timeout = \"1h\"\n    on_timeout = fail\n  }\n",
    );
    let out = conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["smoke", "--dry-run", "--json"]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let reports = json_lines(&out.stdout);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["status"], "fail");
    assert!(reports[0]["error"].as_str().unwrap().contains("bogus_gate"));
    assert!(reports[0]["run_id"].is_null());
}

#[test]
fn workflow_validate_dry_run_json_named_missing_input_is_a_failure_with_the_input_listed() {
    let dir = setup_smoke_fixture("  inputs {\n    target required\n  }\n  call some-agent\n");
    let out = conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["smoke", "--dry-run", "--json"]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let reports = json_lines(&out.stdout);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["status"], "fail");
    assert_eq!(reports[0]["missing_inputs"], serde_json::json!(["target"]));
    assert!(reports[0]["error"]
        .as_str()
        .unwrap()
        .contains("Missing required input"));
}

#[test]
fn workflow_validate_dry_run_json_all_skips_a_missing_input() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    add_smoke_workflow(
        dir.path(),
        "needs-input",
        "  inputs {\n    x required\n  }\n",
    );
    let out = conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all", "--dry-run", "--json"]))
        .output()
        .unwrap();
    assert!(out.status.success());
    let reports = json_lines(&out.stdout);
    assert_eq!(reports.len(), 2);
    let skipped = find_report(&reports, "needs-input");
    assert_eq!(skipped["status"], "skip");
    assert_eq!(skipped["missing_inputs"], serde_json::json!(["x"]));
    assert_eq!(find_report(&reports, "smoke")["status"], "pass");
}

#[test]
fn workflow_validate_dry_run_json_all_skips_a_worktree_workflow_from_the_main_checkout() {
    let home = tempfile::tempdir().unwrap();
    let repo = setup_smoke_fixture("  call some-agent\n");
    add_repo_targeted_workflow(repo.path(), "repo-wf");
    register_repo_and_worktree_fixture(home.path(), repo.path(), None);
    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["workflow", "validate", "--all", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let reports = json_lines(&out.stdout);
    let skipped = find_report(&reports, "smoke");
    assert_eq!(skipped["status"], "skip");
    assert!(skipped["error"]
        .as_str()
        .unwrap()
        .contains("needs a worktree"));
    assert_eq!(find_report(&reports, "repo-wf")["status"], "pass");
}

#[test]
fn workflow_validate_dry_run_json_all_reports_a_static_failure() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    add_smoke_workflow(
        dir.path(),
        "bad-gate",
        "  gate bogus_gate {\n    prompt = \"ok?\"\n    timeout = \"1h\"\n    on_timeout = fail\n  }\n",
    );
    let out = conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all", "--dry-run", "--json"]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let reports = json_lines(&out.stdout);
    assert_eq!(reports.len(), 2);
    assert_eq!(find_report(&reports, "smoke")["status"], "pass");
    assert_eq!(find_report(&reports, "bad-gate")["status"], "fail");
}

#[test]
fn workflow_validate_json_requires_dry_run() {
    let dir = setup_smoke_fixture("  call some-agent\n");
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["smoke", "--json"]))
        .assert()
        .failure()
        .stderr(predicate::str::contains("--dry-run"));
}

#[test]
fn notify_events_json_lists_every_event_with_fields() {
    let dir = tempfile::tempdir().unwrap();
    // `notify` is the short alias; `notifications` is the long name.
    for group in ["notify", "notifications"] {
        let out = conductor_cmd(dir.path())
            .args([group, "events", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{group} events --json failed");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let events = v.as_array().unwrap();
        let names: Vec<&str> = events.iter().map(|e| e["name"].as_str().unwrap()).collect();
        let expected: Vec<&str> = conductor_core::notify::EVENTS
            .iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, expected);
        let gate = events.iter().find(|e| e["name"] == "gate.waiting").unwrap();
        assert!(gate["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["env"] == "RUNKON_NOTIFY_FIELD_STEP_NAME"));
    }
}

#[test]
fn notify_events_text_lists_gate_waiting() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["notify", "events"])
        .assert()
        .success()
        .stdout(predicate::str::contains("gate.waiting"))
        .stdout(predicate::str::contains("RUNKON_NOTIFY_FIELD_STEP_NAME"));
}

#[cfg(unix)]
mod usage_probe {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A stub `claude` that records its argv (not for `--version`, which startup runs), then emits a
    /// rate_limit_event and a result line.
    fn stub_claude(bin_dir: &Path, argv_file: &Path) {
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = \"--version\" ] && exit 0\necho \"$@\" > '{}'\n\
             echo '{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"allowed\",\"unifiedWindows\":{{\"five_hour\":{{\"utilization\":0.42,\"resetsAt\":4102444800}},\"seven_day\":{{\"utilization\":0.1,\"resetsAt\":4102444800}}}}}}}}'\n\
             echo '{{\"type\":\"result\",\"result\":\"ok\"}}'\n",
            argv_file.display()
        );
        let p = bin_dir.join("claude");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn cmd_with_path(home: &Path, extra: &[&Path]) -> Command {
        let mut cmd = Command::cargo_bin("conductor").unwrap();
        common::apply_fixed_env(&mut cmd, home, extra);
        cmd
    }

    #[test]
    fn refresh_records_a_new_reading() {
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let argv = bin.path().join("argv.txt");
        stub_claude(bin.path(), &argv);

        let out = cmd_with_path(home.path(), &[bin.path()])
            .args(["usage", "--refresh", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["reading"]["five_hour"]["used_percentage"], 42.0);
        assert_eq!(v["estimate"]["probed"], true);

        let args = std::fs::read_to_string(&argv).unwrap();
        assert!(args.contains("-p"), "{args}");
        assert!(args.contains("--model haiku"), "{args}");
        assert!(args.contains("--tools"), "{args}");

        // The reading was stored: a probe-free read sees it.
        std::fs::write(home.path().join("config.toml"), "[usage]\nprobe = false\n").unwrap();
        let out = cmd_with_path(home.path(), &[])
            .args(["usage", "--json"])
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["reading"]["five_hour"]["used_percentage"], 42.0);
    }

    #[test]
    fn no_probe_when_probe_is_false() {
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let marker = bin.path().join("ran.txt");
        stub_claude(bin.path(), &marker);
        std::fs::write(home.path().join("config.toml"), "[usage]\nprobe = false\n").unwrap();

        cmd_with_path(home.path(), &[bin.path()])
            .arg("usage")
            .assert()
            .success()
            .stdout(predicate::str::contains("No usage readings recorded yet."));
        assert!(!marker.exists(), "the stub claude ran");
    }

    #[test]
    fn refresh_without_claude_fails() {
        let home = tempfile::tempdir().unwrap();
        cmd_with_path(home.path(), &[])
            .args(["usage", "--refresh"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("claude"));
    }
}

/// #3491: the usage admission check before a run starts, and `usage check`.
#[cfg(unix)]
mod usage_admission {
    use super::*;

    /// A worktree fixture with an `agentic` workflow (one agent step), a home
    /// with `probe = false`, and a 5-hour reading of 89% that resets in 5 hours:
    /// the default run size ($5 x 2.5 pts/$) pushes the projection over 90%.
    fn nearly_full_fixture() -> (tempfile::TempDir, tempfile::TempDir) {
        let wt = tempfile::tempdir().unwrap();
        let wf_dir = wt.path().join(".conductor").join("workflows");
        let agents_dir = wt.path().join(".conductor").join("agents");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            wf_dir.join("agentic.wf"),
            "workflow agentic {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call reviewer\n}\n",
        )
        .unwrap();
        std::fs::write(
            agents_dir.join("reviewer.md"),
            "---\nrole: reviewer\n---\n\nReview the change.\n",
        )
        .unwrap();

        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), "[usage]\nprobe = false\n").unwrap();
        register_worktree_fixture(home.path(), wt.path());
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        // The `conductor` it runs reads the real clock (#4448): the reading is taken at that
        // clock, and its windows reset hours later, which no slow test or clock step reaches.
        let now = chrono::Utc::now();
        let reset = (now + chrono::Duration::hours(5)).timestamp();
        let reading = conductor_core::usage::parse_rate_limit_event(&serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {"status": "allowed", "unifiedWindows": {
                "five_hour": {"utilization": 0.89, "resetsAt": reset},
                "seven_day": {"utilization": 0.10, "resetsAt": reset + 400_000}}}
        }))
        .unwrap();
        conductor_core::usage::record_reading(&conn, None, &reading, now).unwrap();
        (home, wt)
    }

    fn check_json(home: &std::path::Path) -> serde_json::Value {
        let out = conductor_cmd(home)
            .args(["usage", "check", "agentic", "--repo", "r", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "usage check must exit 0 even when refusing: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    #[test]
    fn usage_check_reports_a_refusal_as_json_and_exits_zero() {
        let (home, _wt) = nearly_full_fixture();
        let v = check_json(home.path());
        assert_eq!(v["admitted"], false);
        assert_eq!(v["reason"], "five_hour_over");
        assert_eq!(v["five_hour"]["threshold_pct"], 90.0);
        assert!(v["five_hour"]["resets_at"].is_string());
    }

    #[test]
    fn run_is_refused_with_the_numbers_and_creates_no_run() {
        let (home, _wt) = nearly_full_fixture();
        conductor_cmd(home.path())
            .args(["workflow", "run", "agentic", "r", "wt"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("Not starting 'agentic'"))
            .stderr(predicate::str::contains("90%"))
            .stderr(predicate::str::contains("--force"));
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM workflow_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "a refused run must leave no run record");
    }

    /// #3690: `run --wait` exits 71 on a refusal, before any run exists, and
    /// prints no run ID line.
    #[test]
    fn run_wait_refusal_exits_71_and_creates_no_run() {
        let (home, _wt) = nearly_full_fixture();
        let out = conductor_cmd(home.path())
            .args(["workflow", "run", "agentic", "r", "wt", "--wait", "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(71));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Not starting 'agentic'"),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("run_id"),
            "stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM workflow_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "a refused run must leave no run record");
    }

    #[test]
    fn force_starts_the_run_and_records_the_decision_check_would_make() {
        let (home, _wt) = nearly_full_fixture();
        let checked = check_json(home.path());
        // The run itself fails (no `claude` on the pinned PATH); only the
        // recorded admission matters here.
        let _ = conductor_cmd(home.path())
            .args(["workflow", "run", "agentic", "r", "wt", "--force"])
            .output()
            .unwrap();
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        let json: String = conn
            .query_row(
                "SELECT usage_admission FROM workflow_runs ORDER BY started_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("the forced run records its admission");
        let recorded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(recorded["forced"], true);
        assert_eq!(recorded["admitted"], true);
        assert_eq!(recorded["reason"], checked["reason"]);
        assert_eq!(
            recorded["five_hour"]["projected_pct"],
            checked["five_hour"]["projected_pct"]
        );
    }

    #[test]
    fn dry_runs_are_never_checked() {
        let (home, _wt) = nearly_full_fixture();
        let _ = conductor_cmd(home.path())
            .args(["workflow", "run", "agentic", "r", "wt", "--dry-run"])
            .output()
            .unwrap();
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        let admission: Option<String> = conn
            .query_row(
                "SELECT usage_admission FROM workflow_runs ORDER BY started_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("a dry run was started");
        assert!(admission.is_none(), "dry runs skip the admission check");
    }
}

// ---------------------------------------------------------------------------
// Usage-limit waiter (#3492)
// ---------------------------------------------------------------------------

/// A failed run of the `hello` workflow (its script fails until `marker` exists),
/// attached to a registered repo and worktree so it can be resumed, with a
/// `resume_after` of `resume_after`. Returns the fixture dir (kept alive) and the run id.
#[cfg(unix)]
fn failed_usage_limit_run(
    home: &std::path::Path,
    resume_after: Option<&str>,
) -> (tempfile::TempDir, std::path::PathBuf, String) {
    std::fs::write(
        home.join("config.toml"),
        "[usage]\nenabled = false\nprobe = false\nauto_resume_jitter_secs = 0\n",
    )
    .unwrap();
    let fixture = setup_valid_workflow_fixture();
    let marker = fixture.path().join("marker");
    std::fs::write(
        fixture.path().join(".conductor/scripts/greet.sh"),
        format!(
            "#!/bin/sh\n[ -f {} ] || exit 1\necho hi\n",
            marker.display()
        ),
    )
    .unwrap();
    let dir = fixture.path().to_str().unwrap();
    let spec = serde_json::json!({
        "kind": "run", "workflow_name": "hello", "working_dir": dir, "repo_path": dir,
    });
    let out = launch_detached(home, &spec.to_string());
    let reply = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "launch failed: {reply:?}");
    let run_id = launched_run_id(&reply);
    let wt_id =
        register_repo_and_worktree_fixture(home, fixture.path(), Some(fixture.path())).unwrap();
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM workflow_runs WHERE id = ?1",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("no row for {run_id}: {e}; launch output: {reply:?}"));
    assert_eq!(status, "failed", "the first attempt must fail: {reply}");
    conn.execute(
        "UPDATE workflow_runs SET worktree_id = ?1, \
         repo_id = (SELECT repo_id FROM worktrees WHERE id = ?1), resume_after = ?2 WHERE id = ?3",
        rusqlite::params![wt_id, resume_after, run_id],
    )
    .unwrap();
    (fixture, marker, run_id)
}

#[cfg(unix)]
fn run_cols(home: &std::path::Path, run_id: &str) -> (String, Option<String>, Option<i64>, i64) {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    conn.query_row(
        "SELECT status, resume_after, resume_waiter_pid, usage_limit_resumes \
         FROM workflow_runs WHERE id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

#[cfg(unix)]
#[test]
fn usage_waiter_resumes_the_run_after_the_reset_time() {
    let home = tempfile::tempdir().unwrap();
    // The real clock (#4448): this waits for the `conductor` it runs to sleep until a reset
    // 3 s away, which it can only do on the real clock. The waiter re-reads the clock while it
    // sleeps, so a clock set back makes it sleep longer, not wake early.
    let after = chrono::Utc::now() + chrono::Duration::seconds(3);
    let after_ts = after.to_rfc3339();
    let (_fx, marker, run_id) = failed_usage_limit_run(home.path(), Some(&after_ts));
    std::fs::write(&marker, "").unwrap();

    conductor_cmd(home.path())
        .args(["workflow", "resume", &run_id, "--after", &after_ts])
        .assert()
        .success()
        .stdout(predicate::str::contains("completed successfully"));
    // Compare with the reset time, not with how long the command took: the setup above
    // (launching and failing a run) can use up most of the 3 s under load (#3605).
    let finished = chrono::Utc::now();
    assert!(
        finished >= after,
        "the waiter must sleep until the reset time ({after_ts}), but the resume finished at {}",
        finished.to_rfc3339()
    );
    let (status, resume_after, pid, resumes) = run_cols(home.path(), &run_id);
    assert_eq!(status, "completed");
    assert_eq!((resume_after, pid, resumes), (None, None, 1));
}

#[cfg(unix)]
#[test]
fn usage_waiter_does_nothing_when_the_run_was_cancelled_or_resumed_first() {
    let home = tempfile::tempdir().unwrap();
    // The `conductor` it runs reads the real clock (#4448): a reset an hour away, which no slow
    // test or clock step reaches. The waiter doesn't wait for it: it finds nothing to wait for.
    let after = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let (_fx, _marker, run_id) = failed_usage_limit_run(home.path(), Some(&after));
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();

    // Resumed by someone else: the pending resume was cleared.
    conn.execute("UPDATE workflow_runs SET resume_after = NULL", [])
        .unwrap();
    conductor_cmd(home.path())
        .args(["workflow", "resume", &run_id, "--after", &after])
        .assert()
        .success()
        .stdout(predicate::str::contains("Not waiting"));
    assert_eq!(run_cols(home.path(), &run_id).0, "failed");

    // Cancelled.
    conn.execute(
        "UPDATE workflow_runs SET status = 'cancelled', resume_after = ?1",
        [&after],
    )
    .unwrap();
    conductor_cmd(home.path())
        .args(["workflow", "resume", &run_id, "--after", &after])
        .assert()
        .success()
        .stdout(predicate::str::contains("Not waiting"));
    assert_eq!(run_cols(home.path(), &run_id).0, "cancelled");
}

#[cfg(unix)]
#[test]
fn cancel_kills_the_usage_waiter() {
    let home = tempfile::tempdir().unwrap();
    // The `conductor` it runs reads the real clock (#4448): a reset an hour away.
    let after = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let (_fx, _marker, run_id) = failed_usage_limit_run(home.path(), Some(&after));

    let mut waiter = conductor_cmd(home.path())
        .args(["workflow", "resume", &run_id, "--after", &after])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // The waiter records its pid on the run when it claims it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while run_cols(home.path(), &run_id).2.is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the waiter never claimed the run"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(
        run_cols(home.path(), &run_id).2,
        Some(i64::from(waiter.id()))
    );

    conductor_cmd(home.path())
        .args(["workflow", "cancel", &run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("waiter was stopped"));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while waiter.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = waiter.kill();
            panic!("cancelling the run did not stop the waiter");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let (status, resume_after, pid, _) = run_cols(home.path(), &run_id);
    assert_eq!(
        (status.as_str(), resume_after, pid),
        ("cancelled", None, None)
    );
}

#[cfg(unix)]
#[test]
fn run_show_and_workflow_active_show_the_resume_time() {
    let home = tempfile::tempdir().unwrap();
    // The `conductor` it runs reads the real clock (#4448): a reset two hours away.
    let after = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
    let (_fx, _marker, run_id) = failed_usage_limit_run(home.path(), Some(&after));
    conductor_cmd(home.path())
        .args(["workflow", "run-show", &run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage limit: can resume after"));
    conductor_cmd(home.path())
        .args(["workflow", "active"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Waiting for a usage reset"))
        .stdout(predicate::str::contains(&run_id));
}

/// A `gh` stand-in on PATH: `issue list` and `api graphql` answer from payload files the
/// test rewrites between syncs; everything else answers with an empty list.
#[cfg(unix)]
#[test]
fn tickets_sync_records_and_replaces_github_dependency_edges() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    let issues = stub.path().join("issues.json");
    let graphql = stub.path().join("graphql.json");
    let gh = stub.path().join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"issue list\") cat {} ;;\n  \"api graphql\") cat {} ;;\n  *) echo '[]' ;;\nesac\n",
            issues.display(),
            graphql.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let issue = |n: u32, body: &str| {
        serde_json::json!({
            "number": n, "title": format!("Issue {n}"), "body": body, "labels": [],
            "assignees": [], "state": "OPEN", "milestone": null,
            "url": format!("https://github.com/example/myrepo/issues/{n}"),
        })
    };
    let write_issues = |two_body: &str| {
        let list = serde_json::json!([
            issue(1, "Part 1/2 of #9."),
            issue(2, two_body),
            issue(3, ""),
            issue(4, ""),
            issue(5, ""),
        ]);
        std::fs::write(&issues, list.to_string()).unwrap();
    };
    let write_relation = |blockers: &[u32]| {
        let nodes: Vec<_> = blockers
            .iter()
            .map(|n| {
                serde_json::json!({
                    "number": n,
                    "repository": {"owner": {"login": "example"}, "name": "myrepo"},
                })
            })
            .collect();
        let mut repository = serde_json::Map::new();
        for n in 1..=5 {
            let nodes = if n == 2 { nodes.clone() } else { vec![] };
            repository.insert(
                format!("i{n}"),
                serde_json::json!({"blockedBy": {"nodes": nodes}}),
            );
        }
        let payload = serde_json::json!({"data": {"repository": repository}});
        std::fs::write(&graphql, payload.to_string()).unwrap();
    };
    let cmd = || {
        let mut cmd = Command::cargo_bin("conductor").unwrap();
        common::apply_fixed_env(&mut cmd, home.path(), &[stub.path()]);
        cmd
    };
    let get_two = || {
        let out = cmd().args(["tickets", "get", "2"]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };

    let checkout = tempfile::tempdir().unwrap();
    cmd()
        .args(["repo", "register", "https://github.com/example/myrepo.git"])
        .arg("--local-path")
        .arg(checkout.path())
        .assert()
        .success();

    // First sync: a body line and a native relation each record an edge.
    write_issues("Part 2/2 of #9. Depends on part 1; Blocked by #4.");
    write_relation(&[3]);
    cmd().args(["tickets", "sync"]).assert().success();
    let shown = get_two();
    assert!(
        shown.contains("Blocked by: #1 Issue 1 [open] (github_body)"),
        "{shown}"
    );
    assert!(
        shown.contains("Blocked by: #4 Issue 4 [open] (github_body)"),
        "{shown}"
    );
    assert!(
        shown.contains("Blocked by: #3 Issue 3 [open] (github_relation)"),
        "{shown}"
    );

    // A declared edge (as `conductor_upsert_ticket` writes) sits alongside.
    let conn = rusqlite::Connection::open(home.path().join("conductor.db")).unwrap();
    conn.execute(
        "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type, origin) \
         SELECT f.id, t.id, 'blocks', 'declared' FROM tickets f, tickets t \
         WHERE f.source_id = '5' AND t.source_id = '2'",
        [],
    )
    .unwrap();
    drop(conn);

    // Second sync without the line and the relation: the GitHub edges go, the declared one stays.
    write_issues("Part 2/2 of #9.");
    write_relation(&[]);
    cmd().args(["tickets", "sync"]).assert().success();
    let shown = get_two();
    assert!(!shown.contains("github_body"), "{shown}");
    assert!(!shown.contains("github_relation"), "{shown}");
    assert!(
        shown.contains("Blocked by: #5 Issue 5 [open] (declared)"),
        "{shown}"
    );
}

/// A ticket that GitHub links as blocked by an issue of a repo that isn't registered (#4324).
#[cfg(unix)]
#[test]
fn a_ticket_waits_for_an_open_blocker_in_an_unregistered_repo() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    let issues = stub.path().join("issues.json");
    let graphql = stub.path().join("graphql.json");
    let gh = stub.path().join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"issue list\") cat {} ;;\n  \"api graphql\") cat {} ;;\n  \"api repos/example/myrepo/issues/1\") echo '{{\"title\":\"Issue 1\",\"body\":\"\",\"labels\":[],\"user\":{{\"login\":\"owner\"}},\"author_association\":\"OWNER\"}}' ;;\n  *) echo '[]' ;;\nesac\n",
            issues.display(),
            graphql.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let list = serde_json::json!([{
        "number": 1, "title": "Issue 1", "body": "", "labels": [], "assignees": [],
        "state": "OPEN", "milestone": null,
        "url": "https://github.com/example/myrepo/issues/1",
    }]);
    std::fs::write(&issues, list.to_string()).unwrap();
    // The answer to the sync's question about issue 1, and to the queue's about its blocker.
    let answer = serde_json::json!({"data": {
        "repository": {"i1": {"blockedBy": {
            "totalCount": 1,
            "pageInfo": {"hasNextPage": false},
            "nodes": [{
                "number": 402, "state": "OPEN", "stateReason": null, "title": "Blocker",
                "repository": {"owner": {"login": "runkon"}, "name": "runkon"},
            }],
        }}},
        "r0": {"issue": {"state": "OPEN", "stateReason": null, "title": "Blocker"}},
    }});
    std::fs::write(&graphql, answer.to_string()).unwrap();

    let run = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("conductor").unwrap();
        common::apply_fixed_env(&mut cmd, home.path(), &[stub.path()]);
        cmd.args(args).assert().success()
    };
    let checkout = tempfile::tempdir().unwrap();
    let path = checkout.path().to_str().unwrap();
    let url = "https://github.com/example/myrepo.git";
    run(&["repo", "register", url, "--local-path", path]);
    run(&["tickets", "sync"]);

    let reason = "runkon/runkon#402 is open; that repo isn't registered";
    let add = [
        "queue",
        "add",
        "myrepo",
        "1",
        "--base",
        "main",
        "--no-check",
    ];
    run(&add).stdout(predicate::str::contains(format!(
        "myrepo#1 waits: {reason}"
    )));
    run(&["queue", "status"])
        .stdout(predicate::str::contains("pending"))
        .stdout(predicate::str::contains(reason));

    run(&["queue", "approve", "myrepo#1"]).stdout(predicate::str::contains(reason));
    run(&["queue", "status"])
        .stdout(predicate::str::contains("ready"))
        .stdout(predicate::str::contains(reason).not());
}

/// `tickets sync` asks the API server to sync the milestones of each GitHub repo it synced, and
/// of no other (#4574).
#[cfg(unix)]
#[test]
fn tickets_sync_asks_for_a_milestone_sync_of_the_github_repos() {
    use conductor_core::milestones::{repos_to_sync, SyncReason};
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    let gh = stub.path().join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh
echo '[]'
",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("conductor").unwrap();
        common::apply_fixed_env(&mut cmd, home.path(), &[stub.path()]);
        cmd.args(args).assert().success()
    };
    let on_github = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let github_path = on_github.path().to_str().unwrap();
    let other_path = elsewhere.path().to_str().unwrap();
    let github = "https://github.com/example/myrepo.git";
    let other = "https://gitlab.com/example/other.git";
    run(&["repo", "register", github, "--local-path", github_path]);
    run(&["repo", "register", other, "--local-path", other_path]);
    run(&["tickets", "sync"]);

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let config = conductor_core::config::Config::default();
    let repos = conductor_core::repo::RepoManager::new(&conn, &config);
    let myrepo = repos.get_by_slug("myrepo").unwrap();
    repos.get_by_slug("other").unwrap();
    let requested = repos_to_sync(&conn, SyncReason::Requested, chrono::Utc::now()).unwrap();
    assert_eq!(requested, [myrepo.id]);
}

#[test]
fn pipeline_drift_exit_status_and_json() {
    let home = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    git_fixture(base.path(), &["init", "-q", "-b", "main"]);
    write_fixture(base.path(), ".conductor/scripts/a.sh", "echo a\n");
    write_fixture(base.path(), ".conductor/workflows/t.wf", "one\n");
    git_fixture(base.path(), &["add", "-A"]);
    git_fixture(base.path(), &["commit", "-q", "-m", "base"]);
    git_fixture(base.path(), &["tag", "v9.9.9"]);

    let repo = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q", "-b", "main"]);
    write_fixture(repo.path(), ".conductor/scripts/a.sh", "echo a\n");
    write_fixture(repo.path(), ".conductor/workflows/t.wf", "one\ntwo\n");
    write_fixture(repo.path(), ".conductor/prompts/mine.md", "mine\n");

    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .env("CONDUCTOR_PIPELINE_BASE_URL", base.path())
        .args(["pipeline", "drift", "--base", "v9.9.9", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["unchanged"], serde_json::json!(["scripts/a.sh"]));
    assert_eq!(v["overrides"][0]["path"], "workflows/t.wf");
    assert_eq!(v["overrides"][0]["added"], 1);
    assert_eq!(v["repo_only"], serde_json::json!(["prompts/mine.md"]));
    assert_eq!(v["missing"], serde_json::json!([]));
    assert_eq!(v["drift"], true);

    // Identical tree: exit 0.
    write_fixture(repo.path(), ".conductor/workflows/t.wf", "one\n");
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .env("CONDUCTOR_PIPELINE_BASE_URL", base.path())
        .args(["pipeline", "drift", "--base", "v9.9.9"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 repo-only"));
}

#[test]
fn pipeline_fetch_errors_are_clear() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q", "-b", "main"]);

    // No pin and no version.
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "fetch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no pipeline.toml"));

    // A malformed version never reaches the network.
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "fetch", "0.24"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("X.Y.Z"));

    // An invalid pin names the file and the key.
    write_fixture(
        repo.path(),
        ".conductor/pipeline.toml",
        "base = \"0.24.0\"\nbogus = 1\n",
    );
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "fetch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("pipeline.toml").and(predicate::str::contains("bogus")));
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "drift"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("bogus"));
}

#[test]
fn pipeline_verify_config_prints_shell_and_json() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    write_fixture(
        repo.path(),
        ".conductor/verify.toml",
        "conductor = \"my-conductor --x\"\ntemplates = \"tpl/\"\n\n[features]\nalpha = [\"f1\", \"f2\"]\n",
    );

    // --format sh (the default) from the repo's directory.
    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "verify-config"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sh = String::from_utf8(out.stdout.clone()).unwrap();
    assert!(
        sh.starts_with("VC_CONDUCTOR=('my-conductor' '--x')\n"),
        "{sh}"
    );
    assert!(
        sh.contains("\nVC_CONFIG_FILE='.conductor/verify.toml'\n"),
        "{sh}"
    );
    assert!(sh.contains("\nVC_TEMPLATES='tpl'\n"), "{sh}");
    assert!(
        sh.contains("\nVC_FEATURES='alpha\tf1\nalpha\tf2'\n"),
        "{sh}"
    );
    assert!(out.stderr.is_empty(), "{out:?}");

    // --repo names the directory; --format json.
    let out = conductor_cmd(home.path())
        .args(["pipeline", "verify-config", "--format", "json", "--repo"])
        .arg(repo.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["conductor"], serde_json::json!(["my-conductor", "--x"]));
    assert_eq!(v["features"][0]["key"], "alpha");
    assert_eq!(v["features"][0]["values"], serde_json::json!(["f1", "f2"]));
    assert!(v["config_file"]
        .as_str()
        .unwrap()
        .ends_with(".conductor/verify.toml"));

    // No file: the defaults, with an empty VC_CONFIG_FILE.
    let empty = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .current_dir(empty.path())
        .args(["pipeline", "verify-config", "--format", "sh"])
        .assert()
        .success()
        .stdout(
            predicate::str::starts_with("VC_CONDUCTOR=('conductor')\n")
                .and(predicate::str::contains("\nVC_CONFIG_FILE=''\n")),
        );
    // It never creates the conductor home's database.
    assert!(!home.path().join("conductor.db").exists());
}

/// A name in `[agents] can_push` without an agent file is a warning, and nothing else changes
/// (#4786).
#[test]
fn pipeline_verify_config_warns_about_a_can_push_name_without_an_agent_file() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    write_fixture(repo.path(), ".conductor/verify.toml", "");
    write_fixture(
        repo.path(),
        ".conductor/pipeline.toml",
        "[agents]\ncan_push = [\"sync-docs\", \"local\", \"gone\"]\n",
    );
    let agent = "---\nrole: actor\n---\n\nAn agent.\n";
    write_fixture(repo.path(), ".conductor/agents/sync-docs.md", agent);
    write_fixture(
        repo.path(),
        ".conductor/workflows/wf/agents/local.md",
        agent,
    );
    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "verify-config"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stdout.starts_with(b"VC_CONDUCTOR="), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    let warnings: Vec<&str> = stderr.lines().collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].starts_with("WARNING: "), "{stderr}");
    assert!(
        warnings[0].ends_with("[agents] can_push names 'gone', which has no agent file"),
        "{stderr}"
    );
}

/// Verify's progress lines go to stderr; stdout stays the one FLOW_OUTPUT block (#4329).
#[test]
fn pipeline_verify_reports_progress_on_stderr_only() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git_fixture(repo, &["init", "-q", "-b", "main"]);
    write_fixture(
        repo,
        ".conductor/verify.toml",
        "[commands]\nlint = [\"echo linted\"]\ntest = [\"echo tested\"]\n",
    );
    write_fixture(repo, "src/x.c", "int x;\n");
    git_fixture(repo, &["add", "-A"]);
    git_fixture(repo, &["commit", "-q", "-m", "base"]);
    git_fixture(repo, &["checkout", "-q", "-b", "feat"]);
    write_fixture(repo, "src/x.c", "int x = 1;\n");
    git_fixture(repo, &["commit", "-q", "-am", "change"]);

    let out = conductor_cmd(home.path())
        .args(["pipeline", "verify", "--base", "main", "--repo"])
        .arg(repo)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let json = stdout
        .strip_prefix("<<<FLOW_OUTPUT>>>\n")
        .and_then(|s| s.strip_suffix("\n<<<END_FLOW_OUTPUT>>>\n"))
        .unwrap_or_else(|| panic!("not one block: {stdout}"));
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(v["passed"], true, "{v}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    let progress: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("<<<PROGRESS>>>"))
        .collect();
    assert_eq!(
        progress,
        [
            r#"<<<PROGRESS>>> {"doing":"lint: echo linted"}"#,
            r#"<<<PROGRESS>>> {"doing":"test: echo tested"}"#,
        ],
        "{stderr}"
    );
}

/// A repo on branch `feat` off `main` whose `[commands] test` is `test`.
fn verify_cmd_repo(repo: &std::path::Path, test: &str) {
    git_fixture(repo, &["init", "-q", "-b", "main"]);
    write_fixture(
        repo,
        ".conductor/verify.toml",
        format!("[commands]\ntest = [{}]\n", serde_json::json!(test)),
    );
    write_fixture(repo, "src/x.c", "int x;\n");
    git_fixture(repo, &["add", "-A"]);
    git_fixture(repo, &["commit", "-q", "-m", "base"]);
    git_fixture(repo, &["checkout", "-q", "-b", "feat"]);
    write_fixture(repo, "src/x.c", "int x = 1;\n");
    git_fixture(repo, &["commit", "-q", "-am", "change"]);
}

/// The summary of `pipeline script tests` in a `pipeline verify` with the conductor home `home` and
/// the variables `env`. The repo is a new one each time, so that no kept pass is used again. Its
/// run.sh fails when it isn't given the job count the summary names.
fn script_tests_summary(home: &std::path::Path, env: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    verify_cmd_repo(repo, "true");
    write_fixture(repo, ".conductor/scripts/foo.sh", "echo foo\n");
    write_fixture(
        repo,
        ".conductor/tests/run.sh",
        "echo \"passed: ${RUN_JOBS:-0}, failed: 0\"\n",
    );
    git_fixture(repo, &["add", "-A"]);
    git_fixture(repo, &["commit", "-q", "-m", "scripts"]);
    let out = conductor_cmd(home)
        .envs(env.iter().copied())
        .args([
            "pipeline", "verify", "--stage", "test", "--base", "main", "--repo",
        ])
        .arg(repo)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v = the_one_block(&out.stdout);
    let checks = v["checks"].as_array().unwrap();
    let check = checks
        .iter()
        .find(|c| c["name"] == "pipeline script tests")
        .unwrap_or_else(|| panic!("no script tests: {v}"));
    let summary = check["summary"].as_str().unwrap().to_string();
    let given = summary
        .strip_prefix("passed: ")
        .and_then(|s| s.split(',').next())
        .unwrap_or_else(|| panic!("not run.sh's line: {summary}"));
    assert!(
        summary.contains(&format!("; RUN_JOBS={given}")),
        "{summary}"
    );
    summary
}

/// `RUN_JOBS` on this machine with `places` places in the `compute` pool.
fn jobs_with_places(places: u32) -> String {
    use conductor_core::pipeline::verify_run::script_select::{cpus, run_jobs};
    format!("; RUN_JOBS={}", run_jobs(None, cpus(), places))
}

/// Verify shares the cores by the size `queue pool list` shows for `compute`, a live one included,
/// and a `RUN_JOBS` that is set wins over it (#4738).
#[test]
fn pipeline_verify_takes_the_compute_size_that_the_pool_list_shows() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let conn = conductor_core::test_helpers::open_test_db_file(&home.join("conductor.db"));
    conductor_core::queue::record_pool_sizes(&conn, &[("compute", 2)]);
    drop(conn);
    for live in [1, 3] {
        conductor_cmd(home)
            .args(["queue", "pool", "set", "compute", &live.to_string()])
            .assert()
            .success();
        let out = conductor_cmd(home)
            .args(["queue", "pool", "list", "--json"])
            .output()
            .unwrap();
        let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let pools = list["pools"].as_array().unwrap();
        let compute = pools.iter().find(|p| p["key"] == "compute").unwrap();
        let shown = compute["size"]["places"].as_u64().unwrap();
        assert_eq!(shown, live, "{list}");

        let summary = script_tests_summary(home, &[]);
        let expected = jobs_with_places(u32::try_from(shown).unwrap());
        assert!(summary.ends_with(&expected), "{summary}, not {expected}");
    }
    // This machine's share is one number, so it can't be both.
    for jobs in ["5", "7"] {
        let summary = script_tests_summary(home, &[("RUN_JOBS", jobs)]);
        let expected = format!("; RUN_JOBS={jobs}");
        assert!(summary.ends_with(&expected), "{summary}");
    }
}

/// Without a database verify uses the config's size and makes none; with a newer one it uses the
/// config's too, says why, and leaves the database as it is (#4738).
#[test]
fn pipeline_verify_uses_the_configs_compute_size_when_it_cant_read_the_live_one() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    write_fixture(home, "config.toml", "[queue.pools]\ncompute = 1\n");
    let db = home.join("conductor.db");
    let expected = jobs_with_places(1);
    let summary = script_tests_summary(home, &[]);
    assert!(summary.ends_with(&expected), "{summary}, not {expected}");
    assert!(!db.exists(), "verify made a database");

    let conn = conductor_core::test_helpers::open_test_db_file(&db);
    conductor_core::queue::record_pool_sizes(&conn, &[("compute", 3)]);
    conn.execute(
        "UPDATE _conductor_meta SET value = '99999' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();
    let summary = script_tests_summary(home, &[]);
    let expected =
        format!("{expected} (compute pool's live size not read, using the config's: schema error:");
    assert!(summary.contains(&expected), "{summary}, not {expected}");
    assert!(summary.contains("(99999) is newer"), "{summary}");
    let version: String = conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "99999");
}

/// The JSON of the one FLOW_OUTPUT block that is the whole of `stdout`.
fn the_one_block(stdout: &[u8]) -> serde_json::Value {
    let stdout = std::str::from_utf8(stdout).unwrap();
    let json = stdout
        .strip_prefix("<<<FLOW_OUTPUT>>>\n")
        .and_then(|s| s.strip_suffix("\n<<<END_FLOW_OUTPUT>>>\n"))
        .unwrap_or_else(|| panic!("not one block: {stdout}"));
    serde_json::from_str(json).unwrap()
}

/// While a command of verify waits between two lines, its first line is already on verify's
/// stderr, after the command's header (#4472).
#[test]
fn pipeline_verify_copies_a_commands_output_to_stderr_as_it_comes() {
    use std::io::BufRead;
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let go = dir.path().join("go");
    // It waits for `go`, 30 s at most so that a failing test doesn't hang.
    verify_cmd_repo(
        &repo,
        &format!(
            "echo first; n=0; while [ ! -e '{}' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done; echo second",
            go.display()
        ),
    );
    let mut child = conductor_cmd(home.path())
        .args([
            "pipeline", "verify", "--stage", "test", "--base", "main", "--repo",
        ])
        .arg(&repo)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !seen.iter().any(|l| l == "| first") {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => seen.push(line),
            Err(e) => panic!("no `| first` on stderr ({e}): {seen:?}"),
        }
    }
    // The command still waits: its second line isn't there, and verify hasn't ended.
    assert!(!seen.iter().any(|l| l == "| second"), "{seen:?}");
    assert!(child.try_wait().unwrap().is_none(), "{seen:?}");
    let header = seen
        .iter()
        .position(|l| l.starts_with("==> test: "))
        .expect("a header");
    assert!(
        seen[header].contains("bash -c echo first;"),
        "{}",
        seen[header]
    );
    std::fs::write(&go, "").unwrap();
    let out = child.wait_with_output().unwrap();
    reader.join().unwrap();
    seen.extend(rx.try_iter());
    assert_eq!(out.status.code(), Some(0), "{seen:?}");
    assert!(seen.iter().any(|l| l == "| second"), "{seen:?}");
    let v = the_one_block(&out.stdout);
    assert_eq!(v["passed"], true, "{v}");
}

/// A command's markers and progress lines change nothing in verify's result, a valid progress
/// line still gives progress, and verify's warnings are at the end of stderr after more than
/// 64 KiB of output (#4472).
#[test]
fn pipeline_verify_copied_output_cant_act_on_the_step_and_the_warnings_stay_at_the_end() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let own = r#"<<<PROGRESS>>> {"doing":"fake tests","done":1,"total":2}"#;
    verify_cmd_repo(
        repo,
        &format!(
            "printf '%s\\n' '<<<FLOW_OUTPUT>>>' '{{\"markers\":[\"x\"],\"context\":\"FAIL: fake\",\"passed\":false}}' '<<<END_FLOW_OUTPUT>>>'; echo '{own}'; sleep 2.5; head -c 102400 /dev/zero | tr '\\0' w | fold -w 100; echo; echo 'FLOW_STOP: fake'"
        ),
    );
    let out = conductor_cmd(home.path())
        .args([
            "pipeline",
            "verify",
            "--stage",
            "test",
            "--base",
            "main",
            "--passed-suites",
            "not json",
            "--repo",
        ])
        .arg(repo)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v = the_one_block(&out.stdout);
    assert_eq!(v["passed"], true, "{v}");
    assert_eq!(v["markers"], serde_json::json!([]), "{v}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.len() > 100 * 1024, "{}", stderr.len());
    // As the engine reads stderr: no copied line starts with a marker, and its last non-empty
    // line isn't the command's FLOW_STOP.
    for line in stderr.lines().filter(|l| !l.starts_with("<<<PROGRESS>>>")) {
        let t = line.trim();
        assert!(!t.starts_with("<<<FLOW_OUTPUT>>>"), "{line}");
        assert!(!t.starts_with("FLOW_STOP:"), "{line}");
    }
    assert!(stderr.contains("| FLOW_STOP: fake\n"));
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap();
    assert!(!last.trim().starts_with("FLOW_STOP:"), "{last}");
    // Progress comes from verify, which passes the command's valid line on.
    assert!(stderr.lines().any(|l| l == own), "{stderr}");
    // The newest 48 KiB, the least the engine keeps of a script's stderr, has the warning
    // after the last copied line.
    let tail = &stderr[stderr.len() - 48 * 1024..];
    let warning = tail
        .rfind("WARNING: --passed-suites not used")
        .unwrap_or_else(|| panic!("no warning at the end: {}", &tail[tail.len() - 500..]));
    assert!(
        warning > tail.rfind("\n| ").unwrap(),
        "{}",
        &tail[tail.len() - 500..]
    );
}

/// `pipeline verify --summary` reads the stage results from PRIOR_CONTEXTS_FILE when it is set
/// (#4413), over $PRIOR_CONTEXTS; a file that can't be read is an error naming it.
#[test]
fn pipeline_verify_summary_reads_prior_contexts_file() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git_fixture(&repo, &["init", "-q", "-b", "main"]);
    write_fixture(&repo, "src/x.c", "int x;\n");
    git_fixture(&repo, &["add", "-A"]);
    git_fixture(&repo, &["commit", "-q", "-m", "base"]);
    // A verify-lint entry whose output isn't JSON: --summary refuses it, naming the step.
    let prior = serde_json::json!([
        {"step": "verify-lint", "context": "x", "structured_output": "not json"}
    ])
    .to_string();
    let summary = |envs: &[(&str, &std::ffi::OsStr)]| {
        let mut cmd = conductor_cmd(home.path());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.args([
            "pipeline",
            "verify",
            "--summary",
            "--base",
            "main",
            "--repo",
        ])
        .arg(&repo)
        .output()
        .unwrap()
    };
    let from_env = summary(&[("PRIOR_CONTEXTS", std::ffi::OsStr::new(&prior))]);
    assert_eq!(from_env.status.code(), Some(1), "{from_env:?}");
    let stderr = String::from_utf8_lossy(&from_env.stderr).into_owned();
    assert!(stderr.contains("verify-lint"), "{stderr}");

    let file = dir.path().join("prior.json");
    std::fs::write(&file, &prior).unwrap();
    let from_file = summary(&[
        ("PRIOR_CONTEXTS", std::ffi::OsStr::new("[]")),
        ("PRIOR_CONTEXTS_FILE", file.as_os_str()),
    ]);
    assert_eq!(from_file.status.code(), Some(1), "{from_file:?}");
    assert_eq!(String::from_utf8_lossy(&from_file.stderr), stderr);
    assert_eq!(from_file.stdout, from_env.stdout);

    let missing = dir.path().join("missing.json");
    let out = summary(&[
        ("PRIOR_CONTEXTS", std::ffi::OsStr::new("[]")),
        ("PRIOR_CONTEXTS_FILE", missing.as_os_str()),
    ]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(missing.to_str().unwrap()), "{stderr}");
}

#[test]
fn pipeline_verify_config_errors_name_the_file_and_line() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_fixture(
        dir.path(),
        "custom.toml",
        "crates = [\"a\"]\nverbose = \"yes\"\n",
    );
    conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["pipeline", "verify-config", "--file", "custom.toml"])
        .assert()
        .code(1)
        .stdout("")
        .stderr("custom.toml:2: unknown key `verbose`\n");

    write_fixture(
        dir.path(),
        "custom.toml",
        "[review]\nnot_code_globs = [\"docs/**\"]\n",
    );
    conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["pipeline", "verify-config", "--file", "custom.toml"])
        .assert()
        .code(1)
        .stderr(
            "custom.toml: [review] `not_code_globs` needs files_are_code = \"unless-listed\"\n",
        );

    // --file and --repo are exclusive.
    conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["pipeline", "verify-config", "--file", "x", "--repo", "."])
        .assert()
        .code(2);
}

/// The guard that keeps a branch build off the real database asks the build with this command,
/// so it must not open one (#4110).
#[test]
fn pipeline_schema_versions_prints_every_schema_and_opens_no_database() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("conductor.db");
    let expected: String = conductor_core::db::migrations::supported_schemas()
        .iter()
        .map(|s| format!("{}\t{}\t{}\n", s.name, s.table, s.version))
        .collect();
    // runkon-flow's schema, which conductor migrates and checks from migration 117 on (#4418).
    assert!(
        expected
            .lines()
            .any(|l| l.starts_with("runkon-flow\trunkon_flow_schema_versions\t")),
        "{expected}"
    );

    conductor_cmd(home.path())
        .args(["pipeline", "schema-versions"])
        .assert()
        .success()
        .stdout(expected.clone());
    assert!(!db.exists(), "the command created {}", db.display());

    // Opening this file would fail, so success shows that nothing opens it.
    std::fs::write(&db, "not a database").unwrap();
    conductor_cmd(home.path())
        .args(["pipeline", "schema-versions"])
        .assert()
        .success()
        .stdout(expected);
    assert_eq!(std::fs::read(&db).unwrap(), b"not a database");
}

/// `pipeline schema config` prints the committed schema of config.toml and reads no settings file
/// (#4425): a config.toml holding an API key and a token leaves no trace in the output, and a
/// broken one doesn't stop it.
#[test]
fn pipeline_schema_config_prints_the_schema_without_a_key_from_config_toml() {
    let home = tempfile::tempdir().unwrap();
    let secret = "sk-ant-api03-test-4425-SECRET";
    let token = "Bearer hook-token-4425-SECRET";
    write_fixture(
        home.path(),
        "config.toml",
        format!(
            "[runtimes.api]\ntype = \"api\"\napi_key_env = \"{secret}\"\n\n\
             [[notify.hooks]]\non = \"*\"\nurl = \"https://hooks-4425-secret.example.net\"\n\
             headers = {{ Authorization = \"{token}\" }}\n"
        ),
    );
    let committed = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/schemas/config.json"),
    )
    .unwrap();

    let out = conductor_cmd(home.path())
        .args(["pipeline", "schema", "config"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout, committed);
    for value in [secret, token, "hooks-4425-secret"] {
        assert!(!stdout.contains(value), "the output holds {value}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(value));
    }
    assert!(!home.path().join("conductor.db").exists());

    // A config.toml conductor can't read: the schema is printed all the same.
    write_fixture(home.path(), "config.toml", "[general\nkeep_awake = ");
    conductor_cmd(home.path())
        .args(["pipeline", "schema", "config"])
        .assert()
        .success()
        .stdout(committed);
}

/// Each of the three schemas is the committed one (#4425).
#[test]
fn pipeline_schema_prints_each_committed_schema() {
    let home = tempfile::tempdir().unwrap();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/schemas");
    for file in ["pipeline", "verify", "config"] {
        let committed = std::fs::read_to_string(dir.join(format!("{file}.json"))).unwrap();
        conductor_cmd(home.path())
            .args(["pipeline", "schema", file])
            .assert()
            .success()
            .stdout(committed);
    }
    conductor_cmd(home.path())
        .args(["pipeline", "schema", "quality-config"])
        .assert()
        .failure();
}

#[test]
fn pipeline_verify_plan_prints_the_plan_from_paths() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    // Configured crates: no cargo metadata (cargo isn't on the pinned PATH).
    write_fixture(
        repo.path(),
        ".conductor/verify.toml",
        "crates = [\"core\", \"cli\"]\ntemplates = \"tpl\"\n",
    );
    write_fixture(
        repo.path(),
        ".conductor/workflows/child.wf",
        "workflow child {\n}\n",
    );
    write_fixture(
        repo.path(),
        ".conductor/workflows/parent.wf",
        "workflow parent {\n  call workflow child\n}\n",
    );

    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "verify-plan", "--paths", "-"])
        .spawn_with_stdin("cli/src/main.rs\n.conductor/workflows/child.wf\nREADME.md\n");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    // No cargo metadata: each configured crate's dir is its name, with a warning.
    assert_eq!(v["crates"], serde_json::json!(["cli"]));
    assert_eq!(v["all_crates"], serde_json::json!(["core", "cli"]));
    assert_eq!(v["build"], true);
    assert_eq!(v["validate"], true);
    assert_eq!(v["smoke"], true);
    assert_eq!(v["script_tests"], false);
    assert_eq!(v["unknown_diff"], false);
    assert_eq!(v["skip"], serde_json::Value::Null);
    assert_eq!(v["merge_base"], serde_json::Value::Null);
    assert_eq!(
        v["smokes"],
        serde_json::json!([
            {"workflow": "child", "reason": "changed"},
            {"workflow": "parent", "reason": "calls child"}
        ])
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("WARNING: cargo metadata failed"),
        "{stderr}"
    );

    // --smokes-only: the targets alone, and no cargo warning.
    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "verify-plan", "--paths", "-", "--smokes-only"])
        .spawn_with_stdin("tpl/child.wft\ntpl/orphan.wft\n");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["smokes"][0]["workflow"], "child");
    assert_eq!(v["smokes"][1]["reason"], "calls child");
    assert_eq!(v["smoke_skips"][0]["workflow"], "template orphan");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert!(!home.path().join("conductor.db").exists());
}

/// Run a command with `input` on its stdin and collect its output.
trait SpawnWithStdin {
    fn spawn_with_stdin(&mut self, input: &str) -> std::process::Output;
}

impl SpawnWithStdin for std::process::Command {
    fn spawn_with_stdin(&mut self, input: &str) -> std::process::Output {
        use std::io::Write;
        let mut child = self
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

const REVIEW_POST: &str = r#"{"id":4011,"user":{"login":"app[bot]","type":"Bot"},"author_association":"NONE","state":"APPROVED","commit_id":"COMMIT","submitted_at":"2026-01-02T00:00:00Z","body":"x <!-- conductor-review -->"}"#;

#[test]
fn pipeline_posted_reviews_reads_what_gh_returned() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str], input: &str| {
        conductor_cmd(home.path())
            .args(["pipeline", "posted-reviews"])
            .args(args)
            .spawn_with_stdin(input)
    };
    let older = REVIEW_POST.replace("4011", "4010").replace("-02T", "-01T");
    // Two pages, one array each.
    let pages = format!("[{older}]\n[{REVIEW_POST}]\n");
    let by_app = [
        "--delivery",
        "review",
        "--trusted-bots",
        "other[bot], app[bot]",
    ];
    let out = run(&by_app, &pages);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["newest_id"], 4011);
    assert_eq!(v["reviews"][1]["id"], 4010);
    assert_eq!(v["reviews"][0]["data"]["kind"], "missing");

    // Without the bot in the list nothing counts, and stdin can be empty.
    let out = run(&["--delivery", "review"], &pages);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ignored_untrusted"], 2);
    let out = run(&["--delivery", "comment"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "{\"newest_id\":null,\"standing_id\":null,\"ignored_untrusted\":0,\"reviews\":[]}\n"
    );

    // Not the reviews: exit 1, the reason on stderr and nothing on stdout.
    let out = run(&["--delivery", "review"], r#"{"message":"Not Found"}"#);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("numeric id"));

    for wrong in [&["--delivery", "email"][..], &[]] {
        conductor_cmd(home.path())
            .args(["pipeline", "posted-reviews"])
            .args(wrong)
            .assert()
            .code(2);
    }
    assert!(!home.path().join("conductor.db").exists());
}

/// What `check-pr-ready.sh` passes to `pipeline pr-facts` for an open PR at `head`, asked by `run_id`.
fn pr_facts_input(head: &str, run_id: Option<&str>) -> serde_json::Value {
    let read = |stdout: String| serde_json::json!({"exit": 0, "stdout": stdout, "stderr": ""});
    let pr = serde_json::json!({
        "number": 7, "title": "t", "state": "OPEN", "isDraft": false, "baseRefName": "main",
        "headRefName": "feat", "headRefOid": head,
    });
    let review = REVIEW_POST.replace("COMMIT", head);
    serde_json::json!({
        "pr": read(pr.to_string()),
        "default_branch": read("main".to_string()),
        "reviews": read(format!("[{review}]")),
        "delivery": "review",
        "checks": read("[]".to_string()),
        "replies": null,
        "base_fetch": read(String::new()),
        "trusted_bots": "app[bot]",
        "recipe_path": ".conductor/verify-recipe.md",
        "pipeline_file_pattern": "^\\.conductor/",
        "ticket": "42",
        "run_id": run_id,
        "signed_off_sha": null,
        "request": {
            "signed_off": false, "confirm": false, "ask_sign_off": false, "after_gate": false, "auto_rereview": false,
            "wait_for_checks": false, "defer_base": false, "after_conflict": false,
            "dry_run": true,
        },
    })
}

#[test]
fn pipeline_pr_facts_prints_one_document() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q"]);
    let settings = "[ci]\nruns_on_prs = 1\n";
    write_fixture(repo.path(), ".conductor/pipeline.toml", settings);
    git_fixture(repo.path(), &["add", "-A"]);
    git_fixture(repo.path(), &["commit", "-q", "-m", "one"]);
    let base = "refs/remotes/origin/main";
    git_fixture(repo.path(), &["update-ref", base, "HEAD"]);
    let head = conductor_core::test_helpers::git_rev(repo.path(), "HEAD");
    let run = |name: &str| {
        conductor_cmd(home.path())
            .current_dir(repo.path())
            .args(["pipeline", "pr-facts", "--input"])
            .arg(files.path().join(name))
            .output()
            .unwrap()
    };

    let input = pr_facts_input(&head, Some("run-1"));
    write_fixture(files.path(), "input.json", input.to_string());
    let out = run("input.json");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["pr"]["linked_issues"], serde_json::json!([42]));
    assert_eq!(v["review"]["covers_head"]["kind"], "exact");
    assert_eq!(v["checks"]["kind"], "reported");
    assert_eq!(v["base"]["kind"], "contained");
    assert_eq!(v["request"]["dry_run"], true);
    assert_eq!(v["unreadable"], serde_json::json!([]));
    // What a person should know about the answer goes to stderr.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[ci] runs_on_prs"), "{stderr}");
    assert!(!home.path().join("conductor.db").exists());

    // Not the input: exit 1, the reason on stderr and nothing on stdout.
    let mut short = input.clone();
    short.as_object_mut().unwrap().remove("replies");
    write_fixture(files.path(), "short.json", short.to_string());
    write_fixture(files.path(), "bad.json", "{\"pr\":");
    for name in ["short.json", "bad.json", "gone.json"] {
        let out = run(name);
        assert_eq!(out.status.code(), Some(1), "{name}: {out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(name));
    }
    for wrong in [&["--input"][..], &["input.json"], &[]] {
        conductor_cmd(home.path())
            .args(["pipeline", "pr-facts"])
            .args(wrong)
            .assert()
            .code(2);
    }
}

#[test]
fn pipeline_pr_ready_check_prints_the_decision_that_counts() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q"]);
    git_fixture(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
    git_fixture(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    let head = conductor_core::test_helpers::git_rev(repo.path(), "HEAD");
    let file = |name: &str| home.path().join(name);
    let input = pr_facts_input(&head, None);
    write_fixture(home.path(), "input.json", input.to_string());
    let facts = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "pr-facts", "--input"])
        .arg(file("input.json"))
        .output()
        .unwrap();
    assert_eq!(facts.status.code(), Some(0), "{facts:?}");
    let mut facts: serde_json::Value = serde_json::from_slice(&facts.stdout).unwrap();
    write_fixture(home.path(), "facts.json", facts.to_string());
    facts["pr"]["draft"] = serde_json::json!(true);
    write_fixture(home.path(), "draft.json", facts.to_string());
    let ready = serde_json::json!({
        "decision": "ready", "reasons": [{"rule": "always", "text": "fine"}],
    });
    write_fixture(home.path(), "ready.json", ready.to_string());
    write_fixture(home.path(), "nothing.json", "");
    write_fixture(base.path(), "scripts/pr-ready-rules.py", "");
    write_fixture(repo.path(), ".conductor/scripts/pr-ready-rules.sh", "");
    let run = |facts: &str, decision: &str, rules: &std::path::Path, exit: &str| {
        conductor_cmd(home.path())
            .env("CONDUCTOR_PIPELINE_BASE", base.path())
            .args(["pipeline", "pr-ready-check", "--facts"])
            .arg(file(facts))
            .arg("--decision")
            .arg(file(decision))
            .arg("--rules")
            .arg(rules)
            .args(["--rules-exit", exit])
            .output()
            .unwrap()
    };
    let of_base = base.path().join("scripts/pr-ready-rules.py");
    let of_repo = repo.path().join(".conductor/scripts/pr-ready-rules.sh");
    let answer = |out: std::process::Output| -> serde_json::Value {
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let v = answer(run("facts.json", "ready.json", &of_base, "0"));
    assert_eq!(v, serde_json::json!({"decision": ready, "floor": []}));

    let v = answer(run("draft.json", "ready.json", &of_base, "0"));
    assert_eq!(v["decision"]["decision"], "refuse");
    assert_eq!(v["decision"]["reasons"][0]["rule"], "floor");
    assert_eq!(v["floor"][0]["code"], "pr_not_open");

    for (rules, name) in [
        (&of_base, "pr-ready-rules.py (base)"),
        (&of_repo, "pr-ready-rules.sh (repo)"),
    ] {
        let v = answer(run("facts.json", "nothing.json", rules, "3"));
        assert_eq!(v["floor"][0]["code"], "rules_failed");
        let message = format!("{name} exited 3 and gave no decision");
        assert_eq!(v["floor"][0]["message"], message);
    }

    // Not the facts: exit 1, the reason on stderr and nothing on stdout.
    for (facts, decision, named) in [
        ("ready.json", "ready.json", "ready.json"),
        ("gone.json", "ready.json", "gone.json"),
        ("facts.json", "gone.json", "gone.json"),
    ] {
        let out = run(facts, decision, &of_base, "0");
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(named));
    }
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn pipeline_pr_facts_names_a_database_it_cannot_read() {
    let repo = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q"]);
    git_fixture(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
    let head = conductor_core::test_helpers::git_rev(repo.path(), "HEAD");
    let input = pr_facts_input(&head, Some("run-1"));

    let newer = tempfile::tempdir().unwrap();
    conductor_core::test_helpers::open_test_db_file(&newer.path().join("conductor.db"))
        .execute(
            "UPDATE _conductor_meta SET value = '99999' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let corrupt = tempfile::tempdir().unwrap();
    let garbage = "not a database\n".repeat(100);
    write_fixture(corrupt.path(), "conductor.db", garbage);
    for home in [newer, corrupt] {
        write_fixture(home.path(), "input.json", input.to_string());
        let db = home.path().join("conductor.db");
        let before = std::fs::read(&db).unwrap();
        let out = conductor_cmd(home.path())
            .current_dir(repo.path())
            .args(["pipeline", "pr-facts", "--input"])
            .arg(home.path().join("input.json"))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        for fact in ["acceptance", "sign_off"] {
            assert!(v[fact].is_null(), "{v}");
            let unreadable = v["unreadable"].as_array().unwrap();
            let named = unreadable.iter().find(|u| u["fact"] == fact);
            let message = named.expect(fact)["message"].as_str().unwrap();
            assert!(message.contains("database can't be read"), "{message}");
        }
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }
}

#[test]
fn pipeline_review_scope_decides_from_the_posted_reviews() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q"]);
    git_fixture(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
    let first = conductor_core::test_helpers::git_rev(repo.path(), "HEAD");
    git_fixture(repo.path(), &["commit", "-q", "--allow-empty", "-m", "two"]);
    let reviews = conductor_cmd(home.path())
        .args(["pipeline", "posted-reviews", "--delivery", "review"])
        .args(["--trusted-bots", "app[bot]"])
        .spawn_with_stdin(&REVIEW_POST.replace("COMMIT", &first));
    std::fs::write(files.path().join("reviews.json"), &reviews.stdout).unwrap();
    write_fixture(files.path(), "bad.json", "not json");
    let file = |name: &str| files.path().join(name).to_str().unwrap().to_string();

    let run = |args: &[&str]| {
        conductor_cmd(home.path())
            .current_dir(repo.path())
            .args(["pipeline", "review-scope"])
            .args(args)
            .output()
            .unwrap()
    };
    let out = run(&["--requested", "auto", "--reviews", &file("reviews.json")]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({
            "next": {"kind": "incremental", "since": first, "paths": null},
            "reason": {
                "code": "new_commits",
                "text": format!("Reviewing 1 commit(s) since the last review ({}).", &first[..8]),
            },
        })
    );
    // An empty value is no value, as a step with an unset input passes it.
    let out = run(&["--requested", "incremental", "--since=", "--paths=[]"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("reviews_unreadable"));

    for option in ["--reviews", "--acceptance"] {
        for name in ["bad.json", "gone.json"] {
            let out = run(&["--requested", "auto", option, &file(name)]);
            assert_eq!(out.status.code(), Some(1), "{option} {name}: {out:?}");
            assert!(out.stdout.is_empty(), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains(name));
        }
    }
    for wrong in [
        &["--requested", "some"][..],
        &["--requested", "incremental", "--paths", "a.rs"],
        &[],
    ] {
        assert_eq!(run(wrong).status.code(), Some(2), "{wrong:?}");
    }
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn pipeline_review_body_builds_what_submit_review_posts() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q"]);
    write_fixture(repo.path(), "a.txt", "one\n");
    git_fixture(repo.path(), &["add", "."]);
    git_fixture(repo.path(), &["commit", "-q", "-m", "one"]);
    git_fixture(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    write_fixture(repo.path(), "a.txt", "one\ntwo\n");
    git_fixture(repo.path(), &["commit", "-q", "-am", "two"]);
    let head = conductor_core::test_helpers::git_rev(repo.path(), "HEAD");
    let run = |args: &[&str], input: &str| {
        conductor_cmd(home.path())
            .current_dir(repo.path())
            .args(["pipeline", "review-body"])
            .args(args)
            .spawn_with_stdin(input)
    };
    let input = serde_json::json!({
        "aggregate": {
            "overall_approved": false, "reviewed_by": "Correctness",
            "blocking_findings": [
                {"file": "a.txt", "line": 2, "severity": "warning", "reviewer": "Correctness", "message": "m"},
                {"file": "b.txt", "line": 1, "severity": "warning", "reviewer": "Correctness", "message": "n"},
            ],
        },
        "delivery": "review", "own_pr": false, "base": "main", "reviewed_commit": head,
        "pr_head": null, "scope": {"kind": "full"}, "previous_round": null,
        "detected": {"code": false, "security": false, "workflow": null},
        "sections": {"skipped_reviewers": true, "coverage": true, "since_last_review": true},
        "pipeline_notice": null, "repo_sections": null, "file_issues": true,
    });
    let out = run(&[], &input.to_string());
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let answer: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let body = answer["body"].as_str().unwrap();
    assert!(body.contains("**Scope:** the full PR (1 file)"), "{body}");
    assert!(body.contains(&format!("<!-- conductor-review-commit: {head} -->")));
    assert_eq!(answer["event"], "request_changes");
    assert_eq!(answer["dropped"][0]["file"], "b.txt");
    assert_eq!(answer["dropped"][0]["why"], "outside_diff");
    for (field, value) in [
        ("overall_approved", serde_json::json!(false)),
        ("comment_reasons", serde_json::json!([])),
        ("issues", serde_json::json!([])),
        ("has_data", serde_json::json!(true)),
        ("incomplete", serde_json::json!(true)),
        ("stale", serde_json::json!(true)),
    ] {
        assert_eq!(answer[field], value, "{field}");
    }
    assert!(answer.get("notes").is_none());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Stale review:"));

    for unreadable in ["", "not json", "{}"] {
        let out = run(&[], unreadable);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("the input can't be read"));
    }
    assert_eq!(run(&["--delivery", "review"], "").status.code(), Some(2));
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn pipeline_review_result_names_the_script_and_what_does_not_fit() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    write_fixture(repo.path(), ".conductor/scripts/submit-review.py", "");
    let run = |args: &[&str], input: &str| {
        conductor_cmd(home.path())
            .current_dir(repo.path())
            .args(["pipeline", "review-result"])
            .args(args)
            .spawn_with_stdin(input)
    };
    let result = |sha: &str| {
        format!("<<<FLOW_OUTPUT>>>\n{{\"review_id\":5,\"reviewed_sha\":\"{sha}\",\"incomplete\":false}}\n<<<END_FLOW_OUTPUT>>>")
    };
    let fits = run(&[], &result(&"a".repeat(40)));
    assert_eq!(fits.status.code(), Some(0), "{fits:?}");
    assert!(fits.stdout.is_empty() && fits.stderr.is_empty(), "{fits:?}");
    let misfit = run(&[], &result(""));
    assert_eq!(misfit.status.code(), Some(1), "{misfit:?}");
    assert!(misfit.stdout.is_empty(), "{misfit:?}");
    assert_eq!(
        String::from_utf8_lossy(&misfit.stderr),
        "submit-review.py (repo): `reviewed_sha`: expected a 40-character commit, got \"\"\n"
    );
    assert_eq!(run(&["extra"], "").status.code(), Some(2));
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn pipeline_changed_matches_globs() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let changed = |globs: &[&str], input: &str| -> serde_json::Value {
        let mut cmd = conductor_cmd(home.path());
        cmd.current_dir(dir.path())
            .args(["pipeline", "changed", "--paths", "-"]);
        for glob in globs {
            cmd.args(["--glob", glob]);
        }
        let out = cmd.spawn_with_stdin(input);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(
        changed(&["db/*", "**/*.md"], "db/1.sql\ndb/old/0.sql\ndocs/a.md\n"),
        serde_json::json!({"matched": true, "files": ["db/1.sql", "docs/a.md"]})
    );
    let nothing = serde_json::json!({"matched": false, "files": []});
    assert_eq!(changed(&["db/**"], "src/a.rs\n"), nothing);
    assert_eq!(changed(&["**"], ""), nothing);

    // From a file.
    write_fixture(dir.path(), "changed.txt", "ui/a.ts\n");
    let out = conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["pipeline", "changed", "--paths", "changed.txt"])
        .args(["--glob", "ui/"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "{\"matched\":true,\"files\":[\"ui/a.ts\"]}\n"
    );

    // A glob that can't match, and a paths file that isn't there.
    for glob in ["", "/ui/**"] {
        conductor_cmd(home.path())
            .current_dir(dir.path())
            .args(["pipeline", "changed", "--paths", "changed.txt"])
            .args(["--glob", glob])
            .assert()
            .code(1)
            .stdout("")
            .stderr(predicate::str::contains("not empty or absolute"));
    }
    conductor_cmd(home.path())
        .current_dir(dir.path())
        .args(["pipeline", "changed", "--paths", "gone.txt", "--glob", "a"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("could not read gone.txt"));

    // Exactly one of --glob and --reviewers.
    let neither: &[&str] = &[];
    for extra in [neither, &["--glob", "a", "--reviewers"]] {
        conductor_cmd(home.path())
            .current_dir(dir.path())
            .args(["pipeline", "changed", "--paths", "changed.txt"])
            .args(extra)
            .assert()
            .code(2);
    }
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn pipeline_changed_matches_the_declared_reviewers() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let run = |input: &str| {
        conductor_cmd(home.path())
            .args(["pipeline", "changed", "--reviewers", "--paths", "-"])
            .args(["--repo", repo.path().to_str().unwrap()])
            .spawn_with_stdin(input)
    };
    // No pipeline.toml, then one that declares none.
    let none = "{\"reviewers\":[]}\n";
    assert_eq!(String::from_utf8_lossy(&run("a\n").stdout), none);
    write_fixture(
        repo.path(),
        ".conductor/pipeline.toml",
        "[review]\nwarnings_block = false\n",
    );
    assert_eq!(String::from_utf8_lossy(&run("a\n").stdout), none);

    write_fixture(
        repo.path(),
        ".conductor/pipeline.toml",
        "[[review.reviewers]]\nagent = \"review-db-schema\"\npaths = [\"db/**\"]\n\
         [[review.reviewers]]\nagent = \"review-ui\"\npaths = [\"ui/*\"]\n",
    );
    let out = run("db/old/0.sql\nui/deep/a.ts\n");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"reviewers": [
            {"agent": "review-db-schema", "marker": "run_review_db_schema",
             "matched": true, "files": ["db/old/0.sql"]},
            {"agent": "review-ui", "marker": "run_review_ui", "matched": false, "files": []},
        ]})
    );

    write_fixture(
        repo.path(),
        ".conductor/pipeline.toml",
        "[[review.reviewers]]\nagent = \"review-ui\"\npaths = []\n",
    );
    run("a\n")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("review-ui"))
        .stderr(predicate::str::contains("pipeline.toml"));
}

/// A repo whose hook-reviewers runs a stub detect script and has `calls` in its parallel block,
/// with `toml` as its pipeline.toml.
fn declared_reviewers_fixture(toml: &str, calls: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path(), ".conductor/pipeline.toml", toml);
    for agent in ["review-ui", "review-old"] {
        write_fixture(
            dir.path(),
            &format!(".conductor/agents/{agent}.md"),
            "---\nrole: reviewer\n---\nReview.\n",
        );
    }
    let script = ".conductor/scripts/detect-declared-reviewers.sh";
    write_fixture(dir.path(), script, "#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.path().join(script),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    write_fixture(
        dir.path(),
        ".conductor/workflows/hook-reviewers.wf",
        format!(
            "workflow hook-reviewers {{\n  meta {{\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }}\n  \
             script detect-declared-reviewers {{ run = \"{script}\" }}\n  \
             parallel {{\n    call review-old\n{calls}\n  }}\n}}\n"
        ),
    );
    dir
}

fn validate_all(dir: &std::path::Path) -> assert_cmd::assert::Assert {
    conductor_cmd(dir)
        .args([
            "workflow",
            "validate",
            "--all",
            "--path",
            dir.to_str().unwrap(),
        ])
        .assert()
}

const UI_REVIEWER: &str = "[[review.reviewers]]\nagent = \"review-ui\"\npaths = [\"ui/**\"]\n";
const UI_CALL: &str = "    call review-ui { if = \"detect-declared-reviewers.run_review_ui\" }";

/// #3899: the declarations and the guarded calls must agree, in both directions.
#[test]
fn workflow_validate_checks_declared_reviewers_against_the_hook() {
    let dir = declared_reviewers_fixture(UI_REVIEWER, UI_CALL);
    validate_all(dir.path())
        .success()
        .stdout(predicate::str::contains("PASS  hook-reviewers"));

    let dir = declared_reviewers_fixture(UI_REVIEWER, "");
    validate_all(dir.path())
        .failure()
        .stdout(predicate::str::contains(
            "reviewer 'review-ui' is declared in [[review.reviewers]] but has no call",
        ));

    let dir = declared_reviewers_fixture("[review]\nwarnings_block = true\n", UI_CALL);
    validate_all(dir.path())
        .failure()
        .stdout(predicate::str::contains(
            "reviewer 'review-ui' in hook-reviewers is guarded by",
        ))
        .stdout(predicate::str::contains("isn't declared"));
}

#[test]
fn workflow_validate_refuses_an_invalid_declared_reviewer() {
    for (entry, want) in [
        ("paths = [\"a\"]", "has no `agent`"),
        ("agent = \"ui-check\"\npaths = [\"a\"]", "ui-check"),
        ("agent = \"review-ui\"\npaths = []", "review-ui"),
        (
            "agent = \"review-security\"\npaths = [\"a\"]",
            "review-security",
        ),
    ] {
        let dir = declared_reviewers_fixture(&format!("[[review.reviewers]]\n{entry}\n"), "");
        let out = validate_all(dir.path()).failure().get_output().clone();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains(want), "{entry}: {text}");
        assert!(text.contains("[[review.reviewers]]"), "{entry}: {text}");
    }
}

#[test]
fn pipeline_verify_plan_unknown_diff_and_config_errors() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    write_fixture(
        repo.path(),
        ".conductor/verify.toml",
        "[commands]\ntest = [\"make test\"]\n",
    );
    git_fixture(repo.path(), &["init", "-q"]);
    git_fixture(repo.path(), &["add", "-A"]);
    git_fixture(repo.path(), &["commit", "-q", "-m", "init"]);
    // A base that doesn't exist: exit 0, every check, with the warning.
    let out = conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "verify-plan", "--base", "no-such-branch"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["unknown_diff"], true);
    assert_eq!(v["command_mode"], true);
    assert_eq!(v["commands"], true);
    assert_eq!(v["validate"], true);
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("WARNING: could not find the merge base with no-such-branch"));

    // A config error: exit 1 with the message, nothing on stdout.
    write_fixture(repo.path(), ".conductor/verify.toml", "verbose = 1\n");
    conductor_cmd(home.path())
        .current_dir(repo.path())
        .args(["pipeline", "verify-plan", "--paths", "-"])
        .spawn_with_stdin("")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains(".conductor/verify.toml:1:"));
}

#[test]
fn pipeline_commit_message_prints_the_subject_and_body() {
    let home = tempfile::tempdir().unwrap();
    let pr = serde_json::json!({
        "title": "fix: a thing",
        "body": "## Summary\n\nDoes a thing. Plan at /Users/me/r/PLAN.md.\n\n<!-- conductor-summary-head: abc -->\n\n## Test plan\n\nnone",
        "commits": [
            {"messageBody": "Co-Authored-By: Pat <p@x>\nco-authored-by: pat <P@X>"},
            {"messageBody": "Claude-Session: s1"}
        ]
    })
    .to_string();
    let out = conductor_cmd(home.path())
        .args([
            "pipeline",
            "commit-message",
            "--pr-json",
            "-",
            "--pr-number",
            "7",
        ])
        .args(["--issues", "1 2"])
        .spawn_with_stdin(&pr);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["subject"], "fix: a thing (#7)");
    assert_eq!(
        v["body"],
        "Does a thing.\n\nCloses #1\nCloses #2\n\nCo-Authored-By: Pat <p@x>\nClaude-Session: s1\n"
    );

    // The number and issues from the environment (a placeholder counts as none), as text.
    let out = conductor_cmd(home.path())
        .env("PR_NUMBER", "9")
        .env("LINKED_ISSUES", "{{linked_issues}}")
        .args([
            "pipeline",
            "commit-message",
            "--pr-json",
            "-",
            "--format",
            "text",
        ])
        .spawn_with_stdin(&pr);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Subject: fix: a thing (#9)\nBody:\nDoes a thing.\n\nCo-Authored-By: Pat <p@x>\nClaude-Session: s1\n"
    );

    // Unreadable PR JSON or no PR number: exit 1 with the reason.
    conductor_cmd(home.path())
        .args([
            "pipeline",
            "commit-message",
            "--pr-json",
            "-",
            "--pr-number",
            "7",
        ])
        .spawn_with_stdin("not json")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("could not be parsed"));
    conductor_cmd(home.path())
        .args(["pipeline", "commit-message", "--pr-json", "-"])
        .spawn_with_stdin(&pr)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no valid PR number"));
    assert!(!home.path().join("conductor.db").exists());
}

#[test]
fn pipeline_pr_body_prints_the_description_and_keeps_the_exit_contract() {
    let home = tempfile::tempdir().unwrap();
    let plan = serde_json::json!({"summary": "Plan summary.", "risks": ["A risk"],
        "decisions": [{"question": "Q?", "default": "D"}]});
    let verify = serde_json::json!({"passed": true, "checks": [],
        "smokes": [{"workflow": "child", "reason": "changed", "status": "pass", "run_id": "01NEW"}]});
    let prior = serde_json::json!([
        {"step": "plan", "context": "x", "structured_output": plan.to_string()},
        {"step": "implement", "context": "Did it. Nothing was built or tested here."},
        {"step": "verify", "context": "PASS", "structured_output": verify.to_string()}
    ])
    .to_string();

    // The whole body; the gate never ran (PLAN_GATE_FEEDBACK unset), so no Decisions.
    let out = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", &prior)
        .args(["pipeline", "pr-body"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "## Summary\n\nPlan summary.\n\n## Implementation\n\nDid it.\n\n## Verification\n\nPASS\n\n\
         ## Smokes\n\n`conductor workflow validate --dry-run` from this branch's worktree:\n\n\
         - `child` (changed): pass, run `01NEW`\n\n## Risks and open questions\n\n- A risk\n"
    );

    // Set but empty: the defaults were kept. PR_BODY_SECTION picks the section.
    let out = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", &prior)
        .env("PLAN_GATE_FEEDBACK", "")
        .env("PR_BODY_SECTION", "decisions")
        .args(["pipeline", "pr-body"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "The plan gate settled these before implementation:\n\n1. Q?\n   - Default: D\n\n\
         Answer at the gate: kept the defaults.\n"
    );

    // Empty or a bare template: exit 1, nothing on stderr. Not JSON: exit 1 with the reason.
    for value in ["", "  {{prior_contexts}}\n"] {
        conductor_cmd(home.path())
            .env("PRIOR_CONTEXTS", value)
            .args(["pipeline", "pr-body"])
            .assert()
            .code(1)
            .stdout("")
            .stderr("");
    }
    conductor_cmd(home.path())
        .args(["pipeline", "pr-body", "--input", "-"])
        .spawn_with_stdin("not json")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not JSON"));
    // Nothing to write: exit 0, no output.
    conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", "[]")
        .args(["pipeline", "pr-body"])
        .assert()
        .code(0)
        .stdout("");
    assert!(!home.path().join("conductor.db").exists());
}

/// A history too large for the environment arrives as PRIOR_CONTEXTS_FILE (#4413):
/// read_prior_contexts (pr-body, hook-context, review-state) takes the file over $PRIOR_CONTEXTS,
/// and a file that can't be read is an error naming it.
#[test]
fn pipeline_pr_body_reads_prior_contexts_file() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let plan = serde_json::json!({"summary": "Plan summary.", "risks": []});
    let prior = serde_json::json!([
        {"step": "plan", "context": "x", "structured_output": plan.to_string()},
        {"step": "implement", "context": "Did it."}
    ])
    .to_string();
    let from_env = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", &prior)
        .args(["pipeline", "pr-body"])
        .output()
        .unwrap();
    assert_eq!(from_env.status.code(), Some(0), "{from_env:?}");
    assert!(String::from_utf8_lossy(&from_env.stdout).contains("Plan summary."));

    let file = dir.path().join("prior.json");
    std::fs::write(&file, &prior).unwrap();
    let from_file = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", "[]")
        .env("PRIOR_CONTEXTS_FILE", &file)
        .args(["pipeline", "pr-body"])
        .output()
        .unwrap();
    assert_eq!(from_file.status.code(), Some(0), "{from_file:?}");
    assert_eq!(from_file.stdout, from_env.stdout);

    // An empty PRIOR_CONTEXTS_FILE counts as unset.
    let empty = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", &prior)
        .env("PRIOR_CONTEXTS_FILE", "")
        .args(["pipeline", "pr-body"])
        .output()
        .unwrap();
    assert_eq!(empty.stdout, from_env.stdout);

    let missing = dir.path().join("missing.json");
    conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", &prior)
        .env("PRIOR_CONTEXTS_FILE", &missing)
        .args(["pipeline", "pr-body"])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(missing.to_str().unwrap()));
    // hook-context reads it the same way.
    conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS_FILE", &missing)
        .args(["pipeline", "hook-context", "--format", "json"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(missing.to_str().unwrap()));
}

#[test]
fn pipeline_pr_body_replaces_the_smokes_section_of_a_body() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let body = dir.path().join("body.md");
    std::fs::write(
        &body,
        "## Summary\n\ns\n\n## Smokes\n\n- old\n\n## Risks and open questions\n\n- r\n",
    )
    .unwrap();
    let section = dir.path().join("section.md");
    std::fs::write(&section, "## Smokes\n\n- new\n").unwrap();
    let out = conductor_cmd(home.path())
        .args(["pipeline", "pr-body", "--section", "smokes", "--replace-in"])
        .arg(&body)
        .arg("--section-file")
        .arg(&section)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "## Summary\n\ns\n\n## Smokes\n\n- new\n\n## Risks and open questions\n\n- r\n"
    );

    // Built from the prior contexts when no section file is given; none leaves the body as
    // it is.
    let verify = serde_json::json!({"passed": true,
        "smokes": [{"workflow": "w", "status": "pass"}]});
    let prior = serde_json::json!([
        {"step": "verify", "context": "PASS", "structured_output": verify.to_string()}
    ])
    .to_string();
    std::fs::write(&body, "## Summary\n\ns\n\nCloses #1\n").unwrap();
    let out = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", &prior)
        .args(["pipeline", "pr-body", "--section", "smokes", "--replace-in"])
        .arg(&body)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "## Summary\n\ns\n\n## Smokes\n\n`conductor workflow validate --dry-run` from this \
         branch's worktree:\n\n- `w`: pass\n\nCloses #1\n"
    );
    let out = conductor_cmd(home.path())
        .env("PRIOR_CONTEXTS", "[]")
        .args(["pipeline", "pr-body", "--section", "smokes", "--replace-in"])
        .arg(&body)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "## Summary\n\ns\n\nCloses #1\n"
    );

    // --replace-in is for the Smokes section only.
    conductor_cmd(home.path())
        .args(["pipeline", "pr-body", "--section", "full", "--replace-in"])
        .arg(&body)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("--section smokes"));
}

/// The JSON `pipeline review-acceptance` prints with `args`.
fn review_acceptance(home: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let out = conductor_cmd(home)
        .args(["pipeline", "review-acceptance"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn pipeline_review_acceptance_reads_the_gate_from_the_database() {
    use conductor_core::test_helpers::{
        insert_test_acceptance_record, insert_test_approval_gate, insert_test_repo,
        insert_test_review_stop, insert_test_wf_run, open_test_db_file, test_review_stop_output,
    };
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_wf_run(&conn, "i1", "iterate-pr", "completed", None);
    insert_test_wf_run(&conn, "vm", "verify-and-merge", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let shown = test_review_stop_output(7, HEAD, "false");
    insert_test_review_stop(&conn, "s1", "i1", 1, "2026-01-01T00:01:00Z", &shown);
    insert_test_approval_gate(
        &conn,
        "s2",
        "i1",
        2,
        "2026-01-01T00:02:00Z",
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        Some("fine"),
    );
    insert_test_acceptance_record(&conn, "s3", "i1", 3, "2026-01-01T00:03:00Z");

    let for_pr = |pr: &str, head: &str| {
        review_acceptance(
            home.path(),
            &["--for-run", "vm", "--pr", pr, "--head", head],
        )
    };
    let by_run = review_acceptance(home.path(), &["--gate-run", "i1"]);
    assert_eq!(by_run["accepted"], true);
    assert_eq!(by_run["reason"], "");
    assert_eq!(by_run["run_id"], "i1");
    assert_eq!(by_run["gate_step_id"], "s2");
    assert_eq!(by_run["pr_number"], 7);
    assert_eq!(by_run["head_sha"], HEAD);
    assert_eq!(by_run["review_id"], "55");
    assert_eq!(by_run["accepted_by"], "devin");
    assert_eq!(by_run["accepted_at"], "2026-01-01T00:02:30Z");
    assert_eq!(by_run["note"], "fine");
    assert_eq!(by_run["findings"][0]["message"], "allocates");
    assert_eq!(by_run["recorded"], true);
    assert_eq!(for_pr("7", HEAD), by_run);

    let other = for_pr("8", HEAD);
    assert_eq!(other["accepted"], false);
    assert!(other["reason"].as_str().unwrap().contains("PR #8"));
    let unknown = review_acceptance(
        home.path(),
        &["--for-run", "nope", "--pr", "7", "--head", HEAD],
    );
    assert_eq!(unknown["accepted"], false);

    // A rejection keeps its answer but has no approval time.
    conn.execute(
        "UPDATE workflow_run_steps SET gate_approved_at = NULL WHERE id = 's2'",
        [],
    )
    .unwrap();
    assert_eq!(for_pr("7", HEAD)["accepted"], false);
}

#[test]
fn pipeline_review_acceptance_reads_the_pushback_gate() {
    use conductor_core::test_helpers::{
        insert_test_pushback_gate, insert_test_pushback_record, insert_test_pushback_stop,
        insert_test_repo, insert_test_wf_run, open_test_db_file, test_review_stop_output,
    };
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_wf_run(&conn, "i1", "iterate-pr", "completed", None);
    insert_test_wf_run(&conn, "vm", "verify-and-merge", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let shown = test_review_stop_output(7, HEAD, "false");
    insert_test_pushback_stop(&conn, "s1", "i1", 1, "2026-01-01T00:01:00Z", &shown);
    insert_test_pushback_gate(
        &conn,
        "s2",
        "i1",
        2,
        "2026-01-01T00:02:00Z",
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        None,
    );
    insert_test_pushback_record(&conn, "s3", "i1", 3, "2026-01-01T00:03:00Z");

    let by_run = review_acceptance(home.path(), &["--gate-run", "i1"]);
    assert_eq!(by_run["accepted"], true);
    assert_eq!(by_run["gate_step_id"], "s2");
    assert_eq!(by_run["findings"][0]["message"], "allocates");
    assert_eq!(by_run["recorded"], true);
    let for_run = ["--for-run", "vm", "--pr", "7", "--head", HEAD];
    assert_eq!(review_acceptance(home.path(), &for_run), by_run);
}

#[test]
fn pipeline_review_acceptance_never_creates_or_migrates_the_database() {
    let home = tempfile::tempdir().unwrap();
    let none = review_acceptance(home.path(), &["--gate-run", "i1"]);
    assert_eq!(none["accepted"], false);
    assert_eq!(none["reason"], "there is no conductor database");
    assert!(!home.path().join("conductor.db").exists());

    // A database newer than this binary is an error, not an answer.
    let db = home.path().join("conductor.db");
    let conn = conductor_core::test_helpers::open_test_db_file(&db);
    conn.execute(
        "UPDATE _conductor_meta SET value = '99999' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();
    drop(conn);
    conductor_cmd(home.path())
        .args(["pipeline", "review-acceptance", "--gate-run", "i1"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());

    // One form or the other.
    let bad: [&[&str]; 4] = [
        &[],
        &["--for-run", "vm"],
        &["--for-run", "vm", "--pr", "7"],
        &["--gate-run", "i1", "--for-run", "vm"],
    ];
    for args in bad {
        conductor_cmd(home.path())
            .args(["pipeline", "review-acceptance"])
            .args(args)
            .assert()
            .code(2);
    }
}

#[test]
fn pipeline_review_acceptance_reads_a_withheld_reviews_sign_off_from_the_merge_gate() {
    use conductor_core::test_helpers::{
        insert_test_merge_answer, insert_test_merge_gate_stop, insert_test_pushback_gate,
        insert_test_repo, insert_test_wf_run, open_test_db_file, test_withheld_gate_output,
    };
    const HEAD: &str = "2684e75000000000000000000000000000000000";
    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_wf_run(&conn, "p1", "prepare-merge", "completed", None);
    insert_test_wf_run(&conn, "p2", "prepare-merge", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let asked = test_withheld_gate_output(4645, HEAD, true);
    insert_test_merge_gate_stop(&conn, "s1", "p1", 1, "2026-12-29T11:59:00Z", &asked);
    insert_test_pushback_gate(
        &conn,
        "s2",
        "p1",
        2,
        "2026-12-29T11:59:30Z",
        "completed",
        Some("owner"),
        Some("2026-12-29T12:00:00Z"),
        None,
    );
    insert_test_merge_answer(&conn, "s3", "p1", 3, "2026-12-29T12:00:10Z", HEAD);
    let withheld = ["--withheld-review", "--for-run", "p2", "--pr", "4645"];

    // Approved: the fields of an acceptance, without those about findings.
    let approved = review_acceptance(home.path(), &withheld);
    assert_eq!(
        approved,
        serde_json::json!({
            "accepted": true, "reason": "", "run_id": "p1", "gate_step_id": "s2",
            "pr_number": 4645, "head_sha": HEAD, "accepted_by": "owner",
            "accepted_at": "2026-12-29T12:00:00Z", "note": null, "via": "merge_gate",
        })
    );
    for gone in ["review_id", "findings", "sign_offs", "recorded"] {
        assert!(approved.get(gone).is_none(), "{gone}");
    }

    // No earlier gate asked about this PR; the calling run's own gate doesn't count either.
    let none = review_acceptance(
        home.path(),
        &["--withheld-review", "--for-run", "p2", "--pr", "4646"],
    );
    let not_asked = serde_json::json!({"accepted": false,
        "reason": "no earlier prepare-merge run asked about the withheld review of this PR"});
    assert_eq!(none, not_asked);
    assert_eq!(
        review_acceptance(
            home.path(),
            &["--withheld-review", "--for-run", "p1", "--pr", "4645"]
        ),
        not_asked
    );

    // A newer gate that asked only about a criterion is skipped.
    let criterion = test_withheld_gate_output(4645, HEAD, false);
    insert_test_merge_gate_stop(&conn, "s4", "p2", 1, "2026-12-30T09:00:00Z", &criterion);
    insert_test_pushback_gate(
        &conn,
        "s5",
        "p2",
        2,
        "2026-12-30T09:00:30Z",
        "completed",
        Some("owner"),
        None,
        Some("no"),
    );
    insert_test_wf_run(&conn, "p3", "prepare-merge", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let from_p3 = ["--withheld-review", "--for-run", "p3", "--pr", "4645"];
    assert_eq!(review_acceptance(home.path(), &from_p3)["run_id"], "p1");

    // A newer rejection of the withheld review decides.
    conn.execute(
        "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 's4'",
        [test_withheld_gate_output(4645, HEAD, true)],
    )
    .unwrap();
    assert_eq!(
        review_acceptance(home.path(), &from_p3),
        serde_json::json!({"accepted": false,
            "reason": "the newest answer about the withheld review is a rejection"})
    );

    // An approval whose gate row has no commit can't be read: exit 1, stderr, nothing on stdout.
    conn.execute(
        "DELETE FROM workflow_run_steps WHERE workflow_run_id = 'p2'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 's1'",
        [test_withheld_gate_output(4645, "", true)],
    )
    .unwrap();
    conductor_cmd(home.path())
        .args(["pipeline", "review-acceptance"])
        .args(withheld)
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("can't be read"));

    // Without --withheld-review the command answers as before, and the forms that mix them are
    // usage errors.
    let old = review_acceptance(
        home.path(),
        &["--for-run", "p2", "--pr", "4645", "--head", HEAD],
    );
    assert_eq!(old["accepted"], false);
    assert!(old["reason"].as_str().unwrap().contains("PR #4645"));
    let bad: [&[&str]; 5] = [
        &["--withheld-review"],
        &["--withheld-review", "--for-run", "p2"],
        &["--withheld-review", "--pr", "4645"],
        &[
            "--withheld-review",
            "--for-run",
            "p2",
            "--pr",
            "4645",
            "--head",
            HEAD,
        ],
        &["--withheld-review", "--gate-run", "p1"],
    ];
    for args in bad {
        conductor_cmd(home.path())
            .args(["pipeline", "review-acceptance"])
            .args(args)
            .assert()
            .code(2);
    }
}

#[test]
fn pipeline_accepted_tests_prints_the_accepted_findings_that_hold() {
    use conductor_core::test_helpers::{
        git_fixture, git_rev, insert_test_acceptance_record, insert_test_approval_gate,
        insert_test_repo, insert_test_review_stop, insert_test_wf_run, open_test_db_file,
        test_review_stop_output, write_fixture,
    };
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    let commit = |file: &str, text: &str| {
        write_fixture(dir, file, text);
        git_fixture(dir, &["add", "-A"]);
        git_fixture(dir, &["commit", "-q", "-m", "c"]);
        git_rev(dir, "HEAD")
    };
    git_fixture(dir, &["init", "-q"]);
    commit("notes.txt", "one\n");
    git_fixture(dir, &["checkout", "-q", "-b", "pr"]);
    let head = commit("src/a.rs", "one\n");

    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_wf_run(&conn, "i1", "iterate-pr", "running", None);
    insert_test_wf_run(&conn, "rev", "review-pr", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let shown = test_review_stop_output(7, &head, "false");
    insert_test_review_stop(&conn, "s1", "i1", 1, "2026-01-01T00:01:00Z", &shown);
    insert_test_approval_gate(
        &conn,
        "s2",
        "i1",
        2,
        "2026-01-01T00:02:00Z",
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        None,
    );
    insert_test_acceptance_record(&conn, "s3", "i1", 3, "2026-01-01T00:03:00Z");

    let findings = |pr: &str| {
        let args = ["--for-run", "rev", "--pr", pr];
        accepted_tests(home.path(), dir, &args)["accepted_findings"].clone()
    };
    commit("notes.txt", "two\n");
    assert_eq!(
        findings("7"),
        serde_json::json!([{
            "reviewer": "Performance", "file": "src/a.rs", "line": 10, "severity": "warning",
            "message": "allocates", "accepted_by": "devin",
            "accepted_at": "2026-01-01T00:02:30Z", "commit": head, "via": "review_stop",
        }])
    );
    assert_eq!(findings("8"), serde_json::json!([]));
    commit("src/a.rs", "two\n");
    assert_eq!(findings("7"), serde_json::json!([]));
}

/// The JSON `pipeline accepted-tests` prints with `args` in `repo`.
fn accepted_tests(
    home: &std::path::Path,
    repo: &std::path::Path,
    args: &[&str],
) -> serde_json::Value {
    let out = conductor_cmd(home)
        .current_dir(repo)
        .args(["pipeline", "accepted-tests", "--base", "main"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn pipeline_accepted_tests_reads_gates_and_replies() {
    use conductor_core::test_helpers::{
        git_fixture, git_rev, insert_test_acceptance_record, insert_test_approval_gate,
        insert_test_repo, insert_test_review_stop, insert_test_wf_run, open_test_db_file,
        set_test_accepted_tests, write_fixture,
    };
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    let tests = |names: &[&str]| -> String {
        names
            .iter()
            .map(|n| format!("#[test]\nfn {n}() {{}}\n"))
            .collect()
    };
    let commit = |names: &[&str]| {
        write_fixture(dir, "src/gates.rs", tests(names));
        git_fixture(dir, &["add", "-A"]);
        git_fixture(dir, &["commit", "-q", "-m", "c"]);
        git_rev(dir, "HEAD")
    };
    git_fixture(dir, &["init", "-q"]);
    commit(&["caches_the_token", "groups_by_owner", "stays"]);
    git_fixture(dir, &["checkout", "-q", "-b", "pr"]);
    let head = commit(&["groups_by_owner", "stays"]);

    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_wf_run(&conn, "i1", "iterate-pr", "running", None);
    insert_test_wf_run(&conn, "rev", "review-pr", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let finding = serde_json::json!({"reviewer": "Test Coverage", "file": "src/gates.rs", "line": 2,
        "severity": "critical", "message": "`caches_the_token` was removed"});
    let shown = serde_json::json!({"markers": ["stop_for_review"], "context": "c",
        "review_stop_pr": "7", "review_stop_head": head, "review_stop_review_id": "55",
        "review_stop_incomplete": "false", "review_stop_findings": [finding],
        "review_stop_sign_offs": [finding]});
    insert_test_review_stop(
        &conn,
        "s1",
        "i1",
        1,
        "2026-01-01T00:01:00Z",
        &shown.to_string(),
    );
    let for_pr = |pr: &str| accepted_tests(home.path(), dir, &["--for-run", "rev", "--pr", pr]);
    let gate = [
        "pipeline",
        "accepted-tests",
        "--base",
        "main",
        "--gate-run",
        "i1",
    ];

    // No approval yet: nothing to record, which is an error for the step that asks.
    conductor_cmd(home.path())
        .current_dir(dir)
        .args(gate)
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty());
    insert_test_approval_gate(
        &conn,
        "s2",
        "i1",
        2,
        "2026-01-01T00:02:00Z",
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        None,
    );
    let covered = accepted_tests(home.path(), dir, &["--gate-run", "i1"]);
    let new = covered["new_acceptances"].as_array().unwrap();
    assert_eq!(new.len(), 1);
    assert_eq!(new[0]["name"], "caches_the_token");
    assert_eq!(new[0]["via"], "review_stop");
    assert_eq!(new[0]["commit"], head);
    assert_eq!(covered["accepted_tests"].as_array().unwrap().len(), 1);
    // Not recorded yet, so no other run sees it.
    assert_eq!(for_pr("7")["accepted_tests"], serde_json::json!([]));

    insert_test_acceptance_record(&conn, "s3", "i1", 3, "2026-01-01T00:03:00Z");
    set_test_accepted_tests(&conn, "s3", new);
    commit(&["stays"]);
    let state = for_pr("7");
    assert_eq!(state["head"], git_rev(dir, "HEAD"));
    assert_eq!(state["accepted_tests"][0]["name"], "caches_the_token");
    assert_eq!(state["open_tests"].as_array().unwrap().len(), 1);
    assert_eq!(state["open_tests"][0]["name"], "groups_by_owner");
    assert_eq!(state["new_acceptances"], serde_json::json!([]));
    assert!(state["section"]
        .as_str()
        .unwrap()
        .contains("(accepted by `devin` at `"));
    assert_eq!(for_pr("8")["accepted_tests"], serde_json::json!([]));

    // A reply covers what was listed at the reviewed commit, not the later removal.
    let output = |step: &str, o: serde_json::Value| {
        serde_json::json!({"step": step, "context": "", "markers": [],
                           "structured_output": o.to_string()})
    };
    let raised = serde_json::json!({"file": "src/gates.rs", "line": 2, "severity": "critical",
        "sign_off": true, "message": "`caches_the_token` was removed"});
    let prior = serde_json::json!([
        output(
            "review-test-coverage",
            serde_json::json!({"approved": false, "findings": [raised]})
        ),
        output(
            "fetch-pr-replies",
            serde_json::json!({"replies_review_commit": head, "replies": [
            {"author": "devin", "author_association": "OWNER", "author_type": "User",
             "path": "src/gates.rs", "body": "accepted", "at": "2026-01-03T00:00:00Z",
             "url": "https://github.com/o/r/pull/8#issuecomment-1"}]})
        ),
        output(
            "review-reply-check",
            serde_json::json!({"answered": [
            {"reviewer": "Test Coverage", "file": "src/gates.rs", "line": 2,
             "answered_by": "devin"}]})
        ),
    ]);
    let out = conductor_cmd(home.path())
        .current_dir(dir)
        .env("PRIOR_CONTEXTS", prior.to_string())
        .args([
            "pipeline",
            "accepted-tests",
            "--base",
            "main",
            "--for-run",
            "rev",
            "--pr",
            "8",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let state: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        state["new_acceptances"].as_array().unwrap().len(),
        1,
        "{state}"
    );
    assert_eq!(state["new_acceptances"][0]["via"], "reply");
    assert_eq!(state["accepted_tests"][0]["name"], "caches_the_token");
    assert_eq!(state["open_tests"][0]["name"], "groups_by_owner");

    // The same history in PRIOR_CONTEXTS_FILE (#4413), which wins over PRIOR_CONTEXTS, gives the
    // same answer; a file that can't be read is an error naming it.
    let files = tempfile::tempdir().unwrap();
    let file = files.path().join("prior.json");
    std::fs::write(&file, prior.to_string()).unwrap();
    let for_run = [
        "pipeline",
        "accepted-tests",
        "--base",
        "main",
        "--for-run",
        "rev",
        "--pr",
        "8",
    ];
    let from_file = conductor_cmd(home.path())
        .current_dir(dir)
        .env("PRIOR_CONTEXTS", "[]")
        .env("PRIOR_CONTEXTS_FILE", &file)
        .args(for_run)
        .output()
        .unwrap();
    assert_eq!(from_file.status.code(), Some(0), "{from_file:?}");
    assert_eq!(from_file.stdout, out.stdout);
    let missing = files.path().join("missing.json");
    conductor_cmd(home.path())
        .current_dir(dir)
        .env("PRIOR_CONTEXTS", prior.to_string())
        .env("PRIOR_CONTEXTS_FILE", &missing)
        .args(for_run)
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(missing.to_str().unwrap()));
}

#[test]
fn pipeline_accepted_tests_reads_the_merge_gate() {
    use conductor_core::test_helpers::{
        git_fixture, git_rev, insert_test_merge_gate_stop, insert_test_merge_record,
        insert_test_pushback_gate, insert_test_repo, insert_test_wf_run, open_test_db_file,
        set_test_accepted_tests, write_fixture,
    };
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    let commit = |text: &str| {
        write_fixture(dir, "src/gates.rs", text);
        git_fixture(dir, &["add", "-A"]);
        git_fixture(dir, &["commit", "-q", "-m", "c"]);
        git_rev(dir, "HEAD")
    };
    git_fixture(dir, &["init", "-q"]);
    commit("#[test]\nfn caches_the_token() {}\n#[test]\nfn groups_by_owner() {}\n");
    git_fixture(dir, &["checkout", "-q", "-b", "pr"]);
    let head = commit("");

    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_wf_run(&conn, "p1", "prepare-merge", "running", None);
    insert_test_wf_run(&conn, "rev", "review-pr", "running", None);
    conn.execute("UPDATE workflow_runs SET repo_id = 'r1'", [])
        .unwrap();
    let removed = serde_json::json!({"reviewer": "Test Coverage", "file": "src/gates.rs",
        "line": 2, "severity": "critical", "message": "`caches_the_token` was removed"});
    // An ordinary finding that names the other test and is at its line.
    let slow = serde_json::json!({"reviewer": "Performance", "file": "src/gates.rs", "line": 4,
        "severity": "warning", "message": "`groups_by_owner` was slow"});
    let shown = serde_json::json!({"markers": ["ask_person"], "context": "c",
        "review_stop_pr": "7", "review_stop_head": head, "review_stop_review_id": "55",
        "review_stop_incomplete": "false", "review_stop_findings": [removed, slow],
        "review_stop_sign_offs": [removed]});
    let started = "2026-01-01T00:01:00Z";
    insert_test_merge_gate_stop(&conn, "s1", "p1", 1, started, &shown.to_string());
    insert_test_pushback_gate(
        &conn,
        "s2",
        "p1",
        2,
        "2026-01-01T00:02:00Z",
        "completed",
        Some("devin"),
        Some("2026-01-01T00:02:30Z"),
        None,
    );
    let covered = accepted_tests(home.path(), dir, &["--gate-run", "p1"]);
    let new = covered["new_acceptances"].as_array().unwrap();
    assert_eq!(new.len(), 1, "{covered}");
    assert_eq!(new[0]["name"], "caches_the_token");
    assert_eq!(new[0]["via"], "merge_gate");
    assert_eq!(new[0]["accepted_by"], "devin");
    assert_eq!(new[0]["commit"], head);
    assert_eq!(covered["open_tests"][0]["name"], "groups_by_owner");

    let for_pr = || accepted_tests(home.path(), dir, &["--for-run", "rev", "--pr", "7"]);
    assert_eq!(for_pr()["accepted_tests"], serde_json::json!([]));
    insert_test_merge_record(&conn, "s3", "p1", 3, "2026-01-01T00:03:00Z");
    set_test_accepted_tests(&conn, "s3", new);
    let state = for_pr();
    assert_eq!(state["accepted_tests"].as_array().unwrap().len(), 1);
    assert_eq!(state["accepted_tests"][0]["name"], "caches_the_token");
    assert!(state["section"].as_str().unwrap().contains(&format!(
        "(accepted by `devin` at `{}`, merge gate)",
        &head[..7]
    )));
}

#[test]
fn pipeline_accepted_tests_never_creates_or_migrates_the_database() {
    use conductor_core::test_helpers::git_fixture;
    let repo = tempfile::tempdir().unwrap();
    git_fixture(repo.path(), &["init", "-q"]);
    git_fixture(repo.path(), &["commit", "-q", "--allow-empty", "-m", "c"]);
    let home = tempfile::tempdir().unwrap();
    let args = ["--for-run", "rev", "--pr", "7"];
    let state = accepted_tests(home.path(), repo.path(), &args);
    assert_eq!(state["accepted_tests"], serde_json::json!([]));
    assert!(!home.path().join("conductor.db").exists());

    // One form or the other, and always a base.
    let bad: [&[&str]; 4] = [
        &["--base", "main"],
        &["--base", "main", "--for-run", "rev"],
        &[
            "--base",
            "main",
            "--gate-run",
            "i1",
            "--for-run",
            "rev",
            "--pr",
            "7",
        ],
        &["--gate-run", "i1"],
    ];
    for args in bad {
        conductor_cmd(home.path())
            .args(["pipeline", "accepted-tests"])
            .args(args)
            .assert()
            .code(2);
    }
}

/// Install a fixture pipeline base into the cache of `home`, laid out as `pipeline fetch`
/// leaves it (the manifest and the checksum marker), so no test needs the network.
fn install_pipeline_base_fixture(home: &std::path::Path, version: &str, files: &[(&str, &str)]) {
    install_pipeline_base_fixture_with(home, version, None, files);
}

/// [`install_pipeline_base_fixture`] whose manifest names `min_conductor` when given.
fn install_pipeline_base_fixture_with(
    home: &std::path::Path,
    version: &str,
    min_conductor: Option<&str>,
    files: &[(&str, &str)],
) {
    use std::os::unix::fs::PermissionsExt;
    let dir = home.join("pipeline-base").join(version);
    let mut manifest = format!("version = \"{version}\"\ncommit = \"fixture\"\n");
    if let Some(min) = min_conductor {
        manifest.push_str(&format!("min_conductor = \"{min}\"\n"));
    }
    write_fixture(&dir, ".conductor/pipeline-base.toml", manifest);
    write_fixture(&dir, ".sha256", format!("{}\n", "ab".repeat(32)));
    for (rel, content) in files {
        write_fixture(&dir, &format!(".conductor/{rel}"), content);
        if rel.starts_with("scripts/") {
            let path = dir.join(".conductor").join(rel);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

const BASE_ONLY_WORKFLOW: &str = "workflow base-only {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call workflow base-child\n}\n";
const BASE_ONLY_CHILD: &str = "workflow base-child {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  script prep {\n    run = \".conductor/scripts/base-prep.sh\"\n  }\n  call base-agent {\n    with = [\"base-snippet\"]\n    output = \"base-schema\"\n  }\n}\n";

fn pipeline_base_fixture_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("workflows/base-only.wf", BASE_ONLY_WORKFLOW),
        ("workflows/base-child.wf", BASE_ONLY_CHILD),
        ("scripts/base-prep.sh", "#!/bin/sh\nexit 0\n"),
        ("agents/base-agent.md", "---\nrole: actor\n---\n\nDo it.\n"),
        ("prompts/base-snippet.md", "A snippet.\n"),
        ("schemas/base-schema.yaml", "fields:\n  summary: string\n"),
    ]
}

/// A repo whose `.conductor/` holds nothing but the pin (the repo directory is also the
/// conductor home, as in the other smoke tests).
fn pin_only_repo(version: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(
        dir.path(),
        ".conductor/pipeline.toml",
        format!("base = \"{version}\"\n"),
    );
    install_pipeline_base_fixture(dir.path(), version, &pipeline_base_fixture_files());
    dir
}

/// A pin-only repo whose cached base asks for conductor 999.0.0 (#3704).
fn pin_only_repo_needing_a_newer_conductor(version: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(
        dir.path(),
        ".conductor/pipeline.toml",
        format!("base = \"{version}\"\n"),
    );
    install_pipeline_base_fixture_with(
        dir.path(),
        version,
        Some("999.0.0"),
        &pipeline_base_fixture_files(),
    );
    dir
}

/// The refusal names both versions and the upgrade step.
fn min_conductor_refusal() -> impl predicates::Predicate<str> {
    predicate::str::contains("needs conductor 999.0.0")
        .and(predicate::str::contains(env!("CARGO_PKG_VERSION")))
        .and(predicate::str::contains("./install-cli.sh"))
}

fn workflow_run_count(home: &std::path::Path) -> i64 {
    let conn = conductor_core::db::open_database(&home.join("conductor.db")).unwrap();
    conn.query_row("SELECT COUNT(*) FROM workflow_runs", [], |r| r.get(0))
        .unwrap()
}

#[cfg(unix)]
#[test]
fn workflow_run_refuses_a_base_needing_a_newer_conductor() {
    let dir = pin_only_repo_needing_a_newer_conductor("8.1.1");
    register_worktree_fixture(dir.path(), dir.path());
    conductor_cmd(dir.path())
        .args(["workflow", "run", "base-only", "r", "wt"])
        .assert()
        .failure()
        .stderr(min_conductor_refusal());
    assert_eq!(workflow_run_count(dir.path()), 0, "no run row");
}

#[test]
fn workflow_validate_refuses_a_base_needing_a_newer_conductor() {
    let dir = pin_only_repo_needing_a_newer_conductor("8.1.2");
    for extra in [
        &["base-only"][..],
        &["base-only", "--dry-run"][..],
        &["--all"][..],
    ] {
        conductor_cmd(dir.path())
            .args(smoke_args(&dir, extra))
            .assert()
            .failure()
            .stderr(min_conductor_refusal());
    }
    assert_eq!(workflow_run_count(dir.path()), 0, "no smoke run row");
}

#[test]
fn pipeline_fetch_caches_but_refuses_a_base_needing_a_newer_conductor() {
    let dir = pin_only_repo_needing_a_newer_conductor("8.1.3");
    conductor_cmd(dir.path())
        .current_dir(dir.path())
        .args(["pipeline", "fetch", "8.1.3"])
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(min_conductor_refusal().and(predicate::str::contains("cached at")));
    assert!(dir
        .path()
        .join("pipeline-base/8.1.3/.conductor/pipeline-base.toml")
        .is_file());
}

#[test]
fn pipeline_bump_refuses_a_base_needing_a_newer_conductor_before_the_worktree() {
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    write_fixture(
        checkout.path(),
        ".conductor/pipeline.toml",
        "base = \"8.1.0\"\n",
    );
    install_pipeline_base_fixture_with(
        home.path(),
        "8.1.4",
        Some("999.0.0"),
        &pipeline_base_fixture_files(),
    );
    {
        let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
        conductor_core::repo::RepoManager::new(&conn, &conductor_core::config::Config::default())
            .register(
                "r",
                checkout.path().to_str().unwrap(),
                "https://github.com/example/r.git",
                None,
            )
            .unwrap();
    }
    for dry_run in [false, true] {
        let mut args = vec!["pipeline", "bump", "8.1.4", "--repo", "r"];
        if dry_run {
            args.push("--dry-run");
        }
        conductor_cmd(home.path())
            .args(&args)
            .assert()
            .failure()
            .stderr(min_conductor_refusal());
    }
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let worktrees: i64 = conn
        .query_row("SELECT COUNT(*) FROM worktrees", [], |r| r.get(0))
        .unwrap();
    assert_eq!(worktrees, 0, "no worktree row");
    assert!(
        !home.path().join("workspaces").join("r").exists(),
        "no worktree directory"
    );
}

#[test]
fn workflow_validate_dry_run_in_a_pin_only_repo_runs_a_base_only_pipeline() {
    let dir = pin_only_repo("8.0.1");
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["base-only", "--dry-run"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  base-only"))
        .stdout(predicate::str::contains("SMOKE PASS  base-only"));
}

#[test]
fn workflow_validate_all_in_a_pin_only_repo_lists_the_base_workflows() {
    let dir = pin_only_repo("8.0.2");
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  base-only"))
        .stdout(predicate::str::contains("PASS  base-child"));
}

#[test]
fn workflow_validate_in_a_pinning_repo_prefers_the_repo_file() {
    let dir = pin_only_repo("8.0.3");
    // The repo's own base-only is broken (it calls a workflow nobody has); the base's is not.
    write_fixture(
        dir.path(),
        ".conductor/workflows/base-only.wf",
        BASE_ONLY_WORKFLOW.replace("base-child", "missing-child"),
    );
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["base-only"]))
        .assert()
        .failure()
        .stdout(predicate::str::contains("FAIL  base-only"));
}

#[test]
fn pipeline_drift_against_a_pinned_base_reports_overrides_and_not_base_files() {
    let dir = pin_only_repo("8.0.4");
    git_fixture(dir.path(), &["init", "-q", "-b", "main"]);
    // Nothing copied: everything resolves from the base, so there is no drift.
    conductor_cmd(dir.path())
        .current_dir(dir.path())
        .args(["pipeline", "drift"])
        .assert()
        .success()
        .stdout(predicate::str::contains("From base"));
    // A repo file shadowing a base file is an override, and drift.
    write_fixture(
        dir.path(),
        ".conductor/prompts/base-snippet.md",
        "My own snippet.\n",
    );
    conductor_cmd(dir.path())
        .current_dir(dir.path())
        .args(["pipeline", "drift"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("prompts/base-snippet.md"));
}

/// A git repo pinned to a fixture base `version`, with the settings `pipeline` in its
/// `pipeline.toml` and the file `verify` as its `verify.toml`: old or new setting names (#4605).
fn repo_with_setting_names(version: &str, pipeline: &str, verify: &str) -> tempfile::TempDir {
    let dir = pin_only_repo(version);
    git_fixture(dir.path(), &["init", "-q", "-b", "main"]);
    write_fixture(
        dir.path(),
        ".conductor/pipeline.toml",
        format!("base = \"{version}\"\n{pipeline}"),
    );
    write_fixture(dir.path(), ".conductor/verify.toml", verify);
    dir
}

const OLD_PIPELINE_NAMES: &str = "[ci]\npr_checks = false\n";
const OLD_VERIFY_NAMES: &str = "after_review = \"full\"\n";

/// `pipeline drift` lists each old setting name with its new one, and an old name is no drift:
/// it exits 0. With only the new names it lists nothing.
#[test]
fn pipeline_drift_lists_old_setting_names_and_exits_0() {
    let dir = repo_with_setting_names("8.2.1", OLD_PIPELINE_NAMES, OLD_VERIFY_NAMES);
    let drift = |json: bool| {
        let mut args = vec!["pipeline", "drift"];
        if json {
            args.push("--json");
        }
        let out = conductor_cmd(dir.path())
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = drift(false);
    assert!(text.contains("Old setting names (2)"), "{text}");
    assert!(
        text.contains(".conductor/pipeline.toml: `[ci] pr_checks` → `[ci] runs_on_prs`"),
        "{text}"
    );
    assert!(
        text.contains(".conductor/verify.toml: `after_review` → `checks_after_review`"),
        "{text}"
    );
    let v: serde_json::Value = serde_json::from_str(&drift(true)).unwrap();
    assert_eq!(v["drift"], false);
    assert_eq!(v["old_setting_names"][0]["old"], "`[ci] pr_checks`");
    assert_eq!(v["old_setting_names"][0]["new"], "`[ci] runs_on_prs`");
    assert_eq!(v["old_setting_names"][1]["new"], "`checks_after_review`");

    let new = repo_with_setting_names(
        "8.2.2",
        "[ci]\nruns_on_prs = false\n",
        "checks_after_review = \"full\"\n",
    );
    conductor_cmd(new.path())
        .current_dir(new.path())
        .args(["pipeline", "drift"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Old setting names").not());
}

/// `workflow validate` lists each old setting name with its new one, as information, and still
/// passes; with `--json` the list goes to stderr. With only the new names it lists nothing.
#[test]
fn workflow_validate_lists_old_setting_names_and_exits_0() {
    let dir = repo_with_setting_names("8.2.3", OLD_PIPELINE_NAMES, OLD_VERIFY_NAMES);
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("Old setting names"))
        .stdout(predicate::str::contains(
            "i info: .conductor/pipeline.toml: `[ci] pr_checks` is the old name of `[ci] runs_on_prs`",
        ))
        .stdout(predicate::str::contains(
            "i info: .conductor/verify.toml: `after_review` is the old name of `checks_after_review`",
        ));
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all", "--dry-run", "--json"]))
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "info: .conductor/pipeline.toml: `[ci] pr_checks` is the old name of `[ci] runs_on_prs`",
        ));

    let new = repo_with_setting_names(
        "8.2.4",
        "[ci]\nruns_on_prs = false\n",
        "checks_after_review = \"full\"\n",
    );
    conductor_cmd(new.path())
        .args(smoke_args(&new, &["--all"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("Old setting names").not());
}

/// A verify.toml with the old name of `[flaky] budget` and a bare-number `timeout` (#4606).
const OLD_DURATION_NAMES: &str = "[flaky]\nbudget_secs = 120\n[stages]\ntimeout = 1800\n";

/// `pipeline drift` lists `[flaky] budget_secs` with its new name, `[flaky] budget`, and exits 0
/// (#4606). A bare number in `timeout` is no old name, so it isn't listed.
#[test]
fn pipeline_drift_lists_flaky_budget_secs_and_exits_0() {
    let dir = repo_with_setting_names("8.2.5", "", OLD_DURATION_NAMES);
    let drift = |json: bool| {
        let mut args = vec!["pipeline", "drift"];
        if json {
            args.push("--json");
        }
        let out = conductor_cmd(dir.path())
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = drift(false);
    assert!(text.contains("Old setting names (1)"), "{text}");
    assert!(
        text.contains(".conductor/verify.toml: `[flaky] budget_secs` → `[flaky] budget`"),
        "{text}"
    );
    assert!(!text.contains("`[stages] timeout`"), "{text}");
    let v: serde_json::Value = serde_json::from_str(&drift(true)).unwrap();
    assert_eq!(v["drift"], false);
    let names = v["old_setting_names"].as_array().unwrap();
    assert_eq!(names.len(), 1, "{v}");
    assert_eq!(names[0]["file"], ".conductor/verify.toml");
    assert_eq!(names[0]["old"], "`[flaky] budget_secs`");
    assert_eq!(names[0]["new"], "`[flaky] budget`");
}

/// `workflow validate` lists `[flaky] budget_secs` as the old name of `[flaky] budget`, as
/// information, and still passes (#4606). A bare number in `timeout` isn't listed.
#[test]
fn workflow_validate_lists_flaky_budget_secs_and_exits_0() {
    let dir = repo_with_setting_names("8.2.6", "", OLD_DURATION_NAMES);
    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all"]))
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "i info: .conductor/verify.toml: `[flaky] budget_secs` is the old name of `[flaky] budget`",
        ))
        .stdout(predicate::str::contains("`[stages] timeout`").not());
}

/// conductor-ai's own pipeline files under `.conductor/`, except `tests/` and the paths the
/// base excludes (`pipeline/base.toml`): what a released base contains.
fn real_base_files() -> Vec<(String, String)> {
    // The same `exclude` list package-base.sh reads, so this mirrors the packaged base.
    let base_toml = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipeline/base.toml"),
    )
    .unwrap();
    #[derive(serde::Deserialize)]
    struct BaseToml {
        exclude: Vec<String>,
    }
    let excluded = toml::from_str::<BaseToml>(&base_toml).unwrap().exclude;
    assert!(
        !excluded.is_empty(),
        "no exclude entries in pipeline/base.toml"
    );
    fn walk(dir: &std::path::Path, rel: &str, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel_path = format!("{rel}/{name}");
            let path = entry.path();
            if path.is_dir() {
                walk(&path, &rel_path, out);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                out.push((rel_path, text));
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.conductor");
    let mut files = Vec::new();
    for sub in ["workflows", "scripts", "agents", "prompts", "schemas"] {
        walk(&root.join(sub), sub, &mut files);
    }
    files.retain(|(rel, _)| !excluded.contains(rel));
    // The overlay package-base.sh applies: pipeline/base-overrides/<dir>/... replaces or adds
    // .conductor/<dir>/... in the packaged base.
    let mut overrides = Vec::new();
    let ov_root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipeline/base-overrides");
    if ov_root.is_dir() {
        for sub in [
            "workflows",
            "scripts",
            "agents",
            "prompts",
            "schemas",
            "tests",
        ] {
            if ov_root.join(sub).is_dir() {
                walk(&ov_root.join(sub), sub, &mut overrides);
            }
        }
    }
    for (rel, text) in overrides {
        files.retain(|(r, _)| *r != rel);
        files.push((rel, text));
    }
    files
}

/// A repo holding only `.conductor/pipeline.toml` pinning the real base: every workflow in the
/// base validates (#3567), and the main pipelines still smoke with their hooks unfilled.
#[test]
fn workflow_validate_all_passes_in_a_repo_holding_only_the_pin_to_the_real_base() {
    let dir = tempfile::tempdir().unwrap();
    let files = real_base_files();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(r, c)| (r.as_str(), c.as_str()))
        .collect();
    install_pipeline_base_fixture(dir.path(), "8.0.5", &refs);
    write_fixture(dir.path(), ".conductor/pipeline.toml", "base = \"8.0.5\"\n");

    conductor_cmd(dir.path())
        .args(smoke_args(&dir, &["--all"]))
        .assert()
        .success()
        .stdout(predicate::str::contains("PASS  ticket-to-pr"))
        .stdout(predicate::str::contains("FAIL").not());
    for name in ["ticket-to-pr", "iterate-pr", "review-pr"] {
        conductor_cmd(dir.path())
            .args(smoke_args(&dir, &[name]))
            .assert()
            .success()
            .stdout(predicate::str::contains(format!("PASS  {name}")));
    }
    for name in ["iterate-pr", "review-pr"] {
        conductor_cmd(dir.path())
            .args(smoke_args(&dir, &[name, "--dry-run"]))
            .assert()
            .success()
            .stdout(predicate::str::contains(format!("SMOKE PASS  {name}")));
    }
}

#[test]
fn pipeline_bump_requires_a_version() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["pipeline", "bump"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<VERSION>"));
}

#[test]
fn pipeline_bump_rejects_an_invalid_version_and_an_unknown_repo() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["pipeline", "bump", "not-a-version", "--repo", "nope"])
        .assert()
        .failure();
    conductor_cmd(dir.path())
        .args(["pipeline", "bump", "9.9.9", "--repo", "nope"])
        .assert()
        .failure();
}

#[test]
fn pipeline_bump_help_lists_its_options() {
    let dir = tempfile::tempdir().unwrap();
    conductor_cmd(dir.path())
        .args(["pipeline", "bump", "--help"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("--repo")
                .and(predicate::str::contains("--ticket"))
                .and(predicate::str::contains("--from"))
                .and(predicate::str::contains("--dry-run"))
                .and(predicate::str::contains("--json")),
        );
}

/// #3828: what a `conductor` command inside an agent step writes to, in a run started with
/// `CONDUCTOR_DB_PATH` set, as the queue runner starts its runs.
#[cfg(unix)]
mod scratch_home_in_agent_step {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    struct Fixture {
        home: tempfile::TempDir,
        bin: tempfile::TempDir,
        checkout: tempfile::TempDir,
        wt: tempfile::TempDir,
    }

    impl Fixture {
        /// A worktree with an `agentic` workflow of one agent step, whose fake `claude`
        /// registers repo `inner` with `env_prefix` in front of the command.
        fn new(env_prefix: &str) -> Self {
            let wt = setup_valid_workflow_fixture();
            std::fs::write(
                wt.path().join(".conductor/workflows/agentic.wf"),
                "workflow agentic {\n  meta {\n    trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  call worker\n}\n",
            )
            .unwrap();
            let agents = wt.path().join(".conductor/agents");
            std::fs::create_dir_all(&agents).unwrap();
            std::fs::write(
                agents.join("worker.md"),
                "---\nrole: reviewer\n---\n\nRegister the repo.\n",
            )
            .unwrap();

            let fx = Self {
                home: tempfile::tempdir().unwrap(),
                bin: tempfile::tempdir().unwrap(),
                checkout: tempfile::tempdir().unwrap(),
                wt,
            };
            // A usage probe would be one more `claude` call.
            std::fs::write(
                fx.home.path().join("config.toml"),
                "[usage]\nprobe = false\n",
            )
            .unwrap();
            let conductor = Command::cargo_bin("conductor").unwrap();
            let script = format!(
                r#"#!/bin/sh
[ "$1" = "--version" ] && exit 0
cat > /dev/null
{env_prefix} '{conductor}' repo register https://github.com/example/inner.git --local-path '{checkout}' > '{bin}/inner.log' 2>&1
echo "exit $?" >> '{bin}/inner.log'
echo '{{"type":"result","result":"ok"}}'
"#,
                conductor = Path::new(conductor.get_program()).display(),
                checkout = fx.checkout.path().display(),
                bin = fx.bin.path().display(),
            );
            let claude = fx.bin.path().join("claude");
            std::fs::write(&claude, script).unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
            fx
        }

        /// Register the worktree in `db_dir`'s database and run `agentic` with
        /// `CONDUCTOR_DB_PATH` set to it, spelled as the queue runner spells it. Both the run
        /// and the agent's own command must succeed.
        fn run_on(&self, db_dir: &Path) {
            register_worktree_fixture(db_dir, self.wt.path());
            let conn = conductor_core::db::open_database(&db_dir.join("conductor.db")).unwrap();
            let db = conductor_core::db::connection_db_path(&conn).unwrap();
            drop(conn);
            let mut cmd = Command::cargo_bin("conductor").unwrap();
            common::apply_fixed_env(&mut cmd, self.home.path(), &[self.bin.path()])
                .env("CONDUCTOR_DB_PATH", db);
            let (code, _id, summary) = run_wait_json_with(cmd, &["agentic", "r", "wt"]);
            assert_eq!(code, Some(0), "summary: {summary}");
            let log = std::fs::read_to_string(self.bin.path().join("inner.log")).unwrap();
            assert!(log.ends_with("exit 0\n"), "{log}");
        }
    }

    fn repo_slugs(db_dir: &Path) -> Vec<String> {
        let conn = conductor_core::db::open_database(&db_dir.join("conductor.db")).unwrap();
        let mut stmt = conn
            .prepare("SELECT slug FROM repos ORDER BY slug")
            .unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn a_scratch_home_alone_keeps_the_agent_out_of_the_runs_database() {
        let scratch = tempfile::tempdir().unwrap();
        let fx = Fixture::new(&format!("CONDUCTOR_HOME='{}'", scratch.path().display()));
        fx.run_on(fx.home.path());
        assert_eq!(repo_slugs(scratch.path()), ["inner"]);
        assert_eq!(repo_slugs(fx.home.path()), ["r"]);
    }

    /// Commands meant for the run's own database, such as `conductor agent create-issue`.
    #[test]
    fn a_plain_command_still_writes_to_the_runs_database() {
        let fx = Fixture::new("");
        fx.run_on(fx.home.path());
        assert_eq!(repo_slugs(fx.home.path()), ["inner", "r"]);
    }

    #[test]
    fn a_database_set_by_hand_is_used_by_the_run_and_its_agent() {
        let other = tempfile::tempdir().unwrap();
        let fx = Fixture::new("");
        fx.run_on(other.path());
        assert_eq!(repo_slugs(other.path()), ["inner", "r"]);
        assert!(!fx.home.path().join("conductor.db").exists());
    }
}

#[cfg(unix)]
mod agent_run_prompt {
    use super::*;
    use conductor_core::agent::{AgentManager, StepStatus};
    use conductor_core::test_helpers::{
        insert_test_plan_step, insert_test_repo, insert_test_worktree,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Output, Stdio};
    use std::time::{Duration, Instant};

    /// Prints the result event of a successful run.
    const RESULT_OK: &str = r#"echo '{"type":"result","result":"ok"}'"#;

    struct Fixture {
        home: tempfile::TempDir,
        bin: tempfile::TempDir,
        work: tempfile::TempDir,
        /// `CONDUCTOR_STEP`, when the run belongs to a workflow step.
        step: Option<&'static str>,
    }

    impl Fixture {
        /// No `claude` on the `PATH`.
        fn new() -> Self {
            Self {
                home: tempfile::tempdir().unwrap(),
                bin: tempfile::tempdir().unwrap(),
                work: tempfile::tempdir().unwrap(),
                step: None,
            }
        }

        /// A fake `claude` that logs the arguments of each call, one line per call, then runs
        /// `body`. The prerequisite check's `--version` call isn't logged.
        fn with_claude(body: &str) -> Self {
            let fx = Self::new();
            let script = format!(
                "#!/bin/sh\n[ \"$1\" = \"--version\" ] && exit 0\necho \"$*\" >> '{}'\n{body}\n",
                fx.bin.path().join("calls.txt").display(),
            );
            let claude = fx.bin.path().join("claude");
            std::fs::write(&claude, script).unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
            fx
        }

        /// A fake `claude` that saves its stdin to [`Self::received`] and succeeds.
        fn with_recording_claude() -> Self {
            Self::with_claude(&format!(
                "cat > \"$(dirname \"$0\")/stdin.txt\"\n{RESULT_OK}"
            ))
        }

        fn received(&self) -> String {
            std::fs::read_to_string(self.bin.path().join("stdin.txt")).unwrap()
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.bin.path().join("calls.txt"))
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn conn(&self) -> rusqlite::Connection {
            conductor_core::db::open_database(&self.home.path().join("conductor.db")).unwrap()
        }

        /// Seed worktree `w1` with an earlier run that has a session and an unfinished plan,
        /// as runs made before 0.30.0 do. Returns the run's ID.
        fn seed_worktree_with_planned_run(&self) -> String {
            let conn = self.conn();
            let work = self.work.path().to_str().unwrap();
            insert_test_repo(&conn, "r1", "test-repo", work);
            insert_test_worktree(&conn, "w1", "r1", "feat-test", work);
            let mgr = AgentManager::new(&conn);
            let run = mgr.create_run(Some("w1"), "earlier", None).unwrap();
            insert_test_plan_step(&conn, &run.id, 0, "Read old code", StepStatus::Completed);
            insert_test_plan_step(&conn, &run.id, 1, "Write old fix", StepStatus::Pending);
            mgr.update_run_session_id(&run.id, "sess-old").unwrap();
            mgr.update_run_failed(&run.id, "earlier failure").unwrap();
            run.id
        }

        /// The plan rows of `run_id`, as JSON so they compare whole.
        fn plan_rows(&self, run_id: &str) -> serde_json::Value {
            let conn = self.conn();
            let steps = AgentManager::new(&conn).get_run_steps(run_id).unwrap();
            serde_json::to_value(steps).unwrap()
        }

        /// Start `conductor agent run` on a new run. The run's row needs a live PID, or the
        /// orphan reaper fails it before the command starts; the caller kills the returned
        /// placeholder process.
        fn spawn(
            &self,
            worktree_id: Option<&str>,
            prompt: &str,
            extra: &[&str],
        ) -> (String, Child, Child) {
            let prompt_file = self.work.path().join("prompt.txt");
            std::fs::write(&prompt_file, prompt).unwrap();
            let conn = self.conn();
            let mgr = AgentManager::new(&conn);
            let run = mgr.create_run(worktree_id, "p", None).unwrap();
            let placeholder = Command::new("sleep").arg("60").spawn().unwrap();
            mgr.update_run_subprocess_pid(&run.id, placeholder.id())
                .unwrap();

            let mut cmd = Command::cargo_bin("conductor").unwrap();
            common::apply_fixed_env(&mut cmd, self.home.path(), &[self.bin.path()]);
            cmd.envs(self.step.map(|step| ("CONDUCTOR_STEP", step)));
            let child = cmd
                .args(["agent", "run", "--run-id", &run.id, "--worktree-path"])
                .arg(self.work.path())
                .arg("--prompt-file")
                .arg(&prompt_file)
                .args(extra)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            (run.id, child, placeholder)
        }

        fn run(&self, worktree_id: Option<&str>, prompt: &str, extra: &[&str]) -> (String, Output) {
            let (run_id, child, mut placeholder) = self.spawn(worktree_id, prompt, extra);
            let out = child.wait_with_output().unwrap();
            placeholder.kill().unwrap();
            placeholder.wait().unwrap();
            (run_id, out)
        }

        fn assert_run(&self, run_id: &str, out: &Output, status: &str, result: &str) {
            let row: (String, Option<String>) = self
                .conn()
                .query_row(
                    "SELECT status, result_text FROM agent_runs WHERE id = ?1",
                    [run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                row,
                (status.to_string(), Some(result.to_string())),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn prompt_over_one_mib_reaches_claude_on_stdin() {
        let fx = Fixture::with_recording_claude();
        let prompt = format!("{}END-OF-PROMPT", "0123456789abcdef".repeat(100_000));
        let (run_id, out) = fx.run(None, &prompt, &[]);
        fx.assert_run(&run_id, &out, "completed", "ok");

        // Startup context is prepended, so the prompt is the tail of what arrives.
        let got = fx.received();
        assert!(got.ends_with(&prompt), "received {} bytes", got.len());
        assert!(fx.calls().concat().len() < 4096);
    }

    #[test]
    fn a_new_run_makes_one_claude_call_without_an_earlier_plan() {
        let fx = Fixture::with_recording_claude();
        fx.seed_worktree_with_planned_run();
        let (run_id, out) = fx.run(Some("w1"), "do the new work", &[]);
        fx.assert_run(&run_id, &out, "completed", "ok");

        let calls = fx.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        let got = fx.received();
        assert!(got.ends_with("do the new work"), "{got}");
        assert!(got.contains("earlier failure"), "{got}");
        for absent in ["Plan steps", "Read old code", "Write old fix"] {
            assert!(!got.contains(absent), "{absent}: {got}");
        }
        assert_eq!(fx.plan_rows(&run_id), serde_json::json!([]));
    }

    #[test]
    fn resuming_a_failed_run_makes_one_call_and_copies_no_plan() {
        let fx = Fixture::with_recording_claude();
        let earlier = fx.seed_worktree_with_planned_run();
        let plan_before = fx.plan_rows(&earlier);
        let (run_id, out) = fx.run(Some("w1"), "continue", &["--resume", "sess-old"]);
        fx.assert_run(&run_id, &out, "completed", "ok");

        let calls = fx.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].contains("--resume sess-old"), "{calls:?}");
        assert!(fx.received().ends_with("continue"));
        assert_eq!(fx.plan_rows(&run_id), serde_json::json!([]));
        assert_eq!(plan_before.as_array().unwrap().len(), 2);
        assert_eq!(fx.plan_rows(&earlier), plan_before);
    }

    #[test]
    fn an_answered_question_resumes_the_session_and_completes() {
        let fx = Fixture::with_claude(&format!(
            r#"case "$*" in *--resume*) {RESULT_OK}; exit 0;; esac
cat > /dev/null
echo '{{"type":"system","subtype":"init","session_id":"sess-new"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"[NEEDS_FEEDBACK] Which one?"}}]}}}}'
echo '{{"type":"result","result":"asked"}}'"#
        ));
        let (run_id, mut child, mut placeholder) = fx.spawn(None, "pick one", &[]);

        let conn = fx.conn();
        let mgr = AgentManager::new(&conn);
        let deadline = Instant::now() + Duration::from_secs(30);
        let request = loop {
            let pending = mgr.pending_feedback_for_run(&run_id).unwrap();
            if pending.is_some() || Instant::now() > deadline {
                break pending;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        match &request {
            Some(fb) => {
                mgr.submit_feedback(&fb.id, "the second").unwrap();
            }
            None => child.kill().unwrap(),
        }
        let out = child.wait_with_output().unwrap();
        placeholder.kill().unwrap();
        placeholder.wait().unwrap();

        let request = request.unwrap_or_else(|| {
            panic!(
                "no feedback request; stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        assert_eq!(request.prompt, "Which one?");
        fx.assert_run(&run_id, &out, "completed", "ok");
        let calls = fx.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(!calls[0].contains("--resume"), "{calls:?}");
        assert!(
            calls[1].starts_with("-p the second --resume sess-new"),
            "{calls:?}"
        );
    }

    /// Runs the agent `step` in a worktree whose own `pipeline.toml` allows everything, with
    /// `registered` as the registered checkout's. Returns the git settings `claude` got and the
    /// run's log.
    fn git_settings_and_log(step: &'static str, registered: &str) -> (Vec<String>, String) {
        let mut fx = Fixture::with_claude(&format!(
            "cat > /dev/null\nenv | grep '^GIT_CONFIG_' > \"$(dirname \"$0\")/git.txt\"\n{RESULT_OK}"
        ));
        fx.step = Some(step);
        let checkout = tempfile::tempdir().unwrap();
        write_fixture(checkout.path(), ".conductor/pipeline.toml", registered);
        write_fixture(
            fx.work.path(),
            ".conductor/pipeline.toml",
            "[agents]\ncan_push = [\"sync-docs\", \"implement\"]\n",
        );
        git_fixture(fx.work.path(), &["init", "-q", "-b", "main"]);
        for (name, push_url) in [
            ("origin", None),
            ("own", Some("https://user:secret@example.com/o/r.git")),
        ] {
            let url = "https://example.com/o/r.git";
            git_fixture(fx.work.path(), &["remote", "add", name, url]);
            if let Some(push_url) = push_url {
                git_fixture(
                    fx.work.path(),
                    &["remote", "set-url", "--push", name, push_url],
                );
            }
        }
        let conn = fx.conn();
        insert_test_repo(&conn, "r1", "test-repo", checkout.path().to_str().unwrap());
        let work = fx.work.path().to_str().unwrap();
        insert_test_worktree(&conn, "w1", "r1", "feat-test", work);
        let (run_id, out) = fx.run(Some("w1"), "go", &[]);
        fx.assert_run(&run_id, &out, "completed", "ok");
        let mut settings: Vec<String> = std::fs::read_to_string(fx.bin.path().join("git.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        settings.sort();
        (settings, String::from_utf8(out.stderr).unwrap())
    }

    #[test]
    fn an_agent_step_cannot_push_to_github_by_default() {
        let (settings, log) = git_settings_and_log("implement", "[agents]\n");
        assert_eq!(
            settings,
            [
                "GIT_CONFIG_COUNT=3",
                "GIT_CONFIG_KEY_0=url.agent-push-refused::.pushInsteadOf",
                "GIT_CONFIG_KEY_1=url.agent-push-refused::.pushInsteadOf",
                "GIT_CONFIG_KEY_2=url.agent-push-refused::.pushInsteadOf",
                "GIT_CONFIG_VALUE_0=https://",
                "GIT_CONFIG_VALUE_1=ssh://",
                "GIT_CONFIG_VALUE_2=git@",
            ]
        );
        let isolation = log.find("[conductor] Agent isolation: on").expect(&log);
        let push = log
            .find("[conductor] Push to GitHub: refused\n")
            .expect(&log);
        assert!(isolation < push, "{log}");
        let warnings = log.matches("a push to it isn't refused").count();
        assert_eq!(warnings, 1, "{log}");
        assert!(
            log.contains("[conductor] Warning: remote 'own' has a push address of its own"),
            "{log}"
        );
        assert!(!log.contains("secret"), "the address is in the log: {log}");
    }

    #[test]
    fn an_agent_in_can_push_of_the_registered_checkout_can_push() {
        let registered = "[agents]\ncan_push = [\"sync-docs\"]\n";
        let (settings, log) = git_settings_and_log("sync-docs", registered);
        assert!(settings.is_empty(), "{settings:?}");
        assert!(
            log.contains("[conductor] Push to GitHub: allowed ([agents] can_push)\n"),
            "{log}"
        );
        assert!(!log.contains("a push to it isn't refused"), "{log}");

        // Another agent of the same repo; the worktree's own file allows it, and doesn't count.
        let (settings, log) = git_settings_and_log("implement", registered);
        assert_eq!(settings.len(), 7, "{settings:?}");
        assert!(log.contains("Push to GitHub: refused\n"), "{log}");
    }

    #[test]
    fn spawn_failure_reports_the_os_error_as_a_result_event() {
        // No `claude` here or on the pinned PATH.
        let fx = Fixture::new();
        let (run_id, out) = fx.run(None, "hello", &[]);

        let stdout = String::from_utf8_lossy(&out.stdout);
        let event = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|e| e["type"] == "result")
            .unwrap_or_else(|| panic!("no result event in stdout: {stdout}"));
        assert_eq!(event["is_error"], true);
        let message = event["result"].as_str().unwrap();
        assert!(message.starts_with("Failed to spawn claude: "), "{message}");
        assert!(message.contains("No such file or directory"), "{message}");
        fx.assert_run(&run_id, &out, "failed", message);
    }
}

/// Runs `gated` to its gate, rejects it with `gate-reject --feedback`, then waits for the
/// run's outcome. Returns the wait's exit code and summary.
#[cfg(unix)]
fn reject_gate_and_wait(on_reject: &str) -> (Option<i32>, serde_json::Value) {
    let home = tempfile::tempdir().unwrap();
    let wt = setup_valid_workflow_fixture();
    add_fixture_workflow(
        wt.path(),
        "gated",
        "#!/bin/sh\necho hi\n",
        &format!(
            "  gate human_approval {{\n    prompt     = \"Approve?\"\n    timeout    = \"1h\"\n    on_timeout = fail\n{on_reject}  }}\n"
        ),
    );
    register_worktree_fixture(home.path(), wt.path());

    let (code, id, summary) = run_wait_json(home.path(), &["gated", "r", "wt"]);
    assert_eq!(code, Some(4), "summary: {summary}");
    let step_id = summary["gates"][0]["step_id"].as_str().unwrap();
    conductor_cmd(home.path())
        .args([
            "workflow",
            "gate-reject",
            &id,
            "--step-id",
            step_id,
            "--feedback",
            "another round",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("rejected"));
    let out = conductor_cmd(home.path())
        .args(["workflow", "wait", &id, "--json", "--timeout", "60"])
        .output()
        .unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("wait JSON: {e}: {}", String::from_utf8_lossy(&out.stdout)));

    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let steps = conductor_core::workflow::get_workflow_steps(&conn, &id).unwrap();
    let gate = steps
        .iter()
        .find(|s| s.gate_type.is_some())
        .expect("gate step");
    assert_eq!(gate.gate_feedback.as_deref(), Some("another round"));
    (out.status.code(), summary)
}

/// `gate-reject` leaves the outcome to the engine (#3724): a gate with
/// `on_reject = continue` goes on, and the run completes.
#[cfg(unix)]
#[test]
fn workflow_gate_reject_lets_a_continuing_gate_complete_the_run() {
    let (code, summary) = reject_gate_and_wait("    on_reject  = continue\n");
    assert_eq!(code, Some(0), "summary: {summary}");
    assert_eq!(summary["outcome"], "completed");
}

/// Without `on_reject = continue` the engine fails the run on the rejection.
#[cfg(unix)]
#[test]
fn workflow_gate_reject_fails_the_run_by_default() {
    let (code, summary) = reject_gate_and_wait("");
    assert_eq!(code, Some(1), "summary: {summary}");
    assert_eq!(
        summary["outcome"], "stopped",
        "a person's rejection is a stop"
    );
}

/// The gate commands say when a queue item's answered run waits for a free slot (#3801).
#[test]
fn workflow_gate_commands_say_when_the_run_waits_for_a_queue_slot() {
    use conductor_core::test_helpers as th;
    let cases: [(&str, &[&str]); 3] = [
        ("gate-approve", &[]),
        ("gate-reject", &["--feedback", "a note"]),
        ("gate-feedback", &["a note"]),
    ];
    for (command, args) in cases {
        let home = tempfile::tempdir().unwrap();
        let conn = th::open_test_db_file(&home.path().join("conductor.db"));
        th::insert_test_repo(&conn, "r1", "r", "/tmp/r");
        th::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "waiting", None);
        // A live engine drives the run, so nothing reaps it.
        conn.execute(
            "UPDATE workflow_runs SET lease_until = datetime('now', '+1 hour')",
            [],
        )
        .unwrap();
        th::insert_test_wf_step(
            &conn,
            "step1",
            "run1",
            "human_review",
            "gate",
            "waiting",
            0,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        th::seed_full_queue(&conn, "r1", "run1");
        conductor_cmd(home.path())
            .args(["workflow", command, "run1", "--step-id", "step1"])
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains("waiting for a free queue slot"));
    }
}

/// Without `--step-id`, or for a gate that was already answered, the gate commands fail, name
/// the waiting gate and change nothing (#3822).
#[test]
fn workflow_gate_commands_refuse_an_answer_that_names_no_waiting_gate() {
    use conductor_core::test_helpers as th;
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_wf_run(&conn, "run1", "wf", "waiting", None);
    // A live engine drives the run, so nothing reaps it.
    conn.execute(
        "UPDATE workflow_runs SET lease_until = datetime('now', '+1 hour')",
        [],
    )
    .unwrap();
    for (id, name, position) in [("step1", "plan", 0), ("step2", "merge", 1)] {
        th::insert_test_wf_step(
            &conn,
            id,
            "run1",
            name,
            "gate",
            "waiting",
            position,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
    }
    conductor_core::workflow::approve_gate(&conn, "step1", "alice", None, None).unwrap();

    let cases: [(&str, &[&str]); 3] = [
        ("gate-approve", &[]),
        ("gate-reject", &["--feedback", "a note"]),
        ("gate-feedback", &["a note"]),
    ];
    let refused: [(&[&str], &str); 2] = [
        (&[], "must name its gate"),
        (&["--step-id", "step1"], "already approved by alice"),
    ];
    for (command, args) in cases {
        for (step, says) in refused {
            conductor_cmd(home.path())
                .args(["workflow", command, "run1"])
                .args(args)
                .args(step)
                .assert()
                .failure()
                .stderr(predicate::str::contains(says))
                .stderr(predicate::str::contains("step ID step2"));
            let (status, by): (String, Option<String>) = conn
                .query_row(
                    "SELECT status, gate_approved_by FROM workflow_run_steps WHERE id = 'step2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((status.as_str(), by), ("waiting", None), "{command}");
        }
    }
}

/// The step has to be one of the run that is named.
#[test]
fn workflow_gate_commands_refuse_the_step_of_another_run() {
    use conductor_core::test_helpers::{self as th, GateIn};
    for command in ["gate-approve", "gate-reject"] {
        let (home, conn, run_id) = home_with_item_at_gate(GateIn::TicketRun);
        th::insert_test_wf_run(&conn, "other", "wf", "failed", None);
        let owner = format!("it belongs to run {run_id}");
        gate_command(home.path(), command, &["other", "--step-id", "gate-1"])
            .failure()
            .stderr(predicate::str::contains(owner));
        assert_eq!(step_status(&conn, "gate-1"), "waiting", "{command}");
    }
}

/// `workflow resume` refuses a run that can't be resumed as asked, and says why.
#[cfg(unix)]
#[test]
fn workflow_resume_refuses_or_runs_in_the_foreground() {
    let home = tempfile::tempdir().unwrap();
    let (_fx, marker, run_id) = failed_usage_limit_run(home.path(), None);
    let resume = |args: &[&str]| {
        conductor_cmd(home.path())
            .args(["workflow", "resume", &run_id])
            .args(args)
            .assert()
    };
    resume(&["--from-step", "nope"])
        .code(1)
        .stderr(predicate::str::contains("Step 'nope' not found"));
    assert_eq!(run_cols(home.path(), &run_id).0, "failed");

    std::fs::write(&marker, "").unwrap();
    let done = "Workflow resumed and completed successfully.";
    resume(&[]).success().stdout(predicate::str::contains(done));
    assert_eq!(run_cols(home.path(), &run_id).0, "completed");

    resume(&["--restart"])
        .code(1)
        .stderr(predicate::str::contains("Cannot resume a completed"));
}

/// A queue item's run is the queue runner's to resume, and only when the item failed.
#[cfg(unix)]
#[test]
fn workflow_resume_leaves_a_queued_run_to_the_queue_runner() {
    use conductor_core::queue::{self, ParkedFrom, QueueState};
    let home = tempfile::tempdir().unwrap();
    let (_fx, _marker, run_id) = failed_usage_limit_run(home.path(), None);
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let (repo_id, wt_id): (String, String) = conn
        .query_row("SELECT repo_id, id FROM worktrees", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let item_id = queue::insert_item(&conn, &repo_id, "1");
    queue::edit_item(&conn, &item_id, |item| {
        item.state = QueueState::Running;
        item.workflow_run_id = Some(run_id.clone());
        item.worktree_id = Some(wt_id.clone());
    })
    .unwrap();
    let resume = || {
        conductor_cmd(home.path())
            .args(["workflow", "resume", &run_id])
            .assert()
    };
    resume()
        .code(1)
        .stderr(predicate::str::contains("conductor queue retry"));

    let from = ParkedFrom::Run;
    queue::park_item(&conn, &item_id, "it failed", from, None, None, None).unwrap();
    resume()
        .success()
        .stdout(predicate::str::contains("the queue runner resumes it"))
        .stdout(predicate::str::contains("conductor queue run"));
    let item = queue::get_item(&conn, &item_id).unwrap();
    assert!(item.resume_from_step.is_some());
    assert_eq!(run_cols(home.path(), &run_id).0, "failed");
}

/// `conductor workflow <command> <args>`, with a note when it rejects.
fn gate_command(
    home: &std::path::Path,
    command: &str,
    args: &[&str],
) -> assert_cmd::assert::Assert {
    let note: &[&str] = match command {
        "gate-reject" => &["--feedback", "a note"],
        _ => &[],
    };
    conductor_cmd(home)
        .args(["workflow", command])
        .args(args)
        .args(note)
        .assert()
}

/// The stored status of the step `id`.
fn step_status(conn: &rusqlite::Connection, id: &str) -> String {
    conn.query_row(
        "SELECT status FROM workflow_run_steps WHERE id = ?1",
        [id],
        |r| r.get(0),
    )
    .unwrap()
}

/// A home with the repo `alpha`, whose ticket 1 waits at the gate `gate-1` in `place`. Returns
/// the run that holds the gate too.
fn home_with_item_at_gate(
    place: conductor_core::test_helpers::GateIn,
) -> (tempfile::TempDir, rusqlite::Connection, String) {
    use conductor_core::test_helpers as th;
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/gate-by-ticket-alpha");
    let run_id = th::seed_item_at_gate(&conn, "r1", "1", place);
    (home, conn, run_id)
}

/// `--ticket` answers the gate in the ticket run, a child run or the merge run, and the run ID
/// still does (#4002).
#[test]
fn workflow_gate_commands_answer_by_ticket_or_by_run_id() {
    use conductor_core::test_helpers::GateIn;
    for place in GateIn::ALL {
        for (command, status) in [("gate-approve", "completed"), ("gate-reject", "failed")] {
            for by_ticket in [true, false] {
                let (home, conn, run_id) = home_with_item_at_gate(place);
                let holder = if by_ticket {
                    vec!["--ticket", "alpha#1"]
                } else {
                    vec![run_id.as_str()]
                };
                let args = [holder, vec!["--step-id", "gate-1"]].concat();
                gate_command(home.path(), command, &args).success();
                assert_eq!(step_status(&conn, "gate-1"), status, "{place:?} {args:?}");
            }
        }
    }
}

/// A refused answer by ticket changes nothing and lists every gate waiting in the item's runs;
/// the gate named is the only one answered (#4002).
#[test]
fn workflow_gate_commands_refuse_an_answer_by_ticket_that_names_no_waiting_gate() {
    use conductor_core::test_helpers::{self as th, GateIn};
    for command in ["gate-approve", "gate-reject"] {
        let (home, conn, run_id) = home_with_item_at_gate(GateIn::MergeRun);
        // Ticket 1's child run waits at a gate too, and its ticket run had one answered.
        for (id, run) in [("second", "child-1"), ("answered", "run-1")] {
            let at = "2026-01-01T00:01:00Z";
            th::insert_test_approval_gate(&conn, id, run, 2, at, "waiting", None, None, None);
        }
        conductor_core::workflow::approve_gate(&conn, "answered", "alice", None, None).unwrap();
        conductor_core::queue::insert_item(&conn, "r1", "2");

        let refused: [(&[&str], &str); 3] = [
            (&[], "must name its gate"),
            (&["--step-id", "nope"], "there is no such step"),
            (&["--step-id", "answered"], "already approved by alice"),
        ];
        for (step, says) in refused {
            let args = [&["--ticket", "alpha#1"][..], step].concat();
            gate_command(home.path(), command, &args)
                .failure()
                .stderr(predicate::str::contains(says))
                .stderr(predicate::str::contains(format!(
                    "(run {run_id}, step ID gate-1)"
                )))
                .stderr(predicate::str::contains("(run child-1, step ID second)"));
        }
        for (ticket, says) in [
            ("alpha#2", "alpha#2 has no gate waiting: it is pending"),
            ("alpha#9", "no queue item matches 'alpha#9'"),
        ] {
            gate_command(
                home.path(),
                command,
                &["--ticket", ticket, "--step-id", "gate-1"],
            )
            .failure()
            .stderr(predicate::str::contains(says));
        }
        for args in [
            &[
                run_id.as_str(),
                "--ticket",
                "alpha#1",
                "--step-id",
                "gate-1",
            ][..],
            &["--step-id", "gate-1"][..],
        ] {
            gate_command(home.path(), command, args)
                .code(2)
                .stderr(predicate::str::contains("RUN_ID"));
        }
        assert_eq!(step_status(&conn, "gate-1"), "waiting");
        assert_eq!(step_status(&conn, "second"), "waiting");

        let args = ["--ticket", "alpha#1", "--step-id", "second"];
        gate_command(home.path(), command, &args).success();
        assert_ne!(step_status(&conn, "second"), "waiting");
        assert_eq!(step_status(&conn, "gate-1"), "waiting");
    }
}

/// `queue status --json` names the child run that holds a gate, and its step (#4002).
#[test]
fn queue_status_names_the_run_and_step_of_a_gate_in_a_child_run() {
    use conductor_core::test_helpers::GateIn;
    let (home, _conn, run_id) = home_with_item_at_gate(GateIn::ChildRun);
    let out = conductor_cmd(home.path())
        .args(["queue", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let item = &status["items"][0];
    assert_ne!(item["workflow_run_id"], run_id.as_str());
    assert_eq!(item["waiting_gate"]["run_id"], run_id.as_str());
    assert_eq!(item["waiting_gate"]["step_id"], "gate-1");
    assert_eq!(
        item["person_request"]["gate"],
        serde_json::json!({"run_id": run_id, "step_id": "gate-1"})
    );
}

/// `queue status` hides finished items and stays plain in a pipe; `--all`, `--color always` and
/// `--json` behave as documented (#3838).
#[test]
fn queue_status_color_and_finished_items() {
    use conductor_core::{queue, test_helpers as th};
    const HIDDEN: &str = "1 finished item hidden (use --all to show it)";
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-status-alpha");
    th::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "failed", None);
    let (parked, merged) = th::seed_full_queue(&conn, "r1", "run1");
    let (reason, from) = ("failed at verify: boom", queue::ParkedFrom::Run);
    queue::park_item(&conn, &parked, reason, from, None, None, None).unwrap();
    queue::set_state(&conn, &merged, queue::QueueState::Merged, None).unwrap();
    let status = |args: &[&str], envs: &[(&str, &str)]| -> String {
        let out = conductor_cmd(home.path())
            .args(["queue", "status"])
            .args(args)
            .envs(envs.iter().copied())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).unwrap()
    };
    // The runner's heartbeat age above the table changes between calls.
    let table = |text: &str| text[text.find("POS ").unwrap()..].to_string();

    let plain = status(&[], &[]);
    assert!(!plain.contains('\x1b'), "{plain:?}");
    assert!(
        plain.contains("alpha#901") && !plain.contains("alpha#902"),
        "{plain}"
    );
    assert!(plain.trim_end().ends_with(HIDDEN), "{plain}");
    for text in [
        status(&["--color", "never"], &[]),
        status(&[], &[("NO_COLOR", "1")]),
        status(&[], &[("CLICOLOR_FORCE", "1")]),
    ] {
        assert_eq!(table(&text), table(&plain));
    }

    for colored in [
        status(&["--color", "always"], &[]),
        status(&["--color", "always"], &[("NO_COLOR", "1")]),
    ] {
        assert!(colored.contains("\x1b[31mfailed   \x1b[0m"), "{colored:?}");
    }

    let all = status(&["--all"], &[]);
    assert!(all.contains("alpha#902"), "{all}");
    assert!(!all.contains("hidden"), "{all}");

    let json = status(&["--json", "--color", "always"], &[]);
    assert!(!json.contains('\x1b'), "{json:?}");
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().any(|i| i["state"] == "merged"));
    // People read "failed"; scripts still read `parked` (#3848).
    assert!(
        plain.contains("failed at verify: boom; retry: conductor queue retry alpha#901"),
        "{plain}"
    );
    assert!(!plain.contains("parked"), "{plain}");
    let failed = items.iter().find(|i| i["ticket"] == "901").unwrap();
    assert_eq!(failed["state"], "parked");
    assert_eq!(failed["retry"]["options"][0]["action"], "start_over");
}

/// `queue recheck` makes the check of a ticket that passed due (#4303), says so when it already is,
/// and refuses a ticket that started.
#[test]
fn queue_recheck_checks_a_passed_ticket_again() {
    use conductor_core::queue::{self, CheckState};
    use conductor_core::test_helpers::{self as th, queue_fixture};
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-recheck-alpha");
    let passed = |item: &mut queue::QueueItem| {
        item.check = Some(queue_fixture::check(CheckState::Passed));
    };
    let waiting = queue::insert_item(&conn, "r1", "1");
    queue::edit_item(&conn, &waiting, passed).unwrap();
    let running = queue::insert_item(&conn, "r1", "2");
    queue::edit_item(&conn, &running, passed).unwrap();
    queue::set_state(&conn, &running, queue::QueueState::Running, None).unwrap();
    let recheck = |ticket: &str| {
        conductor_cmd(home.path())
            .args(["queue", "recheck", ticket])
            .assert()
    };

    recheck("alpha#1")
        .success()
        .stdout(predicate::str::contains("Checking alpha#1 again"));
    let item = queue::get_item(&conn, &waiting).unwrap();
    assert_eq!(item.check_state(), Some(CheckState::Due));
    recheck("alpha#1")
        .success()
        .stdout(predicate::str::contains("already due"));

    recheck("alpha#2")
        .code(1)
        .stderr(predicate::str::contains("alpha#2 is running"));
    let item = queue::get_item(&conn, &running).unwrap();
    assert_eq!(item.check_state(), Some(CheckState::Passed));
}

/// `queue milestone-report --json` prints what core returns, for `--repo` or the repo of the current
/// directory (#4250).
#[test]
fn queue_report_prints_the_milestones_report() {
    use conductor_core::{queue, test_helpers as th};
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let path = checkout.path().canonicalize().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", path.to_str().unwrap());
    let queued = "2026-01-10T10:00:00Z".parse().unwrap();
    queue::insert_merged_ticket(&conn, "r1", "7", "release/1.2.0", queued);
    let report = |dir: &std::path::Path, args: &[&str]| {
        conductor_cmd(home.path())
            .current_dir(dir)
            .args(["queue", "milestone-report", "--milestone"])
            .args(args)
            .assert()
    };

    // It is merged, so the time of the call changes nothing: the `conductor` it runs reads the
    // real clock, and core's answer at a fixed time is the same.
    let (config, now) = (
        conductor_core::config::Config::default(),
        conductor_core::test_helpers::t0(),
    );
    let core = queue::milestone_report(&conn, &config, "alpha", "1.2.0", now).unwrap();
    let core = serde_json::to_value(core.unwrap()).unwrap();
    for (dir, args) in [
        (home.path(), &["1.2.0", "--repo", "alpha", "--json"][..]),
        (path.as_path(), &["1.2.0", "--json"][..]),
    ] {
        let out = report(dir, args).success().get_output().stdout.clone();
        let shown: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(shown, core, "{args:?}");
    }
    report(&path, &["1.2.0"])
        .success()
        .stdout(predicate::str::starts_with("alpha 1.2.0: 50m00s from "));

    report(home.path(), &["1.2.0"])
        .failure()
        .stderr(predicate::str::contains("--repo <slug>"));
    report(&path, &["9.9.9"])
        .failure()
        .stderr(predicate::str::contains("release/9.9.9 in alpha"));

    // The old name still works, gives the same output, and says the new one on stderr (#4004).
    for args in [&["1.2.0", "--json"][..], &["1.2.0"][..]] {
        let new = report(&path, args).success().get_output().stdout.clone();
        let old = conductor_cmd(home.path())
            .current_dir(&path)
            .args(["queue", "report", "--milestone"])
            .args(args)
            .assert()
            .success()
            .stderr(predicate::str::contains(
                "`conductor queue report` is now `conductor queue milestone-report`\n",
            ));
        assert_eq!(old.get_output().stdout, new, "{args:?}");
    }
}

/// A queue item of `r` (`r#8`) that failed, in a new home.
fn home_with_a_failed_item() -> (tempfile::TempDir, tempfile::TempDir, rusqlite::Connection) {
    use conductor_core::queue;
    use conductor_core::test_helpers::make_ticket;
    use conductor_core::tickets::TicketSyncer;

    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let config = conductor_core::config::Config::default();
    let repo = conductor_core::repo::RepoManager::new(&conn, &config)
        .register(
            "r",
            checkout.path().to_str().unwrap(),
            "https://github.com/example/r.git",
            None,
        )
        .unwrap();
    let syncer = TicketSyncer::new(&conn);
    syncer
        .upsert_tickets(&repo.id, &[make_ticket("8", "Issue 8")])
        .unwrap();
    let t8 = syncer.get_by_source_id(&repo.id, "8").unwrap();
    queue::add_items(&conn, &repo, &[t8], "main", "ticket-to-pr").unwrap();
    let item = queue::resolve_item(&conn, "r#8").unwrap();
    let (reason, from) = ("verify failed", queue::ParkedFrom::Run);
    queue::park_item(&conn, &item.id, reason, from, None, None, None).unwrap();
    (home, checkout, conn)
}

/// Let an agent do in `r` what `night` allows, with `attempts` marks (#3999, #4629): config.toml
/// changes `night`, the registered checkout `checkout` gets the same `[queue.agent]`, and `night`
/// is the mode in force.
fn let_agents_mark(
    home: &std::path::Path,
    checkout: &std::path::Path,
    conn: &rusqlite::Connection,
    attempts: u32,
) {
    use conductor_core::test_helpers as th;
    let night = format!("fixes = {{ attempts = {attempts}, longest = \"4h\" }}\n");
    std::fs::write(
        home.join("config.toml"),
        format!("[queue.watch_modes.night]\n{night}"),
    )
    .unwrap();
    let policy = th::NIGHT_POLICY.replace("fixes = { attempts = 1, longest = \"1h\" }\n", &night);
    assert_ne!(policy, th::NIGHT_POLICY);
    th::write_pipeline_toml(checkout, &policy);
    th::set_watch_mode(conn, "night");
}

/// The CLI records a person, an agent under `CLAUDECODE=1`, and what `--actor` says over the
/// variable (#4004). The agent's marks are allowed (#3999).
#[test]
fn queue_fixing_records_who_did_it() {
    let (home, checkout, conn) = home_with_a_failed_item();
    let_agents_mark(home.path(), checkout.path(), &conn, 10);
    let cases: [(Option<&str>, &[&str], &str); 4] = [
        (None, &[], "person"),
        (Some("1"), &[], "agent"),
        (Some("1"), &["--actor", "person"], "person"),
        (None, &["--actor", "agent"], "agent"),
    ];
    for (claudecode, actor, expected) in cases {
        for change in [&["--note", "on it"][..], &["--clear"][..]] {
            let mut cmd = conductor_cmd(home.path());
            if let Some(value) = claudecode {
                cmd.env("CLAUDECODE", value);
            }
            cmd.args(["queue", "fixing", "r#8"])
                .args(change)
                .args(actor)
                .assert()
                .success();
        }
        let recorded: Vec<(String, String, Option<String>)> = conn
            .prepare("SELECT actor, kind, note FROM queue_actions ORDER BY rowid DESC LIMIT 2")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let row = |kind: &str, note: Option<&str>| {
            (
                expected.to_string(),
                kind.to_string(),
                note.map(str::to_string),
            )
        };
        let want = [row("fixing_clear", None), row("fixing", Some("on it"))];
        assert_eq!(recorded, want, "CLAUDECODE={claudecode:?} {actor:?}");
    }
}

/// `queue recap --json` prints core's recap, and the text lists the same items (#4004).
#[test]
fn queue_recap_prints_cores_recap() {
    use conductor_core::queue;
    let (home, checkout, conn) = home_with_a_failed_item();
    let_agents_mark(home.path(), checkout.path(), &conn, 1);
    // An agent marked it, so the recap lists an agent action with its note.
    conductor_cmd(home.path())
        .env("CLAUDECODE", "1")
        .args(["queue", "fixing", "r#8", "--note", "on it"])
        .assert()
        .success();
    conductor_cmd(home.path())
        .args(["queue", "fixing", "r#8", "--clear"])
        .assert()
        .success();

    let since = "2026-01-01T00:00:00Z";
    let out = conductor_cmd(home.path())
        .args(["queue", "recap", "--since", since, "--repo", "r", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let shown: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let until = shown["until"].as_str().unwrap().to_string();
    let now = chrono::DateTime::parse_from_rfc3339(&until)
        .unwrap()
        .to_utc();
    let config = conductor_core::config::Config::default();
    let core = queue::queue_recap(&conn, &config, since.parse().unwrap(), Some("r"), now);
    let core = serde_json::to_value(core.unwrap()).unwrap();
    assert_eq!(shown, core);
    let actions = shown["agent_actions"].as_array().unwrap();
    assert_eq!(actions.len(), 1, "only the agent's action: {shown:#}");
    assert_eq!(actions[0]["note"], "on it");
    assert_eq!(shown["waiting"][0]["ticket"], "8", "{shown:#}");

    conductor_cmd(home.path())
        .args(["queue", "recap", "--since", since])
        .assert()
        .success()
        .stdout(predicate::str::contains("Waiting for you"))
        .stdout(predicate::str::contains("agent: "))
        .stdout(predicate::str::contains("on it"));
    conductor_cmd(home.path())
        .args(["queue", "recap", "--since", "soon"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("soon"));
}

/// `queue recap --json` prints what the per-item reading from before #4493 gave, of every repo
/// and of one, on a home with an item in every queue state and merged items in every shape the
/// recap reads.
#[test]
fn queue_recap_json_is_the_recap_of_the_one_by_one_reading() {
    use conductor_core::queue;
    use conductor_core::test_helpers::{insert_test_repo, open_test_db_file, queue_fixture as fx};

    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    // The binary reads the real clock, so the home is seeded at it.
    let seeded = chrono::Utc::now();
    fx::seed_at(&conn, seeded);
    insert_test_repo(&conn, "r-zeta", "zeta", "/nonexistent/zeta");
    queue::insert_recap_history(&conn, "r-zeta", seeded);
    let since =
        (seeded - chrono::Duration::hours(12)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let config = conductor_core::config::Config::default();

    for repo in [None, Some("zeta")] {
        let mut args = vec!["queue", "recap", "--since", since.as_str(), "--json"];
        if let Some(repo) = repo {
            args.extend(["--repo", repo]);
        }
        let out = conductor_cmd(home.path())
            .args(&args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let shown: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let until = shown["until"].as_str().unwrap().to_string();
        let now = chrono::DateTime::parse_from_rfc3339(&until)
            .unwrap()
            .to_utc();
        let before = queue::queue_recap_before(&conn, &config, since.parse().unwrap(), repo, now);
        let before = serde_json::to_value(before.unwrap()).unwrap();
        assert_eq!(shown, before, "repo {repo:?}");
        let merged = shown["merged"].as_array().unwrap();
        assert!(merged.len() >= 8, "the seeded merges: {shown:#}");
        assert!(
            !shown["not_recorded"].as_array().unwrap().is_empty(),
            "{shown:#}"
        );
    }
}

/// `conductor <args>` in `home`, from an agent's shell (`CLAUDECODE=1`) when `agent` (#3999).
fn conductor_as(home: &std::path::Path, agent: bool, args: &[&str]) -> assert_cmd::assert::Assert {
    let mut cmd = conductor_cmd(home);
    if agent {
        cmd.env("CLAUDECODE", "1");
    }
    cmd.args(args).assert()
}

/// `assert` is an agent's refusal (#3999): exit 74, and a message that names each of `parts`.
fn assert_agent_refused(assert: assert_cmd::assert::Assert, parts: &[&str]) {
    let out = assert.code(74).get_output().stderr.clone();
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("refused for an agent"), "{text}");
    for part in parts {
        assert!(text.contains(part), "{part}: {text}");
    }
}

/// `assert` isn't an agent's refusal: a watch mode or a policy didn't stop it.
fn assert_not_refused(assert: assert_cmd::assert::Assert) {
    let out = assert.get_output();
    let text = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(74), "{text}");
    assert!(!text.contains("refused for an agent"), "{text}");
}

/// The step status of the gate `step_id`.
fn gate_status(conn: &rusqlite::Connection, step_id: &str) -> String {
    conn.query_row(
        "SELECT status FROM workflow_run_steps WHERE id = ?1",
        [step_id],
        |r| r.get(0),
    )
    .unwrap()
}

/// `queue watch-mode` shows the mode in force (`off` by default) and sets one, `--for` gives it
/// an end after which it is `off` again, `queue status` shows it, and an agent can't set it, also
/// with `--actor person` (#3999).
#[test]
fn queue_watch_mode_shows_and_sets_the_mode_and_only_a_person_sets_it() {
    use conductor_core::test_helpers as th;
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    let shown = |agent: bool, args: &[&str]| -> serde_json::Value {
        let mut all = vec!["queue", "watch-mode"];
        all.extend_from_slice(args);
        all.push("--json");
        let out = conductor_as(home.path(), agent, &all).success();
        serde_json::from_slice(&out.get_output().stdout).unwrap()
    };

    let off = shown(false, &[]);
    assert_eq!(off["mode"], "off");
    assert!(off["until"].is_null(), "{off}");
    assert_eq!(off["limits"]["retry"], false);
    assert_eq!(off["limits"]["answer_holds"], false);
    conductor_as(home.path(), false, &["queue", "watch-mode"])
        .success()
        .stdout(predicate::str::contains("watch mode off"))
        .stdout(predicate::str::contains("off, day, night"));

    // An agent's call is refused, with `--actor person` too, and changes nothing.
    for args in [
        &["queue", "watch-mode", "night"][..],
        &["queue", "watch-mode", "night", "--actor", "person"][..],
        &["queue", "watch-mode", "off"][..],
    ] {
        assert_agent_refused(conductor_as(home.path(), true, args), &["person"]);
    }
    assert_agent_refused(
        conductor_as(
            home.path(),
            false,
            &["queue", "watch-mode", "night", "--actor", "agent"],
        ),
        &["person"],
    );
    assert_eq!(
        shown(true, &[])["mode"],
        "off",
        "an agent may still read it"
    );

    // A person sets it, until it is changed.
    conductor_as(home.path(), false, &["queue", "watch-mode", "night"])
        .success()
        .stdout(predicate::str::contains("Set: watch mode night"));
    let night = shown(false, &[]);
    assert_eq!(night["mode"], "night");
    assert!(night["until"].is_null(), "{night}");
    assert_eq!(night["limits"]["fixes"]["attempts"], 1);
    assert_eq!(night["limits"]["fixes"]["longest"], "1h");
    assert_eq!(night["limits"]["cost_cap_usd"], 20.0);

    // `--for` ends it.
    let before = chrono::Utc::now();
    let day = shown(false, &["day", "--for", "10h"]);
    assert_eq!(day["mode"], "day");
    let until = chrono::DateTime::parse_from_rfc3339(day["until"].as_str().unwrap()).unwrap();
    let left = until.to_utc() - before;
    assert!(
        left > chrono::Duration::hours(9)
            && left <= chrono::Duration::hours(10) + chrono::Duration::minutes(1),
        "{left}"
    );
    conductor_as(
        home.path(),
        false,
        &["queue", "watch-mode", "night", "--for", "soon"],
    )
    .failure()
    .stderr(predicate::str::contains("soon"));
    conductor_as(home.path(), false, &["queue", "watch-mode", "nap"])
        .failure()
        .stderr(predicate::str::contains("unknown watch mode `nap`"));

    // `queue status` shows it, as text and JSON.
    conductor_cmd(home.path())
        .args(["queue", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Watch mode: day until "));
    let out = conductor_cmd(home.path())
        .args(["queue", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(status["watch_mode"]["mode"], "day");
    assert_eq!(status["watch_mode"]["until"], day["until"]);

    // Once its time is up, the mode is `off`.
    conn.execute(
        "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES ('queue_watch_mode', ?1)",
        [r#"{"mode":"night","until":"2001-01-01T00:00:00Z","set_at":"2001-01-01T00:00:00Z"}"#],
    )
    .unwrap();
    assert_eq!(shown(false, &[])["mode"], "off");

    // `off` ends a mode at once.
    conductor_as(home.path(), false, &["queue", "watch-mode", "night"]).success();
    conductor_as(home.path(), false, &["queue", "watch-mode", "off"]).success();
    assert_eq!(shown(false, &[])["mode"], "off");
}

/// Through the CLI in an agent's shell, `queue retry`, `queue recheck` and `queue fixing` need
/// their keys in the watch mode and in the repo's `[queue.agent]`; each refusal names the mode or
/// the policy and the key, and changes nothing (#3999).
#[test]
fn an_agents_queue_commands_need_the_mode_and_the_policy() {
    use conductor_core::queue::{self, CheckState, QueueState};
    use conductor_core::test_helpers::{self as th, queue_fixture as fx};
    let (home, checkout, conn) = home_with_a_failed_item();
    let repo_id: String = conn
        .query_row("SELECT id FROM repos WHERE slug = 'r'", [], |r| r.get(0))
        .unwrap();
    let recheckable = queue::insert_item(&conn, &repo_id, "9");
    queue::edit_item(&conn, &recheckable, |item| {
        item.check = Some(fx::check(CheckState::Passed));
    })
    .unwrap();
    let agent = |args: &[&str]| conductor_as(home.path(), true, args);
    let parked = || queue::resolve_item(&conn, "r#8").unwrap().state == QueueState::Parked;
    let mark = ["queue", "fixing", "r#8", "--note", "on it", "--for", "3"];

    // Without `[queue.agent]` nothing is allowed, in any mode.
    th::set_watch_mode(&conn, "night");
    let no_policy = "has no `[queue.agent]`";
    assert_agent_refused(agent(&["queue", "retry", "r#8"]), &[no_policy, "`retry`"]);
    assert_agent_refused(
        agent(&["queue", "recheck", "r#9"]),
        &[no_policy, "`answer_holds`"],
    );
    assert_agent_refused(agent(&mark), &[no_policy, "`fixes`"]);
    assert!(parked());

    // The mode refuses: `off` allows nothing, also with `--actor person`.
    th::write_pipeline_toml(checkout.path(), th::NIGHT_POLICY);
    th::set_watch_mode(&conn, "off");
    let by_mode = "the mode refuses it";
    for retry in [
        &["queue", "retry", "r#8"][..],
        &["queue", "retry", "r#8", "--actor", "person"][..],
    ] {
        assert_agent_refused(agent(retry), &["watch mode `off`", "`retry`", by_mode]);
    }
    assert_agent_refused(
        agent(&["queue", "recheck", "r#9"]),
        &["watch mode `off`", "`answer_holds`", by_mode],
    );
    // `day` sets no marks.
    th::set_watch_mode(&conn, "day");
    assert_agent_refused(agent(&mark), &["watch mode `day`", "`fixes`", by_mode]);
    assert!(parked());
    assert!(queue::resolve_item(&conn, "r#8")
        .unwrap()
        .being_fixed
        .is_none());
    let check = || queue::get_item(&conn, &recheckable).unwrap().check_state();
    assert_eq!(check(), Some(CheckState::Passed));

    // The policy refuses what the mode allows.
    th::write_pipeline_toml(
        checkout.path(),
        "[queue.agent]\nfixes = { attempts = 1, longest = \"1h\" }\n",
    );
    let by_policy = "the repo's policy refuses it";
    assert_agent_refused(
        agent(&["queue", "retry", "r#8"]),
        &["`[queue.agent]` of r", "`retry`", by_policy],
    );
    assert_agent_refused(
        agent(&["queue", "recheck", "r#9"]),
        &["`answer_holds`", by_policy],
    );
    assert!(parked());

    // Allowed by both: the recheck in `day`, the mark in `night` (one, of at most an hour).
    th::write_pipeline_toml(checkout.path(), th::NIGHT_POLICY);
    agent(&["queue", "recheck", "r#9"]).success();
    assert_eq!(check(), Some(CheckState::Due));
    th::set_watch_mode(&conn, "night");
    agent(&mark).success();
    let fixed = queue::resolve_item(&conn, "r#8")
        .unwrap()
        .being_fixed
        .unwrap();
    let at = |t: &str| chrono::DateTime::parse_from_rfc3339(t).unwrap();
    assert_eq!(
        (at(&fixed.until) - at(&fixed.since)).num_minutes(),
        60,
        "cut to the longest of fixes"
    );
    agent(&["queue", "fixing", "r#8", "--clear"]).success();
    let again = [
        "queue", "fixing", "r#8", "--note", "again", "--actor", "person",
    ];
    assert_agent_refused(agent(&again), &["`fixes`", "watch mode `night`"]);
    assert!(queue::resolve_item(&conn, "r#8")
        .unwrap()
        .being_fixed
        .is_none());

    // And the retry.
    agent(&["queue", "retry", "r#8", "--start-over"]).success();
    assert!(!parked());
}

/// Through the CLI in an agent's shell, `queue approve` of a sign-off needs the `pipeline` gate
/// kind, and starting a ticket held as not ready is a person's in every mode (#3999).
#[test]
fn an_agents_queue_approve_needs_the_pipeline_kind_and_starting_anyway_is_a_persons() {
    use conductor_core::queue::{self, ParkedFrom, SignOff};
    use conductor_core::test_helpers::{self as th, queue_fixture as fx};
    let (home, checkout, conn) = home_with_a_failed_item();
    let repo_id: String = conn
        .query_row("SELECT id FROM repos WHERE slug = 'r'", [], |r| r.get(0))
        .unwrap();
    let id = queue::resolve_item(&conn, "r#8").unwrap().id;
    queue::edit_item(&conn, &id, |item| {
        item.parked_from = Some(ParkedFrom::Merge);
        item.sign_off = Some(SignOff::Needed);
    })
    .unwrap();
    let settling = queue::insert_item(&conn, &repo_id, "9");
    fx::mark_settling(&conn, &settling, "2999-01-01T00:00:00Z");
    th::write_pipeline_toml(checkout.path(), th::NIGHT_POLICY);
    let agent = |args: &[&str]| conductor_as(home.path(), true, args);

    th::set_watch_mode(&conn, "day");
    assert_agent_refused(
        agent(&["queue", "approve", "r#8"]),
        &[
            "watch mode `day`",
            "`answer_gates` to have pipeline",
            "the mode refuses it",
        ],
    );
    let item = queue::resolve_item(&conn, "r#8").unwrap();
    assert_eq!(item.sign_off, Some(SignOff::Needed));

    th::write_pipeline_toml(
        checkout.path(),
        "[queue.agent]\nanswer_gates = [\"plan\"]\n",
    );
    th::set_watch_mode(&conn, "night");
    assert_agent_refused(
        agent(&["queue", "approve", "r#8"]),
        &[
            "`answer_gates` to have pipeline",
            "the repo's policy refuses it",
        ],
    );
    th::write_pipeline_toml(checkout.path(), th::NIGHT_POLICY);
    // Allowed: what follows is the sign-off's own work.
    assert_not_refused(agent(&["queue", "approve", "r#8"]));

    for args in [
        &["queue", "approve", "r#9"][..],
        &["queue", "approve", "r#9", "--actor", "person"][..],
    ] {
        assert_agent_refused(agent(args), &["a person", "`night`"]);
    }
    assert_eq!(
        queue::get_item(&conn, &settling).unwrap().state,
        queue::QueueState::Parked
    );
    // A person starts it anyway.
    assert_not_refused(conductor_as(
        home.path(),
        false,
        &["queue", "approve", "r#9"],
    ));
}

/// Through the CLI in an agent's shell, a gate's approval and rejection need every kind it asks
/// for in the mode and the policy; a release's gate is a person's; and a person answers in `off`
/// without a policy (#3999).
#[test]
fn an_agents_gate_answer_needs_its_kind_and_a_persons_is_never_refused() {
    use conductor_core::test_helpers::{self as th, GateIn};
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", checkout.path().to_str().unwrap());
    th::seed_item_at_gate(&conn, "r1", "1", GateIn::MergeRun);
    th::seed_item_at_gate(&conn, "r1", "2", GateIn::MergeRun);
    // The merge gate of alpha#1 follows a merge-gate that asked for a sign-off: a `pipeline` gate.
    let asked = r#"{"asked_sign_off": "true", "shown_criteria": "[]"}"#;
    let at = "2026-01-01T00:00:00Z";
    th::insert_test_step_output(
        &conn,
        "mg-1",
        "merge-1",
        "merge-gate",
        "script",
        0,
        at,
        "[]",
        asked,
    );
    th::let_agents_act(&conn, "r1", checkout.path());
    let approve = [
        "workflow",
        "gate-approve",
        "--ticket",
        "alpha#1",
        "--step-id",
        "gate-1",
    ];
    let reject = [
        "workflow",
        "gate-reject",
        "--ticket",
        "alpha#1",
        "--step-id",
        "gate-1",
    ];
    let agent = |args: &[&str]| conductor_as(home.path(), true, args);

    th::set_watch_mode(&conn, "day");
    for answer in [&approve[..], &reject[..]] {
        assert_agent_refused(
            agent(answer),
            &[
                "watch mode `day`",
                "`answer_gates` to have pipeline",
                "the mode refuses it",
            ],
        );
    }
    th::set_watch_mode(&conn, "night");
    th::write_pipeline_toml(
        checkout.path(),
        "[queue.agent]\nanswer_gates = [\"plan\"]\n",
    );
    for answer in [&approve[..], &reject[..]] {
        assert_agent_refused(agent(answer), &["pipeline", "the repo's policy refuses it"]);
    }
    th::write_pipeline_toml(checkout.path(), "[queue]\n");
    assert_agent_refused(agent(&approve), &["has no `[queue.agent]`"]);
    th::write_pipeline_toml(checkout.path(), th::NIGHT_POLICY);

    // A release's gate is a person's, in every mode.
    conn.execute(
        "UPDATE workflow_runs SET workflow_name = 'release' WHERE id = 'merge-1'",
        [],
    )
    .unwrap();
    assert_agent_refused(agent(&approve), &["this gate is a person's", "`night`"]);
    conn.execute(
        "UPDATE workflow_runs SET workflow_name = 'verify-and-merge' WHERE id = 'merge-1'",
        [],
    )
    .unwrap();
    assert_eq!(
        gate_status(&conn, "gate-1"),
        "waiting",
        "a refusal changes nothing"
    );

    agent(&approve).success();
    assert_ne!(gate_status(&conn, "gate-1"), "waiting");

    // A person, in `off` and without a policy, answers alpha#2's gate, which has no kind.
    th::set_watch_mode(&conn, "off");
    std::fs::remove_file(checkout.path().join(".conductor/pipeline.toml")).unwrap();
    let person = [
        "workflow",
        "gate-approve",
        "--ticket",
        "alpha#2",
        "--step-id",
        "gate-2",
    ];
    conductor_as(home.path(), false, &person).success();
    assert_ne!(gate_status(&conn, "gate-2"), "waiting");
}

/// The stored `gate_approved_by` of the gate `step_id`.
fn gate_approved_by(conn: &rusqlite::Connection, step_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT gate_approved_by FROM workflow_run_steps WHERE id = ?1",
        [step_id],
        |r| r.get(0),
    )
    .unwrap()
}

/// An agent's CLI answer to a gate, approving, rejecting or approving with feedback, is stored
/// and printed as `agent for <user>`, under `CLAUDECODE=1` or `--actor agent`; a person's, with
/// `--actor person` outside an agent's shell, keeps the plain name (#4512).
#[test]
fn a_gate_answer_names_the_agent_for_the_person_or_the_person() {
    use conductor_core::test_helpers::{self as th, GateIn};
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", checkout.path().to_str().unwrap());
    th::let_agents_act(&conn, "r1", checkout.path());

    let callers: [(Option<&str>, &[&str], &str); 3] = [
        (Some("1"), &[], "agent for devin"),
        (None, &["--actor", "agent"], "agent for devin"),
        (None, &["--actor", "person"], "devin"),
    ];
    let mut ticket = 0;
    for (claudecode, actor, expected) in callers {
        for (command, done) in [
            ("gate-approve", "approved"),
            ("gate-reject", "rejected"),
            ("gate-feedback", "approved with feedback"),
        ] {
            ticket += 1;
            let ticket = ticket.to_string();
            let run_id = th::seed_item_at_gate(&conn, "r1", &ticket, GateIn::MergeRun);
            // The gate follows a merge-gate that asked for a sign-off: a `pipeline` gate, which
            // the night policy lets an agent answer.
            th::insert_test_step_output(
                &conn,
                &format!("mg-{ticket}"),
                &run_id,
                "merge-gate",
                "script",
                0,
                "2026-01-01T00:00:00Z",
                "[]",
                r#"{"asked_sign_off": "true", "shown_criteria": "[]"}"#,
            );
            let gate = format!("gate-{ticket}");
            let mut cmd = conductor_cmd(home.path());
            cmd.env("USER", "devin");
            if let Some(value) = claudecode {
                cmd.env("CLAUDECODE", value);
            }
            cmd.args(["workflow", command, &run_id, "--step-id", &gate]);
            match command {
                "gate-reject" => {
                    cmd.args(["--feedback", "not yet"]);
                }
                "gate-feedback" => {
                    cmd.arg("looks fine");
                }
                _ => {}
            }
            cmd.args(actor)
                .assert()
                .success()
                .stdout(predicate::str::contains(format!(
                    "Gate 'human_review' {done} by {expected}."
                )));
            assert_eq!(
                gate_approved_by(&conn, &gate).as_deref(),
                Some(expected),
                "{command} CLAUDECODE={claudecode:?} {actor:?}"
            );
        }
    }
}

/// `pipeline review-acceptance` takes a review stop's approval that an agent was allowed to give
/// (#4512): the night policy lets an agent answer a `review_stop` gate, and the acceptance names
/// `agent for <user>`.
#[test]
fn pipeline_review_acceptance_takes_an_approval_an_agent_was_allowed_to_give() {
    use conductor_core::test_helpers::{
        self as th, insert_test_acceptance_record, insert_test_approval_gate, insert_test_repo,
        insert_test_review_stop, insert_test_wf_run, open_test_db_file, test_review_stop_output,
    };
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", checkout.path().to_str().unwrap());
    insert_test_wf_run(&conn, "i1", "iterate-pr", "waiting", None);
    conn.execute(
        "UPDATE workflow_runs SET repo_id = 'r1', lease_until = datetime('now', '+1 hour')",
        [],
    )
    .unwrap();
    let shown = test_review_stop_output(7, HEAD, "false");
    insert_test_review_stop(&conn, "s1", "i1", 1, "2026-01-01T00:01:00Z", &shown);
    insert_test_approval_gate(
        &conn,
        "s2",
        "i1",
        2,
        "2026-01-01T00:02:00Z",
        "waiting",
        None,
        None,
        None,
    );
    insert_test_acceptance_record(&conn, "s3", "i1", 3, "2026-01-01T00:03:00Z");
    th::let_agents_act(&conn, "r1", checkout.path());

    conductor_cmd(home.path())
        .env("USER", "devin")
        .env("CLAUDECODE", "1")
        .args(["workflow", "gate-approve", "i1", "--step-id", "s2"])
        .assert()
        .success()
        .stdout(predicate::str::contains("by agent for devin."));

    let by_run = review_acceptance(home.path(), &["--gate-run", "i1"]);
    assert_eq!(by_run["accepted"], true, "{by_run:#}");
    assert_eq!(by_run["gate_step_id"], "s2");
    assert_eq!(by_run["accepted_by"], "agent for devin");
}

/// A person's CLI call, outside an agent's shell, is never refused by the mode or the policy: in
/// `off`, and in a repo without `[queue.agent]` (#3999).
#[test]
fn a_persons_queue_commands_are_never_refused() {
    use conductor_core::queue::{self, CheckState, QueueState};
    use conductor_core::test_helpers::queue_fixture as fx;
    let (home, _checkout, conn) = home_with_a_failed_item();
    let repo_id: String = conn
        .query_row("SELECT id FROM repos WHERE slug = 'r'", [], |r| r.get(0))
        .unwrap();
    let recheckable = queue::insert_item(&conn, &repo_id, "9");
    queue::edit_item(&conn, &recheckable, |item| {
        item.check = Some(fx::check(CheckState::Passed));
    })
    .unwrap();
    let person = |args: &[&str]| conductor_as(home.path(), false, args);

    person(&["queue", "recheck", "r#9"]).success();
    assert_eq!(
        queue::get_item(&conn, &recheckable).unwrap().check_state(),
        Some(CheckState::Due)
    );
    let mark = ["queue", "fixing", "r#8", "--note", "on it", "--for", "3"];
    for _ in 0..3 {
        person(&mark).success();
        person(&["queue", "fixing", "r#8", "--clear"]).success();
    }
    person(&mark).success();
    let fixed = queue::resolve_item(&conn, "r#8")
        .unwrap()
        .being_fixed
        .unwrap();
    let at = |t: &str| chrono::DateTime::parse_from_rfc3339(t).unwrap();
    assert_eq!(
        (at(&fixed.until) - at(&fixed.since)).num_hours(),
        3,
        "a person's hours stand"
    );
    person(&["queue", "fixing", "r#8", "--clear"]).success();
    person(&["queue", "retry", "r#8", "--start-over"]).success();
    assert_ne!(
        queue::resolve_item(&conn, "r#8").unwrap().state,
        QueueState::Parked
    );
    person(&["queue", "watch-mode", "night", "--for", "1h"]).success();
}

/// `queue wait` exits 13 with `release_ready` when a release the runner found ready hasn't
/// shipped, while the next release's tickets wait for it (#4748): once per release and set of
/// issues, and a wait whose `--exit-on` leaves the event out doesn't use up the report.
#[test]
fn queue_wait_release_ready() {
    use conductor_core::{queue, test_helpers as th};
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-wait-alpha");
    queue::insert_item(&conn, "r1", "51");
    queue::insert_item(&conn, "r1", "52");
    queue::seed_runner(
        &conn,
        std::process::id(),
        "test",
        chrono::Duration::hours(1),
    );
    let ready = |members: &[&str]| {
        queue::seed_ready_release(
            &conn,
            queue::release_wait::QueueRelease {
                repo: "alpha".into(),
                version: "1.4.0".into(),
                state: "no release PR from release/1.4.0 into main yet".into(),
                shipped: false,
                ready: true,
                open_issues: Vec::new(),
                not_queued: Vec::new(),
                waiting: vec!["alpha#51".into(), "alpha#52".into()],
            },
            "r1",
            members,
        )
    };
    ready(&["40", "41"]);
    let wait = |extra: &[&str], code: i32| -> serde_json::Value {
        let out = conductor_cmd(home.path())
            .args(["queue", "wait", "--json", "--timeout", "0"])
            .args(extra)
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };

    let json = wait(&[], 13);
    assert_eq!(json["outcome"], "release_ready");
    assert_eq!(json["remaining"], 2);
    let release = &json["releases"][0];
    assert_eq!(release["repo"], "alpha");
    assert_eq!(release["version"], "1.4.0");
    assert_eq!(release["ready"], true);
    assert_eq!(release["shipped"], false);
    assert_eq!(
        release["waiting"],
        serde_json::json!(["alpha#51", "alpha#52"])
    );

    // Reported once: the next wait times out, and still lists it.
    let json = wait(&[], 2);
    assert_eq!(json["outcome"], "timeout");
    assert_eq!(json["releases"][0]["version"], "1.4.0");

    // An issue added and closed: the release is reported again, but not to a wait that leaves
    // the event out, which uses up nothing.
    ready(&["40", "41", "42"]);
    assert_eq!(wait(&["--exit-on", "gate"], 2)["outcome"], "timeout");
    assert_eq!(wait(&[], 13)["outcome"], "release_ready");

    // The text says so, and how many tickets wait.
    ready(&["40", "41", "42", "43"]);
    conductor_cmd(home.path())
        .args(["queue", "wait", "--timeout", "0"])
        .assert()
        .code(13)
        .stdout(predicate::str::contains(
            "alpha 1.4.0 is ready to release: all its issues are closed. 2 tickets wait for it.",
        ));
}

/// A queue item whose script says that it waits for a person ends `queue wait` with
/// `script_waiting`, exit 14, after a gate and a failed item; `--exit-on` without `script-wait`
/// leaves it out (#4616).
#[test]
fn queue_wait_script_waiting() {
    use conductor_core::{queue, test_helpers as th};
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-wait-alpha");
    th::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "waiting", None);
    th::insert_test_wf_run(&conn, "run2", "ticket-to-pr", "running", None);
    // Live engines drive the runs, so nothing reaps them.
    conn.execute(
        "UPDATE workflow_runs SET lease_until = datetime('now', '+1 hour')",
        [],
    )
    .unwrap();
    th::insert_test_wf_step(
        &conn,
        "step1",
        "run1",
        "human_review",
        "gate",
        "waiting",
        0,
        "2026-01-01T00:00:00Z",
        None,
        None,
    );
    th::insert_test_wf_step(
        &conn,
        "step2",
        "run2",
        "verify",
        "script",
        "running",
        0,
        &chrono::Utc::now().to_rfc3339(),
        None,
        None,
    );
    let message = "Allow access in the dialog on this Mac";
    let wait = serde_json::json!({
        "kind": "person", "message": message, "since_at": "2026-01-01T00:03:00Z"
    });
    conn.execute(
        "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 'step2'",
        [wait.to_string()],
    )
    .unwrap();
    let (gated, busy) = th::seed_full_queue(&conn, "r1", "run1");
    queue::set_run(&conn, &busy, "run2").unwrap();
    queue::set_state(&conn, &busy, queue::QueueState::Running, None).unwrap();
    let wait = |extra: &[&str], code: i32| -> serde_json::Value {
        let out = conductor_cmd(home.path())
            .args(["queue", "wait", "--json", "--timeout", "0"])
            .args(extra)
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };
    let causes = |json: &serde_json::Value| -> Vec<String> {
        json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| format!("{}:{}", i["ticket"].as_str().unwrap(), i["cause"]))
            .collect()
    };

    let json = wait(&[], 4);
    assert_eq!(json["outcome"], "gate_waiting");
    assert!(
        causes(&json).contains(&"902:\"script_wait\"".to_string()),
        "{json}"
    );

    let (reason, from) = ("failed at verify: boom", queue::ParkedFrom::Run);
    queue::park_item(&conn, &gated, reason, from, None, None, None).unwrap();
    assert_eq!(wait(&[], 5)["outcome"], "parked");

    queue::set_state(&conn, &gated, queue::QueueState::Merged, None).unwrap();
    let json = wait(&[], 14);
    assert_eq!(json["outcome"], "script_waiting");
    let item = &json["items"][0];
    assert_eq!(item["ticket"], "902");
    assert_eq!(item["cause"], "script_wait");
    assert_eq!(item["run_id"], "run2");
    assert_eq!(item["script_wait"]["message"], message);
    assert_eq!(item["script_wait"]["step_id"], "step2");

    let json = wait(&["--exit-on", "gate,parked,stalled,done"], 2);
    assert_eq!(json["outcome"], "timeout");
    assert_eq!(json["remaining"], 1);

    conductor_cmd(home.path())
        .args(["queue", "wait", "--timeout", "0"])
        .assert()
        .code(14)
        .stdout(predicate::str::contains("script waits for you: alpha#902"))
        .stdout(predicate::str::contains(message));
}

/// `queue wait` exits with the documented code for each outcome, and `--json` names the items
/// behind it (#3794).
#[test]
fn queue_wait_exit_codes_and_json() {
    use conductor_core::{queue, test_helpers as th};
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-wait-alpha");
    th::insert_test_repo(&conn, "r2", "beta", "/tmp/queue-wait-beta");
    th::insert_test_wf_run(&conn, "run1", "ticket-to-pr", "waiting", None);
    // A live engine drives the run, so nothing reaps it.
    conn.execute(
        "UPDATE workflow_runs SET lease_until = datetime('now', '+1 hour')",
        [],
    )
    .unwrap();
    th::insert_test_wf_step(
        &conn,
        "step1",
        "run1",
        "human_review",
        "gate",
        "waiting",
        0,
        "2026-01-01T00:00:00Z",
        None,
        None,
    );
    // alpha: a gated item and a running one, with this process as the live runner.
    let (gated, busy) = th::seed_full_queue(&conn, "r1", "run1");
    let wait = |repo: &str, code: i32| -> serde_json::Value {
        let out = conductor_cmd(home.path())
            .args(["queue", "wait", "--json"])
            .args(["--repo", repo, "--timeout", "0"])
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };

    let json = wait("alpha", 4);
    assert_eq!(json["outcome"], "gate_waiting");
    assert_eq!(json["items"].as_array().unwrap().len(), 1);
    assert_eq!(json["items"][0]["run_id"], "run1");
    assert_eq!(
        json["items"][0]["waiting_gate"]["step_name"],
        "human_review"
    );

    // `--exit-on` picks the events that end the wait (#4174); a timeout always does.
    let exit_on = |events: &str, code: i32| -> serde_json::Value {
        let out = conductor_cmd(home.path())
            .args([
                "queue",
                "wait",
                "--json",
                "--repo",
                "alpha",
                "--timeout",
                "0",
            ])
            .args(["--exit-on", events])
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };
    assert_eq!(exit_on("gate,parked", 4)["outcome"], "gate_waiting");
    assert_eq!(exit_on("parked,slow", 2)["outcome"], "timeout");
    conductor_cmd(home.path())
        .args(["queue", "wait", "--exit-on", "gate,bogus", "--timeout", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown event `bogus`"))
        .stderr(predicate::str::contains("runner-gone"));

    // `--ignore` leaves out what an item waits for now (#4302).
    let ignore = |ticket: &str| {
        let mut cmd = conductor_cmd(home.path());
        cmd.args(["queue", "wait", "--json", "--timeout", "0"])
            .args(["--ignore", ticket]);
        cmd
    };
    let out = ignore("alpha#901").assert().code(2).get_output().clone();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["outcome"], "timeout");
    assert_eq!(json["remaining"], 1);
    assert_eq!(json["items"][0]["ticket"], "901");
    assert_eq!(json["items"][0]["cause"], "gate");
    assert_eq!(json["items"][0]["ignored"], true);
    ignore("alpha#1")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no queue item matches 'alpha#1'"));

    // beta has no items, whatever alpha's do.
    let json = wait("beta", 0);
    assert_eq!(json["outcome"], "nothing_to_run");
    assert_eq!(json["repos"], serde_json::json!(["beta"]));

    let (reason, from) = ("failed at verify: boom", queue::ParkedFrom::Run);
    queue::park_item(&conn, &gated, reason, from, None, None, None).unwrap();
    let json = wait("alpha", 5);
    assert_eq!(json["outcome"], "parked");
    let item = &json["items"][0];
    assert_eq!(item["ticket"], "901");
    assert_eq!(item["parked_reason"], "failed at verify: boom");
    assert_eq!(item["parked_from"], "run");
    assert!(item["sign_off"].is_null());
    assert_eq!(item["run_id"], "run1");
    conductor_cmd(home.path())
        .args(["queue", "wait"])
        .assert()
        .code(5)
        .stdout(predicate::str::contains(
            "failed: alpha#901: failed at verify: boom",
        ))
        .stdout(predicate::str::contains("conductor queue retry alpha#901"));

    queue::set_state(&conn, &gated, queue::QueueState::Merged, None).unwrap();
    let json = wait("alpha", 2);
    assert_eq!(json["outcome"], "timeout");
    assert_eq!(json["remaining"], 1);

    // `--cost-cap` (#3998): the running item's run is under the cap, its child run takes it over.
    th::insert_test_wf_run(&conn, "run2", "ticket-to-pr", "running", None);
    th::insert_test_wf_run(&conn, "child2", "iterate-pr", "running", None);
    conn.execute_batch(
        "UPDATE workflow_runs SET lease_until = datetime('now', '+1 hour') \
             WHERE id IN ('run2', 'child2');
         UPDATE workflow_runs SET parent_workflow_run_id = 'run2' WHERE id = 'child2';
         UPDATE workflow_runs SET parent_run_id = id || '-agent' WHERE id IN ('run2', 'child2');
         INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at, cost_usd,
             parent_run_id)
         VALUES ('agent-run2', 'w', 'p', 'completed', '2026-01-01T00:00:00Z',
                 '2026-01-01T00:01:00Z', 12.0, 'run2-agent'),
                ('agent-child2', 'w', 'p', 'completed', '2026-01-01T00:00:00Z',
                 '2026-01-01T00:01:00Z', 9.5, 'child2-agent');",
    )
    .unwrap();
    queue::set_run(&conn, &busy, "run2").unwrap();
    let cost_cap = |cap: &str, code: i32| -> serde_json::Value {
        let out = conductor_cmd(home.path())
            .args([
                "queue",
                "wait",
                "--json",
                "--repo",
                "alpha",
                "--timeout",
                "0",
            ])
            .args(["--cost-cap", cap])
            .assert()
            .code(code)
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };
    let json = cost_cap("20", 8);
    assert_eq!(json["outcome"], "over_cost");
    assert_eq!(json["cost_cap"], 20.0);
    let item = &json["items"][0];
    assert_eq!(item["id"], busy.as_str());
    assert_eq!(item["cause"], "over_cost");
    assert_eq!(item["run_id"], "run2");
    assert_eq!(item["cost_usd"], 21.5);
    assert_eq!(cost_cap("25", 2)["outcome"], "timeout");
    // Without the flag no cost ends the wait.
    assert_eq!(wait("alpha", 2)["outcome"], "timeout");
    conductor_cmd(home.path())
        .args(["queue", "wait", "--cost-cap=-5", "--timeout", "0"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--cost-cap"));

    // `queue status --json` shows the same cost, child run included.
    let out = conductor_cmd(home.path())
        .args(["queue", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let shown = status["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == busy.as_str())
        .unwrap();
    assert_eq!(shown["cost_usd"], 21.5);

    // A disk space hold (#4449) ends the wait with exit 10 once per hold, with its path and
    // free space, and `queue status --json` shows it on the runner. Only a live runner holds, so
    // this process is the runner again, at the real clock the `conductor` it runs reads.
    queue::seed_runner_at(
        &conn,
        std::process::id(),
        "test",
        chrono::Duration::hours(1),
        chrono::Utc::now(),
    );
    queue::seed_disk_hold(
        &conn,
        Some(queue::DiskHold {
            path: "/var/tmp".to_string(),
            free_gb: 4.2,
            free_bytes: 4_500_000_000,
            min_free_gb: 20,
            since: "2026-01-01T00:00:00+00:00".to_string(),
        }),
    );
    let json = wait("alpha", 10);
    assert_eq!(json["outcome"], "disk_hold");
    assert_eq!(json["disk_hold"]["path"], "/var/tmp");
    assert_eq!(json["disk_hold"]["free_gb"], 4.2);
    assert_eq!(json["disk_hold"]["min_free_gb"], 20);
    assert_eq!(wait("alpha", 2)["outcome"], "timeout");
    let out = conductor_cmd(home.path())
        .args(["queue", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(status["runner"]["disk_hold"]["path"], "/var/tmp");
    assert_eq!(status["runner"]["disk_hold"]["free_gb"], 4.2);
    queue::seed_disk_hold(&conn, None);

    queue::stop_seeded_runner(&conn);
    let json = wait("alpha", 6);
    assert_eq!(json["outcome"], "runner_gone");
    assert_eq!(json["items"][0]["id"], busy.as_str());
    assert_eq!(json["runner"]["running"], false);

    conductor_cmd(home.path())
        .args(["queue", "wait", "--repo", "nope"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("repo not found: nope"));
}

/// `queue add --before/--after` refuses both flags and an anchor that isn't queued, adding
/// nothing, and `queue move` moves several tickets as a block (#4023).
#[test]
fn queue_add_placement_refusals_and_block_move() {
    use conductor_core::test_helpers as th;
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-place-alpha");
    let config = conductor_core::config::Config::default();
    let repo = conductor_core::queue::find_repo(&conn, &config, "alpha").unwrap();
    let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
    let tickets: Vec<_> = ["1", "2", "3", "4"]
        .iter()
        .map(|n| {
            syncer
                .upsert_tickets("r1", &[th::make_ticket(n, "queued")])
                .unwrap();
            syncer.get_by_source_id("r1", n).unwrap()
        })
        .collect();
    conductor_core::queue::add_items(&conn, &repo, &tickets[..3], "main", "ticket-to-pr").unwrap();
    let order = || -> Vec<String> {
        conductor_core::queue::list_items(&conn)
            .unwrap()
            .into_iter()
            .map(|i| i.label())
            .collect()
    };

    conductor_cmd(home.path())
        .args([
            "queue", "add", "alpha", "4", "--before", "1", "--after", "2",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
    conductor_cmd(home.path())
        .args(["queue", "add", "alpha", "4", "--after", "alpha#99"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no queue item matches"));
    assert_eq!(order(), ["alpha#1", "alpha#2", "alpha#3"]);

    conductor_cmd(home.path())
        .args(["queue", "move", "alpha#3", "alpha#2", "--before", "alpha#1"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Moved alpha#3, alpha#2 before alpha#1",
        ));
    assert_eq!(order(), ["alpha#3", "alpha#2", "alpha#1"]);
    conductor_cmd(home.path())
        .args(["queue", "move", "alpha#1", "--after", "alpha#1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("relative to itself"));
}

/// `queue add --first` puts the new tickets ahead of every item not yet started, `queue move
/// --last` puts them behind every item, and two placements or none are refused, changing
/// nothing (#4036).
#[test]
fn queue_first_and_last_placements() {
    use conductor_core::test_helpers as th;
    let home = tempfile::tempdir().unwrap();
    let conn = th::open_test_db_file(&home.path().join("conductor.db"));
    th::insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-first-alpha");
    let config = conductor_core::config::Config::default();
    let repo = conductor_core::queue::find_repo(&conn, &config, "alpha").unwrap();
    let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
    let tickets: Vec<_> = ["1", "2", "3", "4"]
        .iter()
        .map(|n| {
            syncer
                .upsert_tickets("r1", &[th::make_ticket(n, "queued")])
                .unwrap();
            syncer.get_by_source_id("r1", n).unwrap()
        })
        .collect();
    let added =
        conductor_core::queue::add_items(&conn, &repo, &tickets[..3], "main", "ticket-to-pr")
            .unwrap();
    conductor_core::queue::set_state(
        &conn,
        &added.added[0].id,
        conductor_core::queue::QueueState::Running,
        None,
    )
    .unwrap();
    let order = || -> Vec<String> {
        conductor_core::queue::list_items(&conn)
            .unwrap()
            .into_iter()
            .map(|i| i.label())
            .collect()
    };

    conductor_cmd(home.path())
        .args(["queue", "add", "alpha", "4", "--first", "--no-check"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Placed first"));
    assert_eq!(order(), ["alpha#1", "alpha#4", "alpha#2", "alpha#3"]);

    conductor_cmd(home.path())
        .args(["queue", "move", "alpha#4", "--last"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Moved alpha#4 last"));
    assert_eq!(order(), ["alpha#1", "alpha#2", "alpha#3", "alpha#4"]);

    conductor_cmd(home.path())
        .args(["queue", "move", "alpha#3", "--first"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Moved alpha#3 first, ahead of every item not yet started",
        ));
    assert_eq!(order(), ["alpha#1", "alpha#3", "alpha#2", "alpha#4"]);

    conductor_cmd(home.path())
        .args(["queue", "move", "alpha#2", "--first", "--last"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
    conductor_cmd(home.path())
        .args(["queue", "add", "alpha", "4", "--first", "--before", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
    conductor_cmd(home.path())
        .args(["queue", "move", "alpha#2"])
        .assert()
        .failure();
    assert_eq!(order(), ["alpha#1", "alpha#3", "alpha#2", "alpha#4"]);
}

/// Two registered repos, `alpha` and `beta`, that both have issue #305 (#3781). `alpha`
/// also has #7 and a worktree.
struct SharedNumber {
    home: tempfile::TempDir,
    alpha: tempfile::TempDir,
    beta: tempfile::TempDir,
    alpha_worktree: tempfile::TempDir,
}

impl SharedNumber {
    fn new() -> Self {
        use conductor_core::test_helpers::{insert_test_worktree, make_ticket};
        let s = Self {
            home: tempfile::tempdir().unwrap(),
            alpha: tempfile::tempdir().unwrap(),
            beta: tempfile::tempdir().unwrap(),
            alpha_worktree: tempfile::tempdir().unwrap(),
        };
        for (slug, checkout) in [("alpha", &s.alpha), ("beta", &s.beta)] {
            conductor_cmd(s.home.path())
                .args(["repo", "register"])
                .arg(format!("https://github.com/example/{slug}.git"))
                .arg("--local-path")
                .arg(checkout.path())
                .assert()
                .success();
        }
        let conn = conductor_core::db::open_database(&s.home.path().join("conductor.db")).unwrap();
        let config = conductor_core::config::Config::default();
        let repos = conductor_core::repo::RepoManager::new(&conn, &config);
        let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
        let alpha = repos.get_by_slug("alpha").unwrap();
        let beta = repos.get_by_slug("beta").unwrap();
        syncer
            .upsert_tickets(
                &alpha.id,
                &[
                    make_ticket("305", "Alpha issue"),
                    make_ticket("7", "Only in alpha"),
                ],
            )
            .unwrap();
        syncer
            .upsert_tickets(&beta.id, &[make_ticket("305", "Beta issue")])
            .unwrap();
        insert_test_worktree(
            &conn,
            "wt-alpha",
            &alpha.id,
            "feat-x",
            s.alpha_worktree.path().to_str().unwrap(),
        );
        s
    }

    /// `conductor tickets get <args>` run from `cwd`.
    fn get(&self, cwd: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
        conductor_cmd(self.home.path())
            .current_dir(cwd)
            .args(["tickets", "get"])
            .args(args)
            .assert()
    }
}

#[test]
fn tickets_get_ambiguous_number_lists_the_matches() {
    let s = SharedNumber::new();
    s.get(s.home.path(), &["305"])
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("alpha#305 (Alpha issue)"))
        .stderr(predicate::str::contains("beta#305 (Beta issue)"));
}

#[test]
fn tickets_get_prefers_the_current_directorys_repo() {
    let s = SharedNumber::new();
    for (cwd, slug, title) in [
        (&s.alpha, "alpha", "Alpha issue"),
        (&s.beta, "beta", "Beta issue"),
        (&s.alpha_worktree, "alpha", "Alpha issue"),
    ] {
        s.get(cwd.path(), &["305"])
            .success()
            .stdout(predicate::str::contains(format!("Repo:       {slug}\n")))
            .stdout(predicate::str::contains(title))
            .stderr(predicate::str::contains("note:").not());
    }
}

#[test]
fn tickets_get_accepts_an_explicit_repo() {
    let s = SharedNumber::new();
    for args in [&["beta#305"][..], &["305", "--repo", "beta"]] {
        s.get(s.alpha.path(), args)
            .success()
            .stdout(predicate::str::contains("Repo:       beta\n"))
            .stdout(predicate::str::contains("Beta issue"));
    }
    s.get(s.alpha.path(), &["beta#305", "--repo", "alpha"])
        .failure()
        .stderr(predicate::str::contains("names repo beta"));
    s.get(s.alpha.path(), &["beta#7"])
        .failure()
        .stderr(predicate::str::contains("no ticket 7 in beta"));
}

#[test]
fn tickets_get_json_names_the_repo_and_keeps_the_note_on_stderr() {
    let s = SharedNumber::new();
    let assert = s
        .get(s.beta.path(), &["7", "--json"])
        .success()
        .stderr(predicate::str::contains(
            "note: no ticket 7 in beta; showing alpha#7",
        ));
    let json: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(json["repo"], "alpha");
    assert_eq!(json["title"], "Only in alpha");
}

/// `conductor needs-you` with nothing open says so, and `--json` lists no requests (#3927).
#[test]
fn needs_you_empty() {
    let home = tempfile::tempdir().unwrap();
    conductor_cmd(home.path())
        .arg("needs-you")
        .assert()
        .success()
        .stdout("Nothing needs you.\n");
    let out = conductor_cmd(home.path())
        .args(["needs-you", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(got, serde_json::json!({ "requests": [] }));
}

/// A home with a failed queue item being fixed (10:00) and a later agent question (11:00):
/// `--json` is the body `GET /api/needs-you` gives, claimed requests included, and the text
/// lists one line per request, oldest first (#3927).
#[test]
fn needs_you_lists_every_open_request() {
    use conductor_core::agent::AgentManager;
    use conductor_core::queue;
    use conductor_core::test_helpers::make_ticket;
    use conductor_core::tickets::TicketSyncer;
    use conductor_core::waits::PersonRequestKind;

    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    let config = conductor_core::config::Config::default();
    let repo = conductor_core::repo::RepoManager::new(&conn, &config)
        .register(
            "r",
            checkout.path().to_str().unwrap(),
            "https://github.com/example/r.git",
            None,
        )
        .unwrap();
    let syncer = TicketSyncer::new(&conn);
    syncer
        .upsert_tickets(
            &repo.id,
            &[make_ticket("7", "Issue 7"), make_ticket("8", "Issue 8")],
        )
        .unwrap();
    let t7 = syncer.get_by_source_id(&repo.id, "7").unwrap();
    let t8 = syncer.get_by_source_id(&repo.id, "8").unwrap();

    // Ticket 8 is queued, failed and being fixed, last changed at 10:00.
    queue::add_items(&conn, &repo, &[t8], "main", "ticket-to-pr").unwrap();
    let item = queue::resolve_item(&conn, "r#8").unwrap();
    let (reason, from) = ("verify failed", queue::ParkedFrom::Run);
    queue::park_item(&conn, &item.id, reason, from, None, None, None).unwrap();
    // The real clock (#4448): `needs-you` reads it, and the mark lasts two hours from it, which
    // no slow test or clock step reaches.
    let now = chrono::Utc::now();
    queue::mark_fixing(
        &conn,
        "r#8",
        "to be named",
        Some(2),
        now,
        queue::Actor::Person,
    )
    .unwrap();
    let at = "2026-12-16T10:00:00Z".parse().unwrap();
    queue::edit_item_at(&conn, &item.id, at, |item| {
        item.being_fixed.as_mut().unwrap().note = "lint".into();
    })
    .unwrap();

    // An agent on ticket 7's worktree asks a question, after the item failed.
    let worktree_id = conductor_core::new_id();
    conn.execute(
        "INSERT INTO worktrees (id, repo_id, slug, branch, path, ticket_id, status, created_at) \
         VALUES (?1, ?2, 'wt', 'feat/wt', ?3, ?4, 'active', '2026-01-01T00:00:00Z')",
        rusqlite::params![
            worktree_id,
            repo.id,
            checkout.path().to_str().unwrap(),
            t7.id
        ],
    )
    .unwrap();
    let mgr = AgentManager::new(&conn);
    let agent = mgr
        .create_run(Some(worktree_id.as_str()), "fix it", None)
        .unwrap();
    let feedback = mgr
        .request_feedback(&agent.id, "Which base?", None)
        .unwrap();
    conn.execute(
        "UPDATE feedback_requests SET created_at = '2026-12-16T11:00:00Z' WHERE id = ?1",
        [&feedback.id],
    )
    .unwrap();

    let out = conductor_cmd(home.path())
        .args(["needs-you", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let want = serde_json::to_value(conductor_core::needs_you::needs_you(&conn, &config).unwrap())
        .unwrap();
    assert_eq!(got, want);
    let requests = got["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2, "{got:#}");
    assert_eq!(requests[0]["request"]["kind"], "failed");
    assert_eq!(requests[0]["request"]["who"], "person");
    assert_eq!(requests[0]["request"]["claim"]["note"], "lint");
    assert_eq!(requests[0]["about"]["ticket"], "8");
    assert_eq!(requests[1]["request"]["kind"], "question");
    assert_eq!(requests[1]["about"]["ticket"], "7");

    let out = conductor_cmd(home.path())
        .arg("needs-you")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    for (line, kind, subject) in [
        (lines[0], PersonRequestKind::Failed, "r#8"),
        (lines[1], PersonRequestKind::Question, "r#7"),
    ] {
        let label_at = line.find(kind.label()).unwrap_or_else(|| panic!("{line}"));
        let subject_at = line.find(subject).unwrap_or_else(|| panic!("{line}"));
        let asks_at = line.find(&kind.asks()).unwrap_or_else(|| panic!("{line}"));
        assert!(label_at < subject_at && subject_at < asks_at, "{line}");
    }
    assert!(
        lines[0].contains("(being fixed: lint, until "),
        "{}",
        lines[0]
    );
    assert!(!lines[1].contains("being fixed"), "{}", lines[1]);
}

/// A run that failed outside the queue (#4637) is listed with its workflow and its error, until it
/// is dismissed; `--undo` brings it back.
#[test]
fn needs_you_lists_a_failed_run_until_it_is_dismissed() {
    use conductor_core::test_helpers::{insert_test_wf_run, set_test_wf_run_times};

    let home = tempfile::tempdir().unwrap();
    let conn = conductor_core::db::open_database(&home.path().join("conductor.db")).unwrap();
    insert_test_wf_run(
        &conn,
        "run-1",
        "release",
        "failed",
        Some("release not ready"),
    );
    // The real clock: `needs-you` reads it.
    let ended = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    set_test_wf_run_times(&conn, "run-1", &ended, Some(&ended));

    let conductor = |args: &[&str]| {
        let out = conductor_cmd(home.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let text = conductor(&["needs-you"]);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.contains("Failed  run-1  release: release not ready"),
        "{text}"
    );
    conductor(&["workflow", "dismiss", "run-1"]);
    assert_eq!(conductor(&["needs-you"]), "Nothing needs you.\n");
    conductor(&["workflow", "dismiss", "run-1", "--undo"]);
    assert_eq!(conductor(&["needs-you"]), text);
}

/// `server token` is gone (#4538): with or without `--rotate` it says what replaced it and
/// exits 27, the code of invalid input, before it makes a token file or the database. `server
/// --help` doesn't list it.
#[test]
fn server_token_is_gone_with_and_without_rotate() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["server", "token"][..], &["server", "token", "--rotate"]] {
        let out = conductor_cmd(home.path()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(27), "{args:?}: {out:?}");
        assert_eq!(
            String::from_utf8(out.stderr.clone()).unwrap(),
            "Error: `conductor server token` is gone. Make a key for each device with \
             `conductor server key create <name>`.\n",
            "{args:?}"
        );
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        assert!(!home.path().join("server-token").exists(), "{args:?}");
        assert!(!home.path().join("conductor.db").exists(), "{args:?}");
    }

    let help = conductor_cmd(home.path())
        .args(["server", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(
        !help.lines().any(|l| l.trim_start().starts_with("token")),
        "{help}"
    );
}

/// `github check-text` (#4176): exit 1 with a `match:` line for text naming a private registered
/// repo posted to a public one, 0 for clean text or a private target, 2 for an unknown target.
/// The visibilities come from a seeded cache file, so `gh` (absent here) is never asked.
#[test]
fn github_check_text_exit_codes() {
    let home = tempfile::tempdir().unwrap();
    for (url, name) in [
        ("git@github.com:acme/secret-app.git", "secret-app"),
        ("https://github.com/devco/open-lib", "open-lib"),
    ] {
        let checkout = home.path().join("src").join(name);
        std::fs::create_dir_all(&checkout).unwrap();
        conductor_cmd(home.path())
            .args(["repo", "register", url])
            .arg("--local-path")
            .arg(&checkout)
            .assert()
            .success();
    }
    // The `conductor` it runs reads the real clock (#4448): checked 12 hours before it, in the
    // middle of the cache's 24 hours, which no slow test or clock step leaves.
    let now = (chrono::Utc::now() - chrono::Duration::hours(12)).to_rfc3339();
    std::fs::create_dir_all(home.path().join("cache")).unwrap();
    std::fs::write(
        home.path().join("cache/repo-visibility.json"),
        format!(
            r#"{{"acme/secret-app": {{"private": true, "checked_at": "{now}"}},
                "devco/open-lib": {{"private": false, "checked_at": "{now}"}}}}"#
        ),
    )
    .unwrap();

    let check = |repo: &str, text: &str| {
        let mut cmd = conductor_cmd(home.path());
        cmd.args(["github", "check-text", "--repo", repo]);
        assert_cmd::Command::from_std(cmd)
            .write_stdin(text.to_string())
            .assert()
    };
    check(
        "open-lib",
        "Seen in secret-app (run 01MAD2KSHQ3RBCMGTQSHVAT1FE)",
    )
    .code(1)
    .stdout(predicate::str::contains("match: secret-app"))
    .stderr(predicate::str::contains(
        "refused to post to devco/open-lib",
    ));
    check("devco/open-lib", "Seen in a downstream app")
        .code(0)
        .stdout(predicate::str::is_empty());
    check("secret-app", "Seen in secret-app").code(0);
    check("no-such-repo", "anything").code(2);
}

/// A debug build refuses to migrate the default database of the user's home, however the
/// command names it (#4601): through `CONDUCTOR_HOME`, `CONDUCTOR_DB_PATH`, a symlink, or no
/// setting at all. `CONDUCTOR_ALLOW_DEV_MIGRATION=1` lets it migrate. `cargo test` builds the
/// binary in the test's profile, so this holds only for a debug build.
#[cfg(all(debug_assertions, unix))]
#[test]
fn a_debug_build_refuses_to_migrate_the_default_database_of_the_home() {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join(".conductor");
    std::fs::create_dir_all(&real).unwrap();
    let db = real.join("conductor.db");
    let elsewhere = tempfile::tempdir().unwrap();

    // The default database doesn't exist yet: the build creates and migrates it.
    conductor_cmd(home.path())
        .env("CONDUCTOR_HOME", &real)
        .args(["repo", "list"])
        .assert()
        .success();
    assert!(db.exists());

    // Then only runkon-pool's schema is behind.
    let versions = || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let read = |sql: &str| -> Option<i64> { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        (
            read("SELECT CAST(value AS INTEGER) FROM _conductor_meta WHERE key = 'schema_version'"),
            read("SELECT MAX(version) FROM runkon_pool_schema_versions"),
        )
    };
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "DELETE FROM runkon_pool_schema_versions \
             WHERE version = (SELECT MAX(version) FROM runkon_pool_schema_versions)",
            [],
        )
        .unwrap();
    }
    let before = versions();

    let link = elsewhere.path().join("linked.db");
    std::os::unix::fs::symlink(&db, &link).unwrap();
    let named = |cmd: &mut Command, how: &str| {
        match how {
            "CONDUCTOR_HOME" => cmd.env("CONDUCTOR_HOME", &real),
            "CONDUCTOR_DB_PATH" => cmd
                .env("CONDUCTOR_HOME", elsewhere.path())
                .env("CONDUCTOR_DB_PATH", &db),
            "a symlink" => cmd
                .env("CONDUCTOR_HOME", elsewhere.path())
                .env("CONDUCTOR_DB_PATH", &link),
            "no setting" => cmd.env_remove("CONDUCTOR_HOME"),
            other => panic!("unknown way {other}"),
        };
    };
    for how in [
        "CONDUCTOR_HOME",
        "CONDUCTOR_DB_PATH",
        "a symlink",
        "no setting",
    ] {
        let mut cmd = conductor_cmd(home.path());
        named(&mut cmd, how);
        cmd.args(["repo", "list"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("refusing to migrate"))
            .stderr(predicate::str::contains("Nothing was changed"))
            .stderr(predicate::str::contains(
                "env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME=",
            ));
        assert_eq!(versions(), before, "{how}: the database changed");
    }

    let mut cmd = conductor_cmd(home.path());
    named(&mut cmd, "no setting");
    cmd.env("CONDUCTOR_ALLOW_DEV_MIGRATION", "1")
        .args(["repo", "list"])
        .assert()
        .success();
    assert_ne!(
        versions(),
        before,
        "the override must let the migration run"
    );
}

/// `conductor plan` (#4581): the text, the warnings on stderr and `--json` of a home with a repo
/// whose data is old, one never synced, one whose last sync failed and one with a circle. It
/// never starts `gh`, and an unknown `--repo` is refused as `queue status --repo` refuses it.
#[test]
fn plan_shows_the_milestones_in_order_and_never_runs_gh() {
    use chrono::{TimeDelta, Utc};
    use conductor_core::milestones::test_support::{
        set_github, store_failed, store_synced, SeedBlocker, SeedMilestone, SeedTicket,
    };
    use conductor_core::milestones::MilestoneIssueState as S;
    use conductor_core::queue::test_setters;
    use conductor_core::test_helpers::{insert_test_repo, open_test_db_file};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&home.path().join("conductor.db"));
    for (id, slug) in [
        ("r-app", "my-app"),
        ("r-docs", "my-docs"),
        ("r-lib", "my-lib"),
        ("r-tools", "my-tools"),
    ] {
        insert_test_repo(&conn, id, slug, &format!("/nonexistent/{slug}"));
        set_github(&conn, id, &format!("me/{slug}"));
    }
    // The binary reads the real clock, so the times are seeded at it, with a margin.
    let now = Utc::now();
    let app_at = now - TimeDelta::seconds(12 * 60 + 20);
    let lib_at = now - TimeDelta::seconds(2 * 60 + 20);
    let tools_at = now - TimeDelta::seconds(3 * 60 + 20);
    let after = |repo: &str, n: u64| format!("After: https://github.com/me/{repo}/milestone/{n}");
    let app = |n: u64, title: &str, description: Option<String>| {
        SeedMilestone::new("me/my-app", n, title, description.as_deref())
    };
    let open = |numbers: std::ops::RangeInclusive<u64>, milestone: u64| {
        numbers.map(move |n| SeedTicket::new(n, milestone, S::Open))
    };
    let mut tickets: Vec<SeedTicket> = open(40..=44, 11).collect();
    tickets.push(SeedTicket::new(45, 11, S::Done));
    tickets.push(SeedTicket::new(46, 11, S::NotPlanned));
    tickets.push(SeedTicket::new(47, 11, S::Open).umbrella());
    tickets.extend(open(60..=68, 12));
    tickets.push(
        SeedTicket::new(52, 14, S::Open).blocked_by(SeedBlocker::new("me/my-lib", 18, S::Open)),
    );
    tickets.extend(open(53..=55, 14));
    tickets.extend(open(90..=92, 9));
    store_synced(
        &conn,
        "r-app",
        "me/my-app",
        &[
            app(
                9,
                "Old ideas",
                Some("Ideas for later.\nAfter: 1.5.0".to_string()),
            ),
            app(11, "1.4.1", None),
            app(12, "Keys and roles", Some(after("my-app", 11))),
            app(
                14,
                "Faster lists",
                Some(format!(
                    "{}\nAfter: https://github.com/them/other/milestone/3",
                    after("my-app", 12)
                )),
            ),
        ],
        &tickets,
        app_at,
    );
    test_setters::insert_item(&conn, "r-app", "40");
    store_synced(
        &conn,
        "r-lib",
        "me/my-lib",
        &[SeedMilestone::new("me/my-lib", 4, "Pool types", None)],
        &[
            SeedTicket::new(1, 4, S::Open),
            SeedTicket::new(2, 4, S::Open),
        ],
        lib_at,
    );
    store_failed(&conn, "r-lib", "HTTP 502", now - TimeDelta::seconds(60));
    store_synced(
        &conn,
        "r-tools",
        "me/my-tools",
        &[
            SeedMilestone::new("me/my-tools", 1, "A", Some(&after("my-tools", 2))),
            SeedMilestone::new("me/my-tools", 2, "B", Some(&after("my-tools", 1))),
        ],
        &[],
        tools_at,
    );

    // A `gh` that leaves a mark when it runs. `gh --version` is the startup check for
    // missing prerequisites, not a use of GitHub, so it leaves none.
    let bin = tempfile::tempdir().unwrap();
    let marker = bin.path().join("gh-ran");
    let gh = bin.path().join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\n[ \"$1\" = \"--version\" ] && exit 0\necho \"$@\" >> '{}'\n",
            marker.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let conductor = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("conductor").unwrap();
        common::apply_fixed_env(&mut cmd, home.path(), &[bin.path()]);
        cmd.args(args).assert()
    };

    let out = conductor(&["plan"]).success().get_output().clone();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "my-app (synced 12 minutes ago, new sync requested)\n\
         \x20 #11  1.4.1             2 of 7 closed   running\n\
         \x20 #12  Keys and roles    0 of 9 closed   waits for 1.4.1\n\
         \x20 #14  Faster lists      0 of 4 closed   waits for Keys and roles; #52 for my-lib#18\n\
         \x20 no order given:\n\
         \x20 #9   Old ideas         0 of 3 closed   ready\n\
         \n\
         my-docs (never synced, new sync requested)\n\
         \n\
         my-lib (synced 2 minutes ago, last sync failed: HTTP 502)\n\
         \x20 #4   Pool types        0 of 2 closed   ready\n\
         \n\
         my-tools (synced 3 minutes ago)\n\
         \x20 #1   A                 0 of 0 closed   ready\n\
         \x20 #2   B                 0 of 0 closed   ready\n"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "Warnings:\n\
             \x20 my-app \"Old ideas\": \"After: 1.5.0\" is not a milestone's address. Write \
             \"After: https://github.com/<owner>/<repo>/milestone/<number>\".\n\
             \x20 my-app \"Faster lists\": \"After: https://github.com/them/other/milestone/3\" \
             can't be read: them/other isn't registered here.\n\
             \x20 \"A\" (my-tools #1) and \"B\" (my-tools #2) come after each other in a circle; \
             they are listed by number.\n"
        ),
        "{stderr}"
    );

    let out = conductor(&["plan", "--json"])
        .success()
        .get_output()
        .clone();
    // The warnings are in the JSON only.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("Warnings:"), "{stderr}");
    let shown: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let url = |repo: &str, n: u64| format!("https://github.com/me/{repo}/milestone/{n}");
    let mref = |repo: &str, n: u64, title: &str| json!({"repo": repo, "number": n, "title": title});
    let ready = json!({"kind": "ready"});
    assert_eq!(
        shown,
        json!({
            "repos": [
                {
                    "repo": "my-app",
                    "synced_at": app_at.to_rfc3339(),
                    "error": null,
                    "sync_requested": true,
                    "milestones": [
                        {"number": 11, "title": "1.4.1", "url": url("my-app", 11),
                         "order_given": true, "after": [],
                         "tickets": {"closed": 2, "total": 7},
                         "state": {"kind": "running"}},
                        {"number": 12, "title": "Keys and roles", "url": url("my-app", 12),
                         "order_given": true, "after": [mref("my-app", 11, "1.4.1")],
                         "tickets": {"closed": 0, "total": 9},
                         "state": {"kind": "waits", "waits_for": [
                             {"kind": "milestone", "repo": "my-app", "number": 11,
                              "title": "1.4.1"}]}},
                        {"number": 14, "title": "Faster lists", "url": url("my-app", 14),
                         "order_given": true, "after": [mref("my-app", 12, "Keys and roles")],
                         "tickets": {"closed": 0, "total": 4},
                         "state": {"kind": "waits", "waits_for": [
                             {"kind": "milestone", "repo": "my-app", "number": 12,
                              "title": "Keys and roles"},
                             {"kind": "ticket", "ticket": 52, "blocker": "me/my-lib#18"}]}},
                        {"number": 9, "title": "Old ideas", "url": url("my-app", 9),
                         "order_given": false, "after": [],
                         "tickets": {"closed": 0, "total": 3}, "state": ready},
                    ],
                },
                {"repo": "my-docs", "synced_at": null, "error": null, "sync_requested": true,
                 "milestones": null},
                {
                    "repo": "my-lib",
                    "synced_at": lib_at.to_rfc3339(),
                    "error": "HTTP 502",
                    "sync_requested": false,
                    "milestones": [
                        {"number": 4, "title": "Pool types", "url": url("my-lib", 4),
                         "order_given": false, "after": [],
                         "tickets": {"closed": 0, "total": 2}, "state": ready},
                    ],
                },
                {
                    "repo": "my-tools",
                    "synced_at": tools_at.to_rfc3339(),
                    "error": null,
                    "sync_requested": false,
                    "milestones": [
                        {"number": 1, "title": "A", "url": url("my-tools", 1),
                         "order_given": true, "after": [],
                         "tickets": {"closed": 0, "total": 0}, "state": ready},
                        {"number": 2, "title": "B", "url": url("my-tools", 2),
                         "order_given": true, "after": [],
                         "tickets": {"closed": 0, "total": 0}, "state": ready},
                    ],
                },
            ],
            "warnings": [
                {"kind": "not_an_address", "repo": "my-app", "number": 9, "text": "1.5.0"},
                {"kind": "not_registered", "repo": "my-app", "number": 14,
                 "url": "https://github.com/them/other/milestone/3"},
                {"kind": "circle", "milestones": [mref("my-tools", 1, "A"),
                                                  mref("my-tools", 2, "B")]},
            ],
        })
    );

    // The stale repo and the one never synced were asked for a sync, the fresh ones weren't.
    let requested = conductor_core::milestones::repos_to_sync(
        &conn,
        conductor_core::milestones::SyncReason::Requested,
        Utc::now(),
    )
    .unwrap();
    assert_eq!(requested, ["r-app", "r-docs"]);
    assert!(
        !marker.exists(),
        "gh ran: {:?}",
        std::fs::read_to_string(&marker)
    );

    // An unknown repo is refused as `queue status --repo` refuses it. Both commands get the same
    // `PATH`, with the stand-in `gh`, so the startup check for missing prerequisites says the
    // same in both wherever the real `gh` is installed.
    let refused = conductor(&["plan", "--repo", "nope"])
        .code(1)
        .get_output()
        .clone();
    let queue = conductor(&["queue", "status", "--repo", "nope"])
        .code(1)
        .get_output()
        .clone();
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("repo not found: nope"), "{message}");
    assert_eq!(message, String::from_utf8_lossy(&queue.stderr));
}
