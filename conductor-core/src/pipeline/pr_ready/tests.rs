use serde_json::json;

use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";
const READY: &str = r#"{"decision":"ready","reasons":[{"rule":"always","text":"fine"}]}"#;
const REVIEWER: &str = ".conductor/agents/review-security.md";

/// An open PR with an All Clear review of its head, passing checks and no pipeline change, with
/// `changes`: the pointer of a field and its new value.
fn facts(changes: &[(&str, Value)]) -> PrFacts {
    let mut document = json!({
        "pr": {
            "number": 7, "url": "", "title": "t", "state": "open", "draft": false, "head": HEAD,
            "base": "main", "head_branch": "feat", "mergeable": "mergeable", "release_pr": false,
            "linked_issues": [],
        },
        "local_head": HEAD,
        "verify_recipe": "present",
        "verify_recipe_path": ".conductor/verify-recipe.md",
        "review": {
            "id": 55, "commit": HEAD, "overall_approved": true, "incomplete": false,
            "data": "readable", "blocking_findings": [], "approval_withheld": null,
            "covers_head": {"kind": "exact"},
        },
        "acceptance": null, "acceptance_gap": null, "sign_off": null, "gate_sign_off": null,
        "github_approval": null, "answered_by": [], "earlier_acceptances": [],
        "ended_acceptances": [],
        "checks": {"kind": "reported", "passed": ["Test"], "running": [], "failed": []},
        "pipeline_files": [],
        "base": {"kind": "contained"},
        "request": {
            "confirm": false, "ask_sign_off": false, "after_gate": false, "signed_off": false,
            "auto_rereview": true, "wait_for_checks": true, "defer_base": false,
            "after_conflict": false, "dry_run": false,
        },
        "unreadable": [],
    });
    for (pointer, value) in changes {
        *document.pointer_mut(pointer).expect("a field") = value.clone();
    }
    serde_json::from_value(document).unwrap()
}

/// The fact at `pointer` is null because of `why`.
fn unread(pointer: &'static str, why: &str) -> [(&'static str, Value); 2] {
    let fact = pointer.trim_start_matches('/').replace('/', ".");
    [
        (pointer, Value::Null),
        ("/unreadable", json!([{"fact": fact, "message": why}])),
    ]
}

fn run(stdout: &str) -> RulesRun<'_> {
    RulesRun {
        stdout,
        exit: 0,
        file: Path::new("/repo/.conductor/scripts/pr-ready-rules.py"),
        base_scripts: Some(Path::new("/base/.conductor/scripts")),
    }
}

/// The floor's points when the rules always say `ready`.
fn points(changes: &[(&str, Value)]) -> Vec<(FloorCode, String)> {
    let checked = check(&facts(changes), &run(READY));
    let refused = checked.decision.decision == DecisionKind::Refuse;
    assert_eq!(refused, !checked.floor.is_empty());
    let texts: Vec<&String> = checked.floor.iter().map(|p| &p.message).collect();
    if refused {
        let reasons: Vec<&String> = checked.decision.reasons.iter().map(|r| &r.text).collect();
        assert_eq!(reasons, texts);
        assert!(checked.decision.reasons.iter().all(|r| r.rule == "floor"));
    }
    let points = checked.floor.into_iter();
    points.map(|p| (p.code, p.message)).collect()
}

fn codes(changes: &[(&str, Value)]) -> Vec<FloorCode> {
    points(changes).into_iter().map(|(code, _)| code).collect()
}

// --- the floor ---------------------------------------------------------------------------

#[test]
fn a_ready_pr_passes_unchanged() {
    let checked = check(&facts(&[]), &run(READY));
    assert_eq!(
        serde_json::from_str::<Value>(&checked.to_json()).unwrap(),
        json!({
            "decision": {"decision": "ready", "reasons": [{"rule": "always", "text": "fine"}]},
            "floor": [],
        })
    );
}

