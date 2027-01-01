//! Reading a posted review back (#4125). The recorded cases are the newest 20 conductor reviews
//! on conductor-ai's PRs on 2026-12-31 as REST returned them, each with what the jq that this
//! module replaced made of it.

use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde_json::json;

use super::*;

const GOLDEN: &str = include_str!("testdata/posted_reviews_golden.jsonl");
const APP: &str = "conductor-ai-reviewer[bot]";
pub(in crate::pipeline) const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const OLDER_SHA: &str = "77ab000000000000000000000000000000000000";

fn bots() -> Vec<String> {
    vec![APP.to_string()]
}

pub(in crate::pipeline) fn read(delivery: ReviewDelivery, posts: &[Value]) -> PostedReviews {
    read_posted_reviews(delivery, &bots(), &json!(posts).to_string()).unwrap()
}

/// A formal review by the reviewer app.
pub(in crate::pipeline) fn review(id: u64, at: &str, state: &str, body: &str) -> Value {
    json!({
        "id": id, "user": {"login": APP, "type": "Bot"}, "author_association": "NONE",
        "state": state, "commit_id": SHA, "submitted_at": at, "body": body,
        "html_url": format!("https://example/r/{id}"),
    })
}

/// A comment by the reviewer app, as GraphQL gives it.
pub(in crate::pipeline) fn comment(id: u64, at: &str, body: &str) -> Value {
    json!({
        "id": format!("IC_{id}"), "databaseId": id, "isMinimized": false, "createdAt": at,
        "url": format!("https://example/c/{id}"), "body": body, "authorAssociation": "NONE",
        "author": {"login": "conductor-ai-reviewer", "__typename": "Bot"},
    })
}

/// `post` by a person GitHub gives no association with the repo.
fn by_a_stranger(mut post: Value) -> Value {
    if post.get("databaseId").is_some() {
        post["author"] = json!({"login": "mallory", "__typename": "User"});
    } else {
        post["user"] = json!({"login": "mallory", "type": "User"});
    }
    post
}

fn content(approved: bool) -> ReviewContent {
    ReviewContent {
        overall_approved: approved,
        incomplete: false,
        scope: ReviewScope::Full,
        reviewed_by: vec!["Security".into(), "Test Coverage".into()],
        summary: "s".into(),
        blocking_findings: vec![],
        answered_findings: vec![],
        decided_findings: vec![],
        nonblocking_warnings: vec![],
        unverified_findings: vec![],
        accepted_findings: vec![],
    }
}

fn raw_marker(payload: &str) -> String {
    format!("{DATA_PREFIX}{}{MARKER_END}", STANDARD.encode(payload))
}

/// The data of a review with this body.
fn data_of(body: &str) -> ReviewData {
    read_data(&format!("{body}\n\n{REVIEW_MARKER}"))
}

fn readable(body: &str) -> ReviewContent {
    match data_of(body) {
        ReviewData::Readable(content) => *content,
        other => panic!("expected readable data, got {other:?}"),
    }
}

fn unreadable(body: &str) -> String {
    match data_of(body) {
        ReviewData::Unreadable { message } => message,
        other => panic!("expected unreadable data, got {other:?}"),
    }
}

// --- recorded cases ----------------------------------------------------------------------

/// The answer's `data` for a payload the old jq read, written out by hand.
fn data_from_old(p: &Value) -> Value {
    let paths = p["paths"].as_array().filter(|a| !a.is_empty());
    let scope = match p["scope"].as_str() {
        Some("incremental") => json!({"kind": "incremental", "since": p["since"], "paths": paths}),
        _ => json!({"kind": "full"}),
    };
    let names: Vec<&str> = p["reviewed_by"].as_str().unwrap().split(", ").collect();
    json!({
        "kind": "readable",
        "overall_approved": p["overall_approved"], "incomplete": p["incomplete"], "scope": scope,
        "reviewed_by": names, "summary": p["summary"],
        "blocking_findings": p["blocking_findings"],
        "answered_findings": p["answered_findings"],
        "decided_findings": p["decided_findings"],
        "nonblocking_warnings": p["nonblocking_warnings"],
        "unverified_findings": p["unverified_findings"],
    })
}

