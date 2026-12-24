//! Extraction per language, rename pairing, flip words and negation, moves, and the PR body
//! section (#3986). The git side is covered by `.conductor/tests/test-detect-removed-tests.sh`.

use super::*;

fn names(path: &str, content: &str) -> Vec<String> {
    extract_tests(path, content, &[])
        .into_iter()
        .map(|(n, _)| n)
        .collect()
}

fn modified(path: &str, old: &str, new: &str) -> FileChange {
    FileChange {
        old_path: Some(path.to_string()),
        new_path: Some(path.to_string()),
        old: Some(old.to_string()),
        new: Some(new.to_string()),
    }
}

fn pattern(paths: &[&str], re: &str) -> CompiledPattern {
    compile_patterns(&[TestPattern {
        paths: paths.iter().map(|s| s.to_string()).collect(),
        pattern: re.to_string(),
    }])
    .unwrap()
    .remove(0)
}

// --- extraction --------------------------------------------------------------------------

#[test]
fn rust_test_attributes_are_recognised() {
    let src = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn plain() {}

    #[tokio::test(flavor = "multi_thread")]
    async fn with_tokio() {}

    #[sqlx::test]
    pub async fn with_sqlx() {}

    #[rstest]
    #[case(1)]
    fn with_rstest(#[case] n: u8) {}

    #[test_case(1, 2
        ; "multi line")]
    fn with_test_case(a: u8, b: u8) {}

    #[wasm_bindgen_test]
    fn with_wasm() {}

    #[test]
    #[should_panic]
    // a comment
    /// a doc comment
    fn under_other_attributes() {}

    #[test] fn on_one_line() {}

    fn helper() {}

    #[derive(Debug)]
    struct NotATest;

    fn test_prefix_outside_tests_dir() {}
}
"#;
    assert_eq!(
        names("src/lib.rs", src),
        vec![
            "plain",
            "with_tokio",
            "with_sqlx",
            "with_rstest",
            "with_test_case",
            "with_wasm",
            "under_other_attributes",
            "on_one_line",
        ]
    );
}

#[test]
fn rust_files_under_tests_count_test_prefixed_functions_but_not_helpers() {
    let src = "fn test_free_standing() {}\nfn setup_helper() {}\n#[test]\nfn attributed() {}\n";
    assert_eq!(
        names("crate/tests/it.rs", src),
        vec!["test_free_standing", "attributed"]
    );
    assert_eq!(names("crate/src/it.rs", src), vec!["attributed"]);
}

#[test]
fn swift_xctest_and_swift_testing_functions_are_recognised() {
    let src = r#"
final class TokenTests: XCTestCase {
    func testAcceptsValidToken() throws {}
    func testing() {}
    func helper() {}
    // func testCommentedOut() {}
}

@Test func parsesEmptyInput() {}

@Test("a display name", .tags(.fast))
func handlesLongInput() async throws {}
"#;
    assert_eq!(
        names("Tests/TokenTests.swift", src),
        vec![
            "testAcceptsValidToken",
            "parsesEmptyInput",
            "handlesLongInput"
        ]
    );
}

#[test]
fn js_it_and_test_calls_with_literal_names_are_recognised() {
    let src = r#"
describe('auth', () => {
  it('allows access for admins', () => {});
  test("rejects a bad token", async () => {});
  it.only(`handles retries`, () => {});
  test.skip('is skipped', () => {});
  it(`interpolated ${x}`, () => {});
  // it('commented out', () => {});
  submit('not a test', () => {});
});
"#;
    assert_eq!(
        names("src/auth.test.ts", src),
        vec![
            "allows access for admins",
            "rejects a bad token",
            "handles retries",
            "is skipped",
        ]
    );
}

#[test]
fn configured_patterns_add_to_the_built_ins_in_matching_files_only() {
    let kt = pattern(&["**/*.kt"], r"^\s*@Test\s+fun\s+(\w+)");
    let src = "  @Test fun returnsOk() {}\n  fun helper() {}\n";
    let found = extract_tests("app/src/FooTest.kt", src, std::slice::from_ref(&kt));
    assert_eq!(found, vec![("returnsOk".to_string(), 1)]);
    assert!(extract_tests("app/src/Foo.java", src, std::slice::from_ref(&kt)).is_empty());
    assert!(is_candidate(
        "app/src/FooTest.kt",
        std::slice::from_ref(&kt)
    ));
    assert!(!is_candidate("app/src/Foo.java", std::slice::from_ref(&kt)));
    // A pattern matching what a built-in finds doesn't count it twice.
    let rs = pattern(&["**/*.rs"], r"fn\s+(\w+)");
    let found = extract_tests("src/a.rs", "#[test]\nfn one() {}\n", &[rs]);
    assert_eq!(found, vec![("one".to_string(), 2)]);
}