#[test]
fn a_closed_pr_or_a_draft_is_never_ready() {
    let not_open = |text: &str| vec![(FloorCode::PrNotOpen, text.to_string())];
    for state in ["closed", "merged"] {
        assert_eq!(
            points(&[("/pr/state", json!(state))]),
            not_open("PR #7 is not open")
        );
    }
    assert_eq!(
        points(&[("/pr/draft", json!(true))]),
        not_open("PR #7 is a draft")
    );
}

#[test]
fn a_head_that_is_not_pushed_is_never_ready() {
    let text = "local branch (2222222) is not the PR head (1111111); pull or push first";
    assert_eq!(
        points(&[("/local_head", json!(OTHER))]),
        [(FloorCode::HeadNotPushed, text.to_string())]
    );
}

#[test]
fn a_head_without_a_trusted_review_is_never_ready() {
    assert_eq!(
        points(&[("/review", json!(null))]),
        [(
            FloorCode::HeadNotReviewed,
            "no conductor review by a trusted author on PR #7".to_string()
        )]
    );
    for covers in [
        json!({"kind": "new_commits", "count": 1, "pipeline_files": []}),
        json!({"kind": "hand_changed_base_merges", "files": ["a"], "pipeline_files": []}),
        json!({"kind": "not_an_ancestor"}),
    ] {
        let changes = [
            ("/review/commit", json!(OTHER)),
            ("/review/covers_head", covers),
        ];
        let text = "last conductor review (2222222) doesn't cover head 1111111";
        assert_eq!(
            points(&changes),
            [(FloorCode::HeadNotReviewed, text.to_string())]
        );
    }
    let plain = json!({"kind": "plain_base_merges"});
    assert_eq!(codes(&[("/review/covers_head", plain)]), []);
}

#[test]
fn a_persons_recorded_answer_for_the_head_stands_in_for_the_review() {
    let new = json!({"kind": "new_commits", "count": 1, "pipeline_files": []});
    let answer = |covers: &Value| json!({"by": "devin", "at": "", "commit": HEAD, "covers_head": covers, "run_id": "r"});
    for field in ["/acceptance", "/sign_off", "/gate_sign_off"] {
        let with = |covers: Value| {
            codes(&[
                ("/review/covers_head", new.clone()),
                (field, answer(&covers)),
            ])
        };
        assert_eq!(with(json!({"kind": "exact"})), [], "{field}");
        assert_eq!(with(new.clone()), [FloorCode::HeadNotReviewed], "{field}");
        assert_eq!(with(json!(null)), [FloorCode::HeadNotReviewed], "{field}");
    }
}

#[test]
fn a_failed_required_check_is_never_ready() {
    // Not even one that is worth a rerun.
    for judged in [json!(null), json!(false), json!(true)] {
        let checks = json!({
            "kind": "reported", "passed": [], "running": [],
            "failed": [
                {"name": "Clippy", "infrastructure_error": judged},
                {"name": "Test", "infrastructure_error": judged},
            ],
        });
        assert_eq!(
            points(&[("/checks", checks)]),
            [(
                FloorCode::RequiredCheckFailed,
                "required check failing: Clippy, Test".to_string()
            )]
        );
    }
}

#[test]
fn a_change_of_the_review_pipeline_nobody_approved_is_never_ready() {
    let refused = [FloorCode::PipelineChangeNotApproved];
    let files = ("/pipeline_files", json!([REVIEWER]));
    let found = points(std::slice::from_ref(&files));
    let text = format!(
        "review pipeline changed ({REVIEWER}); a person must approve, or re-run with confirm=true"
    );
    assert_eq!(found, [(refused[0], text)]);
    for withheld in ["pipeline_changed", "unchecked"] {
        let review = ("/review/approval_withheld", json!(withheld));
        assert_eq!(codes(&[review]), refused);
    }

    let signed = |covers: Value| json!({"by": "devin", "at": "", "commit": OTHER, "covers_head": covers, "run_id": "r"});
    let by_hand = |pipeline: Value| json!({"kind": "hand_changed_base_merges", "files": ["a"], "pipeline_files": pipeline});
    let mut approvals = vec![
        ("/github_approval", json!({"by": null})),
        ("/request/signed_off", json!(true)),
    ];
    for field in ["/sign_off", "/gate_sign_off"] {
        approvals.push((field, signed(json!({"kind": "exact"}))));
        approvals.push((field, signed(json!({"kind": "plain_base_merges"}))));
        approvals.push((field, signed(by_hand(json!([])))));
        for covers in [
            by_hand(json!([REVIEWER])),
            json!({"kind": "new_commits", "count": 1, "pipeline_files": []}),
            json!({"kind": "not_an_ancestor"}),
            json!(null),
        ] {
            let changes = [files.clone(), (field, signed(covers))];
            assert_eq!(codes(&changes), refused, "{changes:?}");
        }
    }
    for approval in approvals {
        let changes = [files.clone(), approval];
        assert_eq!(codes(&changes), [], "{changes:?}");
    }
}