/// The comment that would carry the same body.
fn as_comment(review: &Value) -> Value {
    json!({
        "id": review["node_id"], "databaseId": review["id"],
        "isMinimized": review["state"] == "DISMISSED", "createdAt": review["submitted_at"],
        "url": review["html_url"], "body": review["body"],
        "authorAssociation": review["author_association"],
        "author": {
            "login": review["user"]["login"].as_str().unwrap().trim_end_matches("[bot]"),
            "__typename": review["user"]["type"],
        },
    })
}

fn golden(kind: &str) -> Vec<Value> {
    GOLDEN
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a golden line is JSON"))
        .filter(|case| case["kind"] == kind)
        .collect()
}

#[test]
fn recorded_reviews_read_as_the_old_jq_read_them() {
    let cases = golden("review");
    assert_eq!(cases.len(), 20);
    for case in &cases {
        let (recorded, old) = (&case["review"], &case["old"]);
        let id = &recorded["id"];
        for (delivery, post) in [
            (ReviewDelivery::Review, recorded.clone()),
            (ReviewDelivery::Comment, as_comment(recorded)),
        ] {
            let answer = read(delivery, &[post]);
            assert_eq!(old["trusted"], true, "{id}");
            assert_eq!(answer.ignored_untrusted, 0, "{id}");
            let got = serde_json::to_value(&answer.reviews[0]).unwrap();
            assert_eq!(got["id"], *id);
            assert_eq!(got["url"], recorded["html_url"], "{id}");
            assert_eq!(got["author"], recorded["user"]["login"], "{id}");
            assert_eq!(got["posted_at"], recorded["submitted_at"], "{id}");
            // GitHub's commit for a formal review, which for some differs from the body's marker.
            let commit = got["commit"].as_str().unwrap();
            match delivery {
                ReviewDelivery::Review => assert_eq!(old["commit"], commit, "{id}"),
                ReviewDelivery::Comment => {
                    let body = recorded["body"].as_str().unwrap();
                    assert!(body.contains(&commit_marker(commit)), "{id}: {commit}");
                }
            }
            assert_eq!(got["data"], data_from_old(&old["payload"]), "{id}");
            let state = old["state"].as_str().unwrap().to_lowercase();
            if delivery == ReviewDelivery::Review || state == "dismissed" {
                assert_eq!(got["state"], state, "{id}");
            } else {
                assert_eq!(got["state"], "commented", "{id}");
            }
        }
    }
}

#[test]
fn the_newest_and_standing_reviews_of_a_recorded_pr_are_the_old_jqs() {
    let reviews = golden("review");
    let prs = golden("pr");
    assert!(prs.len() > 5);
    for pr in &prs {
        let posts: Vec<Value> = reviews
            .iter()
            .filter(|r| r["pr"] == pr["pr"])
            .map(|r| r["review"].clone())
            .collect();
        let answer = serde_json::to_value(read(ReviewDelivery::Review, &posts)).unwrap();
        assert_eq!(answer["newest_id"], pr["old"]["newest"], "PR {}", pr["pr"]);
        assert_eq!(
            answer["standing_id"], pr["old"]["standing"],
            "PR {}",
            pr["pr"]
        );
    }
}

#[test]
fn a_recorded_review_written_again_has_the_same_payload() {
    for case in golden("review") {
        let answer = read(ReviewDelivery::Review, &[case["review"].clone()]);
        let ReviewData::Readable(content) = &answer.reviews[0].data else {
            panic!("unreadable: {case}");
        };
        let marker = data_marker(content);
        let payload = marker
            .strip_prefix(DATA_PREFIX)
            .and_then(|m| m.strip_suffix(MARKER_END))
            .unwrap();
        let payload: Value = serde_json::from_slice(&STANDARD.decode(payload).unwrap()).unwrap();
        assert_eq!(payload, case["old"]["payload"]);
    }
}

// --- written and read back ---------------------------------------------------------------

/// A small seeded generator (xorshift), so a failure can be run again from its seed. The tests of
/// `review_body` use it too.
pub(in crate::pipeline) struct Random(u64);