// --- similarity and flips ----------------------------------------------------------------

#[test]
fn stems_compare_word_forms_equal() {
    for (a, b) in [
        ("refuses", "refuse"),
        ("refused", "refusing"),
        ("stopped", "stopping"),
        ("denies", "deny"),
        ("passes", "pass"),
        ("runs", "run"),
    ] {
        assert_eq!(stem(a), stem(b), "{a} vs {b}");
    }
}

#[test]
fn runkon_274s_renames_pair_and_read_as_flipped() {
    let pairs = [
        (
            "resume_re_runs_the_stopping_script_step",
            "resume_refuses_a_run_a_script_step_stopped",
        ),
        (
            "resume_re_runs_a_call_workflow_step_whose_child_stopped",
            "resume_refuses_a_run_whose_call_workflow_child_stopped",
        ),
    ];
    for (old, new) in pairs {
        assert!(similarity(old, new) >= RENAME_THRESHOLD, "{old} → {new}");
        assert!(is_flip(old, new), "{old} → {new}");
    }
    // The crossed pairs score lower than the real ones.
    assert!(similarity(pairs[0].0, pairs[1].1) < similarity(pairs[0].0, pairs[0].1));
    assert!(similarity(pairs[1].0, pairs[0].1) < similarity(pairs[1].0, pairs[1].1));

    let old = "#[test]\nfn resume_re_runs_the_stopping_script_step() {}\n\n#[test]\nfn resume_re_runs_a_call_workflow_step_whose_child_stopped() {}\n";
    let new = "#[test]\nfn resume_refuses_a_run_whose_call_workflow_child_stopped() {}\n\n#[test]\nfn resume_refuses_a_run_a_script_step_stopped() {}\n";
    let r = classify(
        &[modified("runkon-flow/src/engine/tests.rs", old, new)],
        &[],
    );
    assert!(r.removed.is_empty() && r.renamed.is_empty() && r.moved.is_empty());
    assert_eq!(
        r.flipped,
        vec![
            ChangedTest {
                file: "runkon-flow/src/engine/tests.rs".into(),
                old_name: "resume_re_runs_the_stopping_script_step".into(),
                new_name: "resume_refuses_a_run_a_script_step_stopped".into(),
                line: 5,
            },
            ChangedTest {
                file: "runkon-flow/src/engine/tests.rs".into(),
                old_name: "resume_re_runs_a_call_workflow_step_whose_child_stopped".into(),
                new_name: "resume_refuses_a_run_whose_call_workflow_child_stopped".into(),
                line: 2,
            },
        ]
    );
}

#[test]
fn opposite_words_and_one_sided_negation_flip_and_others_do_not() {
    assert!(is_flip("testAcceptsValidToken", "testRejectsValidToken"));
    assert!(is_flip(
        "allows access for admins",
        "denies access for admins"
    ));
    assert!(is_flip("returns_ok_for_empty", "returns_err_for_empty"));
    assert!(is_flip("build_succeeds", "build_fails"));
    assert!(is_flip("shows_the_banner", "does_not_show_the_banner"));
    assert!(is_flip("retries on timeout", "never retries on timeout"));
    assert!(is_flip("it doesn't retry", "it retries"));
    // A rename that keeps the expectation.
    assert!(!is_flip(
        "parses_empty_input",
        "parses_an_empty_input_string"
    ));
    // Both sides negated, or the same word on both sides.
    assert!(!is_flip("does_not_retry_twice", "never_retries_twice"));
    assert!(!is_flip("rejects_bad_token", "rejects_a_bad_token"));
}

// --- classification ----------------------------------------------------------------------