#[test]
fn a_change_of_the_review_pipeline_passes_when_the_gate_asks_about_it() {
    let asks = json!({
        "decision": "ready", "reasons": [{"rule": "x", "text": "x"}],
        "ask": [{"kind": "pipeline_change", "files": [REVIEWER]}],
    })
    .to_string();
    let codes = |answer: &str, changes: &[(&str, Value)]| -> Vec<FloorCode> {
        let mut all = vec![("/pipeline_files", json!([REVIEWER]))];
        all.extend(changes.iter().cloned());
        let floor = check(&facts(&all), &run(answer)).floor;
        floor.into_iter().map(|p| p.code).collect()
    };
    let refused = [FloorCode::PipelineChangeNotApproved];
    for gate in ["/request/ask_sign_off", "/request/confirm"] {
        let on = (gate, json!(true));
        assert_eq!(codes(&asks, std::slice::from_ref(&on)), []);
        // The rules must ask, and the gate must be still to come.
        assert_eq!(codes(READY, std::slice::from_ref(&on)), refused);
        let after = ("/request/after_gate", json!(true));
        assert_eq!(codes(&asks, &[on, after]), refused);
    }
    assert_eq!(codes(&asks, &[]), refused);
}

#[test]
fn a_fact_the_floor_needs_that_cannot_be_read_is_never_ready() {
    for pointer in [
        "/pr",
        "/local_head",
        "/review",
        "/review/covers_head",
        "/checks",
        "/pipeline_files",
    ] {
        let fact = pointer.trim_start_matches('/').replace('/', ".");
        assert_eq!(
            points(&unread(pointer, "HTTP 502")),
            [(
                FloorCode::FactUnreadable,
                format!("could not read {fact}: HTTP 502")
            )]
        );
    }
    // The floor doesn't need these.
    for pointer in ["/acceptance", "/sign_off", "/base", "/verify_recipe"] {
        assert_eq!(codes(&unread(pointer, "HTTP 502")), [], "{pointer}");
    }
}

#[test]
fn every_point_that_holds_is_named() {
    let changes = [
        ("/pr/draft", json!(true)),
        ("/local_head", json!(OTHER)),
        ("/review", json!(null)),
        ("/checks", json!(null)),
        ("/pipeline_files", json!([REVIEWER])),
    ];
    assert_eq!(
        codes(&changes),
        [
            FloorCode::PrNotOpen,
            FloorCode::HeadNotPushed,
            FloorCode::HeadNotReviewed,
            FloorCode::FactUnreadable,
            FloorCode::PipelineChangeNotApproved,
        ]
    );
}