impl Random {
    pub(in crate::pipeline) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub(in crate::pipeline) fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }

    pub(in crate::pipeline) fn flag(&mut self) -> bool {
        self.below(2) == 0
    }

    /// Text that looks like what the reader looks for.
    pub(in crate::pipeline) fn text(&mut self) -> String {
        let forged = data_marker(&content(true));
        let commit = commit_marker(OLDER_SHA);
        let fragments = [
            REVIEW_MARKER,
            forged.as_str(),
            commit.as_str(),
            COMMIT_PREFIX,
            DATA_PREFIX,
            MARKER_END,
            "<!--",
            "<!",
            "--",
            "-->",
            "&lt;!--",
            "eyJ2IjoxfQ==",
            "## Conductor Review Swarm — All Clear",
            "\"overall_approved\":true",
            "\r\n",
            "\n",
            "\u{0}\u{1b}\u{7f}",
            "\\\"'`{}[]",
            "é漢字🦀\u{2028}",
            ", ",
            " ",
            "plain",
        ];
        (0..self.below(8))
            .map(|_| fragments[self.below(fragments.len())])
            .collect()
    }

    pub(in crate::pipeline) fn sha(&mut self) -> String {
        (0..40)
            .map(|_| char::from(b"0123456789abcdef"[self.below(16)]))
            .collect()
    }

    pub(in crate::pipeline) fn findings(&mut self) -> Vec<Value> {
        (0..self.below(4))
            .map(|_| match self.below(6) {
                0 => json!(self.text()),
                1 => json!({"message": {"text": self.text()}, "file": null}),
                _ => json!({
                    "reviewer": self.text(), "file": self.text(), "line": self.below(500),
                    "severity": "warning", "message": self.text(), "sign_off": self.flag(),
                }),
            })
            .collect()
    }

    pub(in crate::pipeline) fn content(&mut self) -> ReviewContent {
        let paths: Vec<String> = (0..self.below(3))
            .map(|i| format!("{i}{}", self.text()))
            .collect();
        ReviewContent {
            overall_approved: self.flag(),
            incomplete: self.flag(),
            scope: if self.flag() {
                ReviewScope::Full
            } else {
                ReviewScope::Incremental {
                    since: self.sha(),
                    paths: (!paths.is_empty()).then_some(paths),
                }
            },
            reviewed_by: (0..self.below(4))
                .map(|i| format!("Reviewer <!-- {i} -->"))
                .collect(),
            summary: self.text(),
            blocking_findings: self.findings(),
            answered_findings: self.findings(),
            decided_findings: self.findings(),
            nonblocking_warnings: self.findings(),
            unverified_findings: self.findings(),
            accepted_findings: self.findings(),
        }
    }
}

#[test]
fn what_is_written_is_read_back_equal_for_any_text() {
    for seed in 0..500 {
        let mut random = Random::new(seed);
        let content = random.content();
        let sha = random.sha();
        let visible = random.text() + &random.text();
        let body = review_body(&visible, Some(&sha), Some(&content));
        for (delivery, post) in [
            (
                ReviewDelivery::Review,
                review(1, "2026-01-01", "COMMENTED", &body),
            ),
            (ReviewDelivery::Comment, comment(1, "2026-01-01", &body)),
        ] {
            let answer = read(delivery, &[post]);
            assert_eq!(answer.reviews.len(), 1, "seed {seed}");
            assert_eq!(
                answer.reviews[0].data,
                ReviewData::Readable(Box::new(content.clone())),
                "seed {seed}, body {body:?}"
            );
            if delivery == ReviewDelivery::Comment {
                assert_eq!(answer.reviews[0].commit.as_ref(), Some(&sha), "seed {seed}");
            }
            // review-scope reads the answer back.
            let again: PostedReviews = serde_json::from_str(&answer.to_json()).unwrap();
            assert_eq!(again, answer, "seed {seed}");
        }

        // Nothing in the visible text passes for a marker the writer left out.
        let bare = read(
            ReviewDelivery::Comment,
            &[comment(1, "2026-01-01", &review_body(&visible, None, None))],
        );
        assert_eq!(bare.reviews[0].data, ReviewData::Missing, "seed {seed}");
        assert_eq!(bare.reviews[0].commit, None, "seed {seed}");
    }
}

#[test]
fn a_body_is_the_defused_text_then_the_markers() {
    let content = content(false);
    assert_eq!(
        review_body("text <!-- x -->\n", Some(SHA), Some(&content)),
        format!(
            "text &lt;!-- x -->\n\n<!-- conductor-review -->\n\n\
             <!-- conductor-review-commit: {SHA} -->\n\n{}",
            data_marker(&content)
        )
    );
    assert_eq!(
        review_body("text", None, None),
        "text\n\n<!-- conductor-review -->"
    );
}

// --- the bugs this format had ------------------------------------------------------------