#[test]
fn a_body_only_edit_and_an_added_test_report_nothing() {
    let old = "#[test]\nfn keeps_order() {\n    assert!(true);\n}\n";
    let new =
        "#[test]\nfn keeps_order() {\n    assert_eq!(1, 1);\n}\n\n#[test]\nfn handles_empty() {}\n";
    let r = classify(&[modified("src/a.rs", old, new)], &[]);
    assert!(r.is_empty(), "{r:?}");
    assert_eq!(r.section(), "");
}

#[test]
fn a_removed_test_and_a_pure_rename() {
    let old = "#[test]\nfn parses_empty_input() {}\n#[test]\nfn rejects_unknown_flag() {}\n";
    let new = "#[test]\nfn parses_an_empty_input_string() {}\n";
    let r = classify(&[modified("src/cli.rs", old, new)], &[]);
    assert_eq!(
        r.removed,
        vec![RemovedTest {
            file: "src/cli.rs".into(),
            name: "rejects_unknown_flag".into(),
            line: 4,
        }]
    );
    assert_eq!(r.renamed.len(), 1);
    assert_eq!(r.renamed[0].old_name, "parses_empty_input");
    assert_eq!(r.renamed[0].new_name, "parses_an_empty_input_string");
    assert!(r.flipped.is_empty());
    assert_eq!(r.needs_decision(), 1);
}

#[test]
fn a_dissimilar_rename_reads_as_removed() {
    let old = "#[test]\nfn caches_the_token() {}\n";
    let new = "#[test]\nfn refresh_happens_hourly() {}\n";
    let r = classify(&[modified("src/t.rs", old, new)], &[]);
    assert_eq!(r.removed.len(), 1);
    assert!(r.renamed.is_empty() && r.flipped.is_empty());
}

#[test]
fn a_test_moved_to_another_file_is_moved() {
    let a_old = "#[tokio::test]\nasync fn serves_health() {}\n#[test]\nfn stays() {}\n";
    let a_new = "#[test]\nfn stays() {}\n";
    let b_new = "#[tokio::test]\nasync fn serves_health() {}\n";
    let r = classify(
        &[
            modified("src/a.rs", a_old, a_new),
            FileChange {
                old_path: None,
                new_path: Some("src/b.rs".into()),
                old: None,
                new: Some(b_new.into()),
            },
        ],
        &[],
    );
    assert_eq!(
        r.moved,
        vec![MovedTest {
            from_file: "src/a.rs".into(),
            to_file: "src/b.rs".into(),
            name: "serves_health".into(),
        }]
    );
    assert_eq!(r.needs_decision(), 0);
}

#[test]
fn a_deleted_file_lists_its_tests_and_a_deleted_helper_nothing() {
    let r = classify(
        &[
            FileChange {
                old_path: Some("crate/tests/common/mod.rs".into()),
                new_path: None,
                old: Some("pub fn setup() {}\npub fn conductor_cmd() {}\n".into()),
                new: None,
            },
            FileChange {
                old_path: Some("Tests/OldTests.swift".into()),
                new_path: None,
                old: Some("func testLoads() {}\n".into()),
                new: None,
            },
        ],
        &[],
    );
    assert_eq!(
        r.removed,
        vec![RemovedTest {
            file: "Tests/OldTests.swift".into(),
            name: "testLoads".into(),
            line: 1,
        }]
    );
}

#[test]
fn a_renamed_file_is_compared_with_its_old_path() {
    let src = "it('allows access', () => {});\n";
    let r = classify(
        &[FileChange {
            old_path: Some("src/old.test.ts".into()),
            new_path: Some("src/new.test.ts".into()),
            old: Some(src.into()),
            new: Some(src.into()),
        }],
        &[],
    );
    assert!(r.is_empty(), "{r:?}");
}

#[test]
fn duplicate_js_names_compare_as_a_multiset() {
    let old = "it('works', () => {});\nit('works', () => {});\n";
    let new = "it('works', () => {});\n";
    let r = classify(&[modified("a.test.js", old, new)], &[]);
    assert_eq!(r.removed.len(), 1);
    assert_eq!(r.removed[0].line, 2);
}