#[test]
fn any_other_decision_passes_unchanged() {
    let draft = facts(&[("/pr/draft", json!(true))]);
    for decision in [
        json!({"decision": "refuse", "reasons": [{"rule": "a", "text": "b"}]}),
        json!({
            "decision": "wait_for_checks", "reasons": [{"rule": "a", "text": "b"}],
            "ask": [{"kind": "removed_test", "earlier": null, "finding": {
                "reviewer": "Test Coverage", "file": "a.rs", "line": null, "severity": "warning",
                "message": "m"}}],
        }),
        json!({
            "decision": "review_again", "reasons": [{"rule": "a", "text": "b"}],
            "review": {"kind": "incremental", "since": OTHER},
        }),
        json!({"decision": "refuse", "reasons": [{"rule": "a", "text": "b"}], "fix_round": true}),
        json!({
            "decision": "bring_in_base", "reasons": [{"rule": "a", "text": "b"}, {"rule": "c", "text": "d"}],
            "review": {"kind": "full"},
        }),
    ] {
        let checked = check(&draft, &run(&decision.to_string()));
        assert_eq!(checked.floor, []);
        assert_eq!(serde_json::to_value(&checked.decision).unwrap(), decision);
    }
    // null is the same as a field that is left out.
    let covered =
        r#"{"decision":"bring_in_base","reasons":[{"rule":"a","text":"b"}],"review":null}"#;
    assert_eq!(check(&draft, &run(covered)).floor, []);
    // fix_round false is the same as a field that is left out, and only true or false is one.
    let no_round = r#"{"decision":"refuse","reasons":[{"rule":"a","text":"b"}],"fix_round":false}"#;
    let checked = check(&draft, &run(no_round));
    assert_eq!(checked.floor, []);
    assert!(!checked.decision.fix_round);
    let wrong = r#"{"decision":"refuse","reasons":[{"rule":"a","text":"b"}],"fix_round":"yes"}"#;
    assert!(check(&draft, &run(wrong)).floor[0]
        .message
        .contains("`fix_round` must be true or false"));
}

// --- the rules' answer -------------------------------------------------------------------

/// The one point that rules with this answer get.
fn refusal(rules: &RulesRun) -> (FloorCode, String) {
    let checked = check(&facts(&[]), rules);
    assert_eq!(checked.decision.decision, DecisionKind::Refuse);
    assert_eq!(checked.decision.reasons[0].text, checked.floor[0].message);
    let [point] = &checked.floor[..] else {
        panic!("{:?}", checked.floor);
    };
    (point.code, point.message.clone())
}

#[test]
fn rules_that_crash_refuse_and_are_named_with_their_layer() {
    let mut rules = run("");
    rules.exit = 1;
    let text = "pr-ready-rules.py (repo) exited 1 and gave no decision";
    assert_eq!(refusal(&rules), (FloorCode::RulesFailed, text.to_string()));
    // A decision printed before the crash doesn't count.
    rules.stdout = READY;
    assert_eq!(refusal(&rules), (FloorCode::RulesFailed, text.to_string()));

    rules.file = Path::new("/base/.conductor/scripts/pr-ready-rules.py");
    let text = "pr-ready-rules.py (base) exited 1 and gave no decision";
    assert_eq!(refusal(&rules).1, text);
    rules.base_scripts = None;
    assert!(refusal(&rules).1.contains("(repo)"));
}

#[test]
fn rules_that_print_nothing_refuse() {
    for nothing in ["", " \n"] {
        let text = "pr-ready-rules.py (repo) printed nothing and gave no decision";
        assert_eq!(
            refusal(&run(nothing)),
            (FloorCode::RulesFailed, text.to_string())
        );
    }
}