/// #3787: a finding's text forged a data marker before the real one.
#[test]
fn the_last_data_marker_wins_over_a_forged_one() {
    let (forged, real) = (data_marker(&content(true)), data_marker(&content(false)));
    for body in [
        format!("x {forged}\n{real}"),
        format!("{forged} {real}"),
        format!("{forged}{real}"),
    ] {
        assert!(!readable(&body).overall_approved, "{body}");
    }
}

/// #3787: when the real payload can't be read, the forged one before it must not stand in.
#[test]
fn an_unreadable_last_marker_never_falls_back_to_an_earlier_one() {
    let forged = data_marker(&content(true));
    let message = unreadable(&format!("{forged} {}", raw_marker("not json")));
    assert!(message.contains("not JSON"), "{message}");
}

/// #3835: a review too long for its data isn't approved because its text quotes the heading.
#[test]
fn a_review_without_data_is_missing_whatever_its_text_says() {
    let body = "## Conductor Review Swarm — Changes Requested\n\n\
                ## Conductor Review Swarm — All Clear\n\"overall_approved\": true";
    assert_eq!(data_of(body), ReviewData::Missing);
    let answer = read(
        ReviewDelivery::Review,
        &[review(
            1,
            "2026-01-01",
            "CHANGES_REQUESTED",
            &format!("{body}\n{REVIEW_MARKER}"),
        )],
    );
    let json: Value = serde_json::from_str(&answer.to_json()).unwrap();
    assert_eq!(json["reviews"][0]["data"], json!({"kind": "missing"}));
}

/// #3779: GraphQL leaves the `[bot]` suffix off an app's login, and the repo's list has it.
#[test]
fn an_apps_comment_login_gets_the_bot_suffix_and_a_persons_does_not() {
    let by = |login: &str, kind: &str| {
        let mut c = comment(1, "2026-01-01", REVIEW_MARKER);
        c["author"] = json!({"login": login, "__typename": kind});
        read(ReviewDelivery::Comment, &[c])
    };
    for login in ["conductor-ai-reviewer", APP] {
        let answer = by(login, "Bot");
        assert_eq!(answer.reviews[0].author.as_deref(), Some(APP), "{login}");
    }
    for login in ["conductor-ai-reviewer", APP] {
        let answer = by(login, "User");
        assert_eq!((answer.reviews.len(), answer.ignored_untrusted), (0, 1));
    }
}

/// #3783: a finding carried from an earlier round, and one whose fix may be in another file,
/// keep the fields that say so.
#[test]
fn carried_and_unverified_findings_keep_their_fields() {
    let mut written = content(false);
    written.blocking_findings = vec![json!({
        "reviewer": "Test Coverage", "file": "src/a.rs", "line": 3, "severity": "warning",
        "message": "no test", "carried_from": "77ab1c0",
    })];
    written.unverified_findings = vec![json!({
        "reviewer": "DRY Abstraction", "file": "src/b.rs", "line": 9, "severity": "warning",
        "message": "copied", "reason": "moved", "in_other_file": true,
    })];
    let read = readable(&data_marker(&written));
    assert_eq!(read.blocking_findings, written.blocking_findings);
    assert_eq!(read.unverified_findings, written.unverified_findings);
}

// --- whose reviews count -----------------------------------------------------------------

#[test]
fn an_untrusted_review_changes_neither_the_newest_nor_the_standing_one() {
    let blocked = review_body("x", Some(SHA), Some(&content(false)));
    let approved = review_body("x", Some(OLDER_SHA), Some(&content(true)));
    for (delivery, ours, forged) in [
        (
            ReviewDelivery::Review,
            review(1, "2026-01-01", "CHANGES_REQUESTED", &blocked),
            by_a_stranger(review(2, "2026-01-02", "APPROVED", &approved)),
        ),
        (
            ReviewDelivery::Comment,
            comment(1, "2026-01-01", &blocked),
            by_a_stranger(comment(2, "2026-01-02", &approved)),
        ),
    ] {
        let alone = read(delivery, std::slice::from_ref(&ours));
        let both = read(delivery, &[ours, forged]);
        assert_eq!(both.ignored_untrusted, 1);
        assert_eq!(both.newest_id, Some(1));
        assert_eq!(both.standing_id, Some(1));
        assert_eq!(both.reviews, alone.reviews);
    }
}