#[test]
fn the_section_lists_every_kind() {
    let r = RemovedTestsReport {
        removed: vec![RemovedTest {
            file: "a.rs".into(),
            name: "gone".into(),
            line: 3,
        }],
        flipped: vec![ChangedTest {
            file: "b.ts".into(),
            old_name: "allows `x`".into(),
            new_name: "denies x".into(),
            line: 1,
        }],
        renamed: vec![ChangedTest {
            file: "c.rs".into(),
            old_name: "old_name".into(),
            new_name: "new_name".into(),
            line: 2,
        }],
        moved: vec![MovedTest {
            from_file: "d.rs".into(),
            to_file: "e.rs".into(),
            name: "m".into(),
        }],
        config_error: String::new(),
    };
    let s = r.section();
    assert!(s.starts_with("## Removed or changed tests\n\n"), "{s}");
    assert!(s.contains("needs a cited decision"), "{s}");
    assert!(
        s.ends_with(
            "\n\n- Flipped: `b.ts`: `` allows `x` `` → `denies x`\n\
             - Removed: `a.rs`: `gone`\n\
             - Renamed: `c.rs`: `old_name` → `new_name`\n\
             - Moved: `m` from `d.rs` to `e.rs`"
        ),
        "{s}"
    );

    let only_renamed = RemovedTestsReport {
        renamed: r.renamed.clone(),
        ..RemovedTestsReport::default()
    };
    assert!(only_renamed.section().contains("don't block"));
    assert!(!only_renamed.section().contains("needs a cited decision"));
}

#[test]
fn the_section_names_who_accepted_a_test_and_at_which_commit() {
    use crate::pipeline::accepted_tests::{AcceptedTest, AcceptedVia};

    let r = RemovedTestsReport {
        removed: vec![
            RemovedTest {
                file: "a.rs".into(),
                name: "gone".into(),
                line: 3,
            },
            RemovedTest {
                file: "a.rs".into(),
                name: "also_gone".into(),
                line: 6,
            },
        ],
        flipped: vec![ChangedTest {
            file: "b.ts".into(),
            old_name: "allows x".into(),
            new_name: "denies x".into(),
            line: 1,
        }],
        ..RemovedTestsReport::default()
    };
    let removed = HeldAcceptance {
        test: AcceptedTest {
            file: "a.rs".into(),
            name: "gone".into(),
            kind: TestChange::Removed,
            new_name: None,
            count: 1,
            accepted_by: "devin".into(),
            accepted_at: "2026-01-02T01:00:00Z".into(),
            via: AcceptedVia::ReviewStop,
            commit: "c594595aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            url: None,
        },
        lines: vec![3],
    };
    let mut flipped = removed.clone();
    flipped.test.file = "b.ts".into();
    flipped.test.name = "allows x".into();
    flipped.test.kind = TestChange::Flipped;
    flipped.test.new_name = Some("denies x".into());
    flipped.test.via = AcceptedVia::Reply;
    flipped.test.url = Some("https://github.com/o/r/pull/7#issuecomment-1".into());

    let s = r.section_with(&[removed, flipped.clone()]);
    assert!(
        s.contains("A test that a person accepted needs no other decision"),
        "{s}"
    );
    assert!(
        s.ends_with(
            "\n\n- Flipped: `b.ts`: `allows x` → `denies x` (accepted by `devin` at `c594595`, \
             [reply](https://github.com/o/r/pull/7#issuecomment-1))\n\
             - Removed: `a.rs`: `gone` (accepted by `devin` at `c594595`, review stop)\n\
             - Removed: `a.rs`: `also_gone`"
        ),
        "{s}"
    );

    // The same test flipped to another name isn't the accepted one, and a URL that could break
    // out of the link is left out.
    let mut other = flipped.clone();
    other.test.new_name = Some("refuses x".into());
    assert!(!r.section_with(&[other]).contains("(accepted by"));
    flipped.test.url = Some("https://x.example/a) [b](https://y.example".into());
    assert!(r.section_with(&[flipped]).contains("`c594595`, reply)"));
}

#[test]
fn name_status_output_is_parsed() {
    let out = "M\0src/a.rs\0R087\0old.rs\0new.rs\0D\0gone.rs\0A\0added.rs\0C100\0x.rs\0y.rs\0";
    let s = |v: &str| Some(v.to_string());
    let want: Vec<(char, Option<String>, Option<String>)> = vec![
        ('M', s("src/a.rs"), s("src/a.rs")),
        ('R', s("old.rs"), s("new.rs")),
        ('D', s("gone.rs"), None),
        ('A', None, s("added.rs")),
        ('C', None, s("y.rs")),
    ];
    assert_eq!(parse_name_status(out), want);
}