#[test]
fn an_answer_that_is_no_decision_refuses_and_names_the_field() {
    let finding = json!({"reviewer": "r", "file": "f", "line": 1, "severity": "s", "message": "m"});
    let whole = json!({
        "decision": "review_again",
        "reasons": [{"rule": "a", "text": "b"}],
        "ask": [
            {"kind": "pipeline_change", "files": ["f"]},
            {"kind": "removed_test", "finding": finding, "earlier": {
                "commit": OTHER, "accepted_by": "devin", "accepted_at": "", "file_changed": null}},
            {"kind": "accepted_finding", "finding": finding, "earlier": {
                "commit": OTHER, "accepted_by": "devin", "accepted_at": "",
                "changed_files": ["f"], "diff": ""}},
        ],
        "review": {"kind": "incremental", "since": OTHER},
    });
    assert_eq!(check(&facts(&[]), &run(&whole.to_string())).floor, []);
    for (pointer, value, field) in [
        ("/decision", json!("merge"), "`decision` must be one of"),
        ("/decision", json!(null), "`decision` must be one of"),
        ("/reasons", json!("b"), "`reasons` must be a list"),
        (
            "/reasons",
            json!([]),
            "`reasons` must be a list with at least one",
        ),
        ("/reasons/0", json!("b"), "`reasons[0]` must be an object"),
        (
            "/reasons/0",
            json!({"text": "b"}),
            "`reasons[0].rule` is missing",
        ),
        (
            "/reasons/0/rule",
            json!(1),
            "`reasons[0].rule` must be a string",
        ),
        (
            "/reasons/0/text",
            json!(" "),
            "`reasons[0].text` must be a string",
        ),
        ("/ask", json!({}), "`ask` must be a list"),
        ("/ask/0/kind", json!("x"), "`ask[0].kind` must be one of"),
        (
            "/ask/0/files",
            json!([1]),
            "`ask[0].files[0]` must be a string",
        ),
        (
            "/ask/1/finding/line",
            json!("1"),
            "`ask[1].finding.line` must be a whole number or null",
        ),
        (
            "/ask/1/finding/file",
            json!(""),
            "`ask[1].finding.file` must be a string",
        ),
        (
            "/ask/1/earlier/file_changed",
            json!("true"),
            "`ask[1].earlier.file_changed` must be",
        ),
        (
            "/ask/2/earlier",
            json!(null),
            "`ask[2].earlier` must be an object",
        ),
        (
            "/ask/2/earlier/changed_files",
            json!([]),
            "`ask[2].earlier.changed_files` must be a list with at least one",
        ),
        (
            "/ask/2/earlier/diff",
            json!(1),
            "`ask[2].earlier.diff` must be a string",
        ),
        (
            "/review",
            json!(null),
            "`review` is missing, which `review_again` needs",
        ),
        (
            "/review/kind",
            json!("quick"),
            "`review.kind` must be one of",
        ),
        (
            "/review/since",
            json!("2222222"),
            "`review.since` must be a commit",
        ),
        (
            "/review/since",
            json!(null),
            "`review.since` must be a commit",
        ),
        (
            "/review/kind",
            json!("full"),
            "`review.since` must be left out or null",
        ),
        (
            "/ask/1/finding/line",
            json!(-1),
            "`ask[1].finding.line` must be a whole number or null",
        ),
    ] {
        let mut answer = whole.clone();
        *answer.pointer_mut(pointer).unwrap() = value;
        let (code, message) = refusal(&run(&answer.to_string()));
        assert_eq!(code, FloorCode::DecisionInvalid);
        let start = format!("pr-ready-rules.py (repo) printed no valid decision: {field}");
        assert!(message.starts_with(&start), "{message}");
    }
    let mut extra = whole.clone();
    extra["reasons"][0]["because"] = json!("c");
    let (_, message) = refusal(&run(&extra.to_string()));
    assert!(
        message.contains("`reasons[0].because` is no field"),
        "{message}"
    );
}

#[test]
fn an_answer_that_is_not_one_json_object_refuses() {
    for (answer, why) in [
        ("ready", "it is not JSON"),
        (&READY[..20], "it is not JSON"),
        (format!("{READY}{READY}").as_str(), "it is not JSON"),
        ("[]", "the answer must be an object"),
    ] {
        let (code, message) = refusal(&run(answer));
        assert_eq!(code, FloorCode::DecisionInvalid);
        assert!(message.contains(why), "{message}");
    }
}

/// A name in the messages is the one that is read.
#[test]
fn every_kind_has_the_name_that_the_types_have() {
    for kind in DecisionKind::ALL {
        assert_eq!(serde_json::to_value(kind).unwrap(), kind.name());
    }
    for (review, name) in [
        (NextReview::Full, "full"),
        (
            NextReview::Incremental {
                since: OTHER.into(),
            },
            "incremental",
        ),
        (
            NextReview::Resolution {
                since: OTHER.into(),
            },
            "resolution",
        ),
    ] {
        assert_eq!(serde_json::to_value(&review).unwrap()["kind"], name);
        assert!(NextReview::KINDS.contains(&name));
    }
}