#[test]
fn trust_is_the_association_or_a_listed_bot() {
    let trusted = |login: &str, kind: &str, association: &str| {
        let mut r = review(1, "2026-01-01", "APPROVED", REVIEW_MARKER);
        r["user"] = json!({"login": login, "type": kind});
        r["author_association"] = json!(association);
        !read(ReviewDelivery::Review, &[r]).reviews.is_empty()
    };
    for association in ["OWNER", "MEMBER", "COLLABORATOR"] {
        assert!(trusted("alice", "User", association), "{association}");
    }
    assert!(trusted(APP, "Bot", "NONE"));
    assert!(!trusted("alice", "User", "CONTRIBUTOR"));
    assert!(!trusted("alice", "User", "owner"));
    assert!(!trusted("github-actions[bot]", "Bot", "NONE"));
    assert!(!trusted("conductor-ai-reviewer", "Bot", "NONE"));
    assert!(!trusted(APP, "User", "NONE"));
}

// --- the answer --------------------------------------------------------------------------

#[test]
fn reviews_are_newest_first_with_the_dismissed_one_not_standing() {
    let posts = [
        review(3, "2026-01-03", "DISMISSED", REVIEW_MARKER),
        review(1, "2026-01-01", "APPROVED", REVIEW_MARKER),
        review(2, "2026-01-02", "CHANGES_REQUESTED", REVIEW_MARKER),
        review(4, "2026-01-04", "APPROVED", "a person's own review"),
        review(5, "2026-01-05", "PENDING", REVIEW_MARKER),
    ];
    let answer = read(ReviewDelivery::Review, &posts);
    let got: Vec<_> = answer.reviews.iter().map(|r| (r.id, r.state)).collect();
    assert_eq!(
        got,
        [
            (3, PostedState::Dismissed),
            (2, PostedState::ChangesRequested),
            (1, PostedState::Approved)
        ]
    );
    assert_eq!((answer.newest_id, answer.standing_id), (Some(3), Some(2)));
    assert_eq!(answer.ignored_untrusted, 0);
}

#[test]
fn of_two_reviews_at_one_time_the_later_in_the_input_is_the_newer() {
    let at = "2026-01-01";
    let posts = [
        review(9, at, "COMMENTED", REVIEW_MARKER),
        review(8, at, "COMMENTED", REVIEW_MARKER),
    ];
    assert_eq!(read(ReviewDelivery::Review, &posts).newest_id, Some(8));
}

#[test]
fn a_folded_comment_is_dismissed_and_a_comments_commit_is_its_last_marker() {
    let forged = commit_marker(OLDER_SHA);
    let body = format!("{forged} {REVIEW_MARKER} {}", commit_marker(SHA));
    let mut folded = comment(2, "2026-01-02", REVIEW_MARKER);
    folded["isMinimized"] = json!(true);
    let answer = read(
        ReviewDelivery::Comment,
        &[comment(1, "2026-01-01", &body), folded],
    );
    assert_eq!(answer.reviews[0].state, PostedState::Dismissed);
    assert_eq!(answer.reviews[0].commit, None);
    assert_eq!(answer.reviews[1].state, PostedState::Commented);
    assert_eq!(answer.reviews[1].commit.as_deref(), Some(SHA));
    assert_eq!((answer.newest_id, answer.standing_id), (Some(2), Some(1)));
}

/// A formal review's commit is GitHub's, never the marker in its text.
#[test]
fn a_formal_reviews_commit_is_github_s() {
    let body = format!("{REVIEW_MARKER} {}", commit_marker(OLDER_SHA));
    let mut posted = review(1, "2026-01-01", "COMMENTED", &body);
    let commit = |r: &Value| {
        read(ReviewDelivery::Review, std::slice::from_ref(r)).reviews[0]
            .commit
            .clone()
    };
    assert_eq!(commit(&posted).as_deref(), Some(SHA));
    posted["commit_id"] = Value::Null;
    assert_eq!(commit(&posted), None);
}

#[test]
fn the_answer_has_the_documented_shape() {
    let mut data = content(false);
    data.scope = ReviewScope::Incremental {
        since: OLDER_SHA.into(),
        paths: None,
    };
    let body = review_body("x", Some(SHA), Some(&data));
    let answer = read(
        ReviewDelivery::Review,
        &[review(
            4011,
            "2026-12-31T09:12:44Z",
            "CHANGES_REQUESTED",
            &body,
        )],
    );
    assert_eq!(
        answer.to_json(),
        format!(
            "{{\"newest_id\":4011,\"standing_id\":4011,\"ignored_untrusted\":0,\"reviews\":[\
             {{\"id\":4011,\"url\":\"https://example/r/4011\",\"commit\":\"{SHA}\",\
             \"state\":\"changes_requested\",\"author\":\"{APP}\",\
             \"posted_at\":\"2026-12-31T09:12:44Z\",\"data\":{{\"kind\":\"readable\",\
             \"overall_approved\":false,\"incomplete\":false,\
             \"scope\":{{\"kind\":\"incremental\",\"since\":\"{OLDER_SHA}\",\"paths\":null}},\
             \"reviewed_by\":[\"Security\",\"Test Coverage\"],\"summary\":\"s\",\
             \"blocking_findings\":[],\"answered_findings\":[],\"decided_findings\":[],\
             \"nonblocking_warnings\":[],\"unverified_findings\":[]}}}}]}}"
        )
    );
}

// --- the data ----------------------------------------------------------------------------

#[test]
fn an_older_payload_without_the_newer_keys_is_readable() {
    let data = readable(&raw_marker(
        r#"{"v":1,"overall_approved":true,"blocking_findings":[],"answered_findings":null}"#,
    ));
    let expected = ReviewContent {
        reviewed_by: vec![],
        summary: String::new(),
        ..content(true)
    };
    assert_eq!(data, expected);
}

#[test]
fn data_that_cannot_be_read_says_why() {
    for (payload, reason) in [
        ("[]", "not an object"),
        ("not json", "not JSON"),
        (r#"{"blocking_findings":[]}"#, "overall_approved"),
        (
            r#"{"overall_approved":"yes","blocking_findings":[]}"#,
            "overall_approved",
        ),
        (r#"{"overall_approved":true}"#, "blocking_findings"),
        (
            r#"{"overall_approved":true,"blocking_findings":{}}"#,
            "blocking_findings",
        ),
        (
            r#"{"overall_approved":true,"blocking_findings":[],"answered_findings":{"x":1}}"#,
            "answered_findings",
        ),
    ] {
        let message = unreadable(&raw_marker(payload));
        assert!(message.contains(reason), "{payload}: {message}");
    }
    let message = unreadable(&format!("{DATA_PREFIX}!!!notbase64{MARKER_END}"));
    assert!(message.contains("malformed"), "{message}");
    let message = unreadable(&format!("{DATA_PREFIX}A{MARKER_END}"));
    assert!(message.contains("not base64"), "{message}");
}

#[test]
fn base64_without_padding_and_invalid_utf8_are_read() {
    let json = r#"{"overall_approved":true,"blocking_findings":[] }"#;
    let unpadded = STANDARD_NO_PAD.encode(json);
    assert_ne!(
        unpadded.len() % 4,
        0,
        "the case needs a payload with padding"
    );
    assert!(readable(&format!("{DATA_PREFIX}{unpadded}{MARKER_END}")).overall_approved);

    let mut bytes = br#"{"overall_approved":true,"blocking_findings":[],"summary":""#.to_vec();
    bytes.extend([0xff, b'"', b'}']);
    let body = format!("{DATA_PREFIX}{}{MARKER_END}", STANDARD.encode(bytes));
    assert_eq!(readable(&body).summary, "\u{fffd}");
}

#[test]
fn an_incremental_scope_without_a_commit_is_full() {
    let scope = |fields: &str| {
        let json = format!(r#"{{"overall_approved":true,"blocking_findings":[],{fields}}}"#);
        readable(&raw_marker(&json)).scope
    };
    assert_eq!(
        scope(r#""scope":"incremental","since":"""#),
        ReviewScope::Full
    );
    assert_eq!(scope(r#""scope":"full","since":"abc""#), ReviewScope::Full);
    assert_eq!(
        scope(r#""scope":"incremental","since":"abc","paths":["a","",3]"#),
        ReviewScope::Incremental {
            since: "abc".into(),
            paths: Some(vec!["a".into()])
        }
    );
}

// --- the input ---------------------------------------------------------------------------

#[test]
fn pages_and_single_objects_are_read_and_empty_input_is_no_review() {
    let one = review(1, "2026-01-01", "COMMENTED", REVIEW_MARKER);
    let two = review(2, "2026-01-02", "COMMENTED", REVIEW_MARKER);
    for input in [
        format!("[{one}]\n[{two}]"),
        format!("[{one}][{two}]"),
        format!("{one}\n{two}\n"),
    ] {
        let answer = read_posted_reviews(ReviewDelivery::Review, &bots(), &input).unwrap();
        assert_eq!(answer.reviews.len(), 2, "{input}");
    }
    for input in ["", "\n", "[]"] {
        let answer = read_posted_reviews(ReviewDelivery::Review, &bots(), input).unwrap();
        assert_eq!(
            answer.to_json(),
            r#"{"newest_id":null,"standing_id":null,"ignored_untrusted":0,"reviews":[]}"#
        );
    }
}

#[test]
fn input_that_is_not_the_posts_is_an_error() {
    for (delivery, input, reason) in [
        (ReviewDelivery::Review, "gh: HTTP 502", "not JSON"),
        (ReviewDelivery::Review, r#"[{"id":1}"#, "not JSON"),
        (
            ReviewDelivery::Review,
            r#"{"message":"Not Found"}"#,
            "numeric id",
        ),
        (ReviewDelivery::Review, r#"[{"id":"1"}]"#, "numeric id"),
        (ReviewDelivery::Review, "[1]", "not an object"),
        (
            ReviewDelivery::Comment,
            r#"[{"id":1}]"#,
            "numeric databaseId",
        ),
    ] {
        let error = read_posted_reviews(delivery, &bots(), input).unwrap_err();
        assert!(error.contains(reason), "{input}: {error}");
    }
}

#[test]
fn missing_fields_are_tolerated() {
    let post = json!({"id": 7, "author_association": "OWNER", "body": REVIEW_MARKER});
    let answer = read(
        ReviewDelivery::Review,
        &[post, json!({"id": 8, "body": null})],
    );
    let only = &answer.reviews[0];
    assert_eq!((only.id, only.state), (7, PostedState::Commented));
    assert_eq!((&only.commit, &only.author), (&None, &None));
    assert_eq!((&only.url, &only.posted_at), (&None, &None));
}

#[test]
fn an_uppercase_commit_marker_names_no_commit() {
    // One rule for the marker reader and the scope decision: lowercase hex only (#4125).
    let upper = "9F1C0A2B3C4D5E6F708192A3B4C5D6E7F8091A2B";
    let body = format!("<!-- conductor-review -->\n<!-- conductor-review-commit: {upper} -->\n");
    let answer = read(ReviewDelivery::Comment, &[comment(1, "2026-01-01", &body)]);
    assert_eq!(answer.reviews.len(), 1);
    assert_eq!(answer.reviews[0].commit, None);
    assert!(is_sha(&upper.to_lowercase()) && !is_sha(upper));
}

/// The inputs both commit rules are tested with, each with whether `is_sha` and
/// `is_full_sha` take it (#4751).
fn commit_id_cases() -> Vec<(String, bool, bool)> {
    let hex = "0123456789abcdef".repeat(4);
    vec![
        (hex[..6].to_string(), false, false),
        (hex[..7].to_string(), true, false),
        (hex[..39].to_string(), true, false),
        (hex[..40].to_string(), true, true),
        (hex[..41].to_string(), false, false),
        (hex[..64].to_string(), false, false),
        (hex[..40].to_uppercase(), false, false),
        (format!("{}g", &hex[..39]), false, false),
        (String::new(), false, false),
        (format!("-{}", &hex[..39]), false, false),
        ("--all".to_string(), false, false),
    ]
}

#[test]
fn is_sha_takes_7_to_40_lowercase_hex_digits() {
    for (text, sha, _) in commit_id_cases() {
        assert_eq!(is_sha(&text), sha, "is_sha({text:?})");
    }
}

#[test]
fn is_full_sha_takes_only_40_lowercase_hex_digits() {
    for (text, _, full) in commit_id_cases() {
        assert_eq!(is_full_sha(&text), full, "is_full_sha({text:?})");
    }
}

#[test]
fn limited_paths_drops_empty_strings_and_no_path_means_no_limit() {
    assert_eq!(limited_paths(Vec::<String>::new()), None);
    assert_eq!(limited_paths(vec![String::new()]), None);
    assert_eq!(
        limited_paths(vec!["a.rs".into(), String::new(), "b.rs".into()]),
        Some(vec!["a.rs".to_string(), "b.rs".to_string()])
    );
}
