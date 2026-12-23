use super::*;
use crate::queue::pools;
use crate::test_helpers::{create_test_conn, insert_test_repo};

/// The repos `alpha` (`r1`) and `beta` (`r2`).
fn db() -> Connection {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_repo(&conn, "r2", "beta", "/tmp/beta");
    conn
}

/// The config with a pool `small` and these `[[queue.pool_assignments]]`.
fn config(entries: &[(&str, Option<&str>, RunsChoice, &str)]) -> QueueConfig {
    QueueConfig {
        pools: [("small".to_string(), 1)].into(),
        pool_assignments: entries
            .iter()
            .map(|(workflow, repo, runs, pool)| AssignmentConfig {
                workflow: workflow.to_string(),
                repo: repo.map(str::to_string),
                runs: *runs,
                pool: pool.to_string(),
            })
            .collect(),
        ..QueueConfig::default()
    }
}

fn request(workflow: &str, pool: &str) -> AssignRequest {
    AssignRequest {
        workflow: workflow.into(),
        pool: pool.into(),
        repo: None,
        runs: Some(RunsChoice::Outside),
        capacity: None,
        for_: None,
    }
}

fn set(conn: &Connection, request: &AssignRequest) -> Assigned {
    assign(conn, &config(&[]), request, Utc::now()).unwrap()
}

fn refused(conn: &Connection, request: &AssignRequest) -> String {
    let before = list_assignments(conn, &config(&[]), Utc::now()).unwrap();
    let e = assign(conn, &config(&[]), request, Utc::now()).unwrap_err();
    let after = list_assignments(conn, &config(&[]), Utc::now()).unwrap();
    assert_eq!(before, after, "a refused assignment changes nothing");
    e.to_string()
}

/// The pool and source for a run of `workflow` in `r1`, started outside the queue.
fn outside(conn: &Connection, config: &QueueConfig, workflow: &str) -> (String, Source) {
    let found = resolve(
        conn,
        config,
        workflow,
        Some("r1"),
        Runs::Outside,
        Utc::now(),
    )
    .unwrap();
    (found.pool_name().to_string(), found.source)
}

fn capacity(conn: &Connection, pool: &str) -> Option<u32> {
    let views = Stores::on(conn).unwrap().pool_views(Utc::now()).unwrap();
    let of_pool = views.iter().find(|view| view.key.as_str() == pool);
    of_pool.and_then(|view| view.capacity)
}

#[test]
fn without_a_change_every_run_has_the_pool_it_always_had() {
    let conn = db();
    let key = |workflow: &str, runs| {
        let config = QueueConfig::default();
        let found = resolve(&conn, &config, workflow, Some("r1"), runs, Utc::now()).unwrap();
        assert_eq!(found.source, Source::BuiltIn);
        let pool = found.key_for_item("alpha", "main");
        pool.map(|pool| pool.as_str().to_string())
    };
    for (workflow, pool) in [
        (DEFAULT_WORKFLOW, "agent"),
        (CHECK_WORKFLOW, "check"),
        (MERGE_WORKFLOW, "merge:alpha/main"),
        ("my-own-workflow", "agent"),
    ] {
        assert_eq!(
            key(workflow, Runs::Queue).as_deref(),
            Some(pool),
            "{workflow}"
        );
        assert_eq!(key(workflow, Runs::Outside), None, "{workflow}");
    }
}

#[test]
fn the_most_specific_assignment_wins_and_then_the_nearest_source() {
    let of = |workflow: &str, repo: Option<&str>, pool: &str, source| Assignment {
        workflow: workflow.into(),
        repo: repo.map(str::to_string),
        runs: Runs::Outside,
        pool: Some(pool.into()),
        until: None,
        source,
    };
    // Each wins over the next one, whatever their order.
    let ranked = [
        of("w", Some("alpha"), "live-named-repo", Source::Live),
        of("w", Some("alpha"), "config-named-repo", Source::Config),
        of("w", None, "live-named", Source::Live),
        of("w", None, "config-named", Source::Config),
        of("w", None, "built-in-named", Source::BuiltIn),
        of("*", Some("alpha"), "live-all-repo", Source::Live),
        of("*", Some("alpha"), "config-all-repo", Source::Config),
        of("*", None, "live-all", Source::Live),
        of("*", None, "config-all", Source::Config),
        of("*", None, "built-in-all", Source::BuiltIn),
    ];
    for pair in ranked.windows(2) {
        for all in [
            vec![pair[0].clone(), pair[1].clone()],
            vec![pair[1].clone(), pair[0].clone()],
        ] {
            assert_eq!(winner(all, "w", Some("alpha"), Runs::Outside), pair[0]);
        }
    }
    let all = || ranked.to_vec();
    let pool = |workflow: &str, repo| winner(all(), workflow, repo, Runs::Outside).pool.unwrap();
    assert_eq!(pool("w", Some("beta")), "live-named");
    assert_eq!(pool("w", None), "live-named");
    assert_eq!(pool("other", Some("alpha")), "live-all-repo");
    assert_eq!(pool("other", Some("beta")), "live-all");
}

#[test]
fn a_live_assignment_wins_over_the_config_until_it_is_removed() {
    let conn = db();
    let config = config(&[("review-pr", None, RunsChoice::Outside, "small")]);
    let now = Utc::now();
    assert_eq!(
        outside(&conn, &config, "review-pr"),
        ("small".into(), Source::Config)
    );

    assign(&conn, &config, &request("review-pr", "agent"), now).unwrap();
    assert_eq!(
        outside(&conn, &config, "review-pr"),
        ("agent".into(), Source::Live)
    );
    // The list has what counts, not what is replaced.
    let listed = list_assignments(&conn, &config, now).unwrap();
    let of_reviews: Vec<_> = listed
        .iter()
        .filter(|a| a.workflow == "review-pr")
        .map(|a| (a.pool_name(), a.source))
        .collect();
    assert_eq!(of_reviews, [("agent", Source::Live)]);

    let undone = unassign(
        &conn,
        &config,
        "review-pr",
        None,
        Some(RunsChoice::All),
        now,
    )
    .unwrap();
    assert_eq!(undone.removed.len(), 1);
    assert_eq!(undone.now[0].source, Source::Config);
    assert!(undone.message.contains("the pool small (from the config)"));
    assert_eq!(
        outside(&conn, &config, "review-pr"),
        ("small".into(), Source::Config)
    );

    let again = unassign(
        &conn,
        &config,
        "review-pr",
        None,
        Some(RunsChoice::All),
        now,
    )
    .unwrap();
    assert!(again.removed.is_empty() && again.message.contains("nothing changed"));
}

/// `--for`: afterwards the config or the built-in one counts, not an earlier live one.
#[test]
fn a_time_limit_ends_in_the_config_or_the_built_in_assignment() {
    let conn = db();
    let config = config(&[("review-pr", None, RunsChoice::Outside, "small")]);
    let start = Utc::now();
    for workflow in ["review-pr", "qa-handoff"] {
        assign(&conn, &config, &request(workflow, "none"), start).unwrap();
        let for_two_hours = AssignRequest {
            for_: Some("2h".into()),
            ..request(workflow, "agent")
        };
        let set = assign(&conn, &config, &for_two_hours, start).unwrap();
        assert!(set.assigned[0].until.is_some());
    }
    let at = |workflow: &str, minutes: i64| {
        let now = start + Duration::minutes(minutes);
        let found = resolve(&conn, &config, workflow, None, Runs::Outside, now).unwrap();
        (found.pool_name().to_string(), found.source)
    };
    assert_eq!(at("review-pr", 119), ("agent".into(), Source::Live));
    assert_eq!(at("review-pr", 121), ("small".into(), Source::Config));
    assert_eq!(at("qa-handoff", 119), ("agent".into(), Source::Live));
    assert_eq!(at("qa-handoff", 121), ("none".into(), Source::BuiltIn));
}

#[test]
fn assigning_every_workflow_names_what_it_does_not_change() {
    let conn = db();
    set(
        &conn,
        &AssignRequest {
            repo: Some("alpha".into()),
            ..request("review-pr", "none")
        },
    );
    let all = AssignRequest {
        runs: Some(RunsChoice::All),
        capacity: Some(2),
        ..request("*", "wide")
    };
    let set = set(&conn, &all);
    let mut kept: Vec<(&str, Runs, &str)> = set
        .still_win
        .iter()
        .map(|w| {
            let a = &w.assignment;
            (a.workflow.as_str(), a.runs, w.command.as_str())
        })
        .collect();
    kept.sort_by_key(|(workflow, ..)| *workflow);
    let workflows: Vec<_> = kept.iter().map(|(w, runs, _)| (*w, *runs)).collect();
    let mut expected = vec![
        (DEFAULT_WORKFLOW, Runs::Queue),
        (CHECK_WORKFLOW, Runs::Queue),
        (MERGE_WORKFLOW, Runs::Queue),
        (MERGE_PREPARED_WORKFLOW, Runs::Queue),
        ("review-pr", Runs::Outside),
    ];
    expected.sort_by_key(|(workflow, _)| *workflow);
    assert_eq!(workflows, expected);
    for (workflow, _, command) in &kept {
        assert!(
            set.message.contains(*workflow),
            "{workflow}: {}",
            set.message
        );
        assert!(set.message.contains(*command), "{command}: {}", set.message);
    }
    let review = kept.iter().find(|(w, ..)| *w == "review-pr").unwrap();
    assert_eq!(
        review.2,
        "conductor queue pool assign review-pr <pool> --runs outside --repo alpha"
    );
    assert_eq!(
        outside(&conn, &config(&[]), "review-pr"),
        ("none".into(), Source::Live)
    );
    assert_eq!(
        outside(&conn, &config(&[]), "qa-handoff"),
        ("wide".into(), Source::Live)
    );
}

#[test]
fn an_assignment_for_one_repo_goes_and_stays_by_itself() {
    let conn = db();
    set(&conn, &request("review-pr", "agent"));
    set(
        &conn,
        &AssignRequest {
            repo: Some("alpha".into()),
            ..request("review-pr", "check")
        },
    );
    let gone = unassign(
        &conn,
        &config(&[]),
        "review-pr",
        None,
        Some(RunsChoice::All),
        Utc::now(),
    )
    .unwrap();
    assert_eq!(gone.removed.len(), 1);
    assert_eq!(gone.remaining.len(), 1);
    let command = "conductor queue pool unassign review-pr --repo alpha";
    assert_eq!(gone.remaining[0].command, command);
    assert!(gone.message.contains(command), "{}", gone.message);
    assert_eq!(
        outside(&conn, &config(&[]), "review-pr"),
        ("check".into(), Source::Live)
    );
}

/// The runs `--runs` doesn't name keep their assignment.
#[test]
fn each_kind_of_run_is_assigned_and_unassigned_alone() {
    let conn = db();
    let all = AssignRequest {
        runs: Some(RunsChoice::All),
        ..request(DEFAULT_WORKFLOW, "check")
    };
    assert_eq!(set(&conn, &all).assigned.len(), 2);
    let config = config(&[]);
    let now = Utc::now();
    unassign(
        &conn,
        &config,
        DEFAULT_WORKFLOW,
        None,
        Some(RunsChoice::Queue),
        now,
    )
    .unwrap();
    let pool = |runs| {
        let found = resolve(&conn, &config, DEFAULT_WORKFLOW, None, runs, now).unwrap();
        found.pool_name().to_string()
    };
    assert_eq!(pool(Runs::Queue), "agent");
    assert_eq!(pool(Runs::Outside), "check");
}

#[test]
fn what_can_not_be_assigned_is_refused_with_a_reason() {
    let conn = db();
    let queue = |pool: &str| AssignRequest {
        runs: Some(RunsChoice::Queue),
        ..request(DEFAULT_WORKFLOW, pool)
    };
    let sized = |pool: &str, n: u32| AssignRequest {
        capacity: Some(n),
        ..request("review-pr", pool)
    };
    for (request, says) in [
        (queue("none"), "raise the pool's capacity"),
        (
            AssignRequest {
                runs: Some(RunsChoice::All),
                ..request("review-pr", "none")
            },
            "can't be `none`",
        ),
        (request("review-pr", "new"), "add `--capacity <n>`"),
        (sized("new", 0), "at least one place"),
        (sized("none", 2), "has no capacity"),
        (request("review-pr", ""), "is empty"),
        (request("review-pr", "a b"), "has whitespace"),
        (request("review-pr", "sim*"), "`*`"),
        (request("review-pr", "merge"), "there is no pool"),
        (request("review-pr", "agent:x"), "there is no pool"),
        (request("review-pr", "external"), "has no limit"),
        (queue("external"), "`[resources]`"),
        (sized("external", 2), "has no limit"),
        (request("review-pr", "external:x"), "there is no pool"),
        (
            request("review-pr", "merge:{repo}/{base}"),
            "only for `--runs queue`",
        ),
        (queue("agent{repo}"), "can only be used in a `merge:` pool"),
        (queue("merge:{branch}"), "has braces"),
        (request("", "agent"), "needs a name"),
        (request("review *", "agent"), "can't be a workflow"),
        (
            AssignRequest {
                for_: Some("soon".into()),
                ..request("review-pr", "agent")
            },
            "soon",
        ),
        (
            AssignRequest {
                repo: Some("gamma".into()),
                ..request("review-pr", "agent")
            },
            "gamma",
        ),
    ] {
        let e = refused(&conn, &request);
        assert!(e.contains(says), "{request:?}: {e}");
    }
    assert_eq!(capacity(&conn, "new"), None);
}

#[test]
fn a_new_pool_is_made_with_its_capacity_and_resized_later() {
    let conn = db();
    let sized = |n| AssignRequest {
        capacity: Some(n),
        ..request("review-pr", "reviews")
    };
    let made = set(&conn, &sized(3));
    assert_eq!(made.capacity, Some(3));
    assert!(made.message.contains("Made the pool reviews with 3 places"));
    assert_eq!(capacity(&conn, "reviews"), Some(3));
    let reviews = PoolKey::new("reviews");
    assert_eq!(created_size(&conn, &reviews).unwrap(), Some(3));

    // Now it is an ordinary pool, whose size is set live. Its own one stays.
    set(&conn, &request("qa-handoff", "reviews"));
    let resized = set(&conn, &sized(5));
    assert!(resized.message.contains("now has 5 places"));
    assert_eq!(capacity(&conn, "reviews"), Some(5));
    assert_eq!(created_size(&conn, &reviews).unwrap(), Some(3));
    let ops = PoolOps::new(std::sync::Arc::new(
        Stores::on(&conn).unwrap().pools().unwrap(),
    ));
    pools::reset_pool_size(&ops, "reviews", Utc::now()).unwrap();
    assert_eq!(capacity(&conn, "reviews"), Some(3));
}

/// With more than one place two PRs can merge into one base at once.
#[test]
fn merges_in_a_pool_with_several_places_give_a_warning() {
    let conn = db();
    let merges = |pool: &str, capacity| AssignRequest {
        runs: Some(RunsChoice::Queue),
        capacity,
        ..request(MERGE_WORKFLOW, pool)
    };
    let warned = set(&conn, &merges("lane", Some(2)));
    assert_eq!(warned.warnings.len(), 1);
    assert!(warned
        .message
        .contains("Warning: the pool lane has 2 places"));
    assert!(set(&conn, &merges("single", Some(1))).warnings.is_empty());
    let template = set(&conn, &merges("merge:{repo}/{base}", None));
    assert!(template.warnings.is_empty());
}

#[test]
fn config_entries_that_can_not_count_are_refused() {
    use RunsChoice::{All, Outside, Queue};
    let good = config(&[
        ("review-pr", None, Outside, "agent"),
        ("review-pr", Some("alpha"), Outside, "none"),
        ("review-pr", None, Queue, "small"),
        ("*", None, Outside, "small"),
        (MERGE_WORKFLOW, None, Queue, "merge:{repo}/{base}"),
    ]);
    validate_config(&good).unwrap();

    for (entries, says) in [
        (vec![("", None, Outside, "agent")], "needs a name"),
        (vec![("w", None, All, "none")], "can't be `none`"),
        (
            vec![("w", None, Outside, "huge")],
            "give it one in `[queue.pools]`",
        ),
        (vec![("w", None, Outside, "merge")], "there is no pool"),
        (vec![("w", None, All, "external")], "has no limit"),
        (
            vec![("w", None, All, "agent"), ("w", None, Queue, "small")],
            "there are two entries",
        ),
    ] {
        let e = validate_config(&config(&entries)).unwrap_err();
        assert!(
            e.contains("[[queue.pool_assignments]]") && e.contains(says),
            "{entries:?}: {e}"
        );
    }
}

#[test]
fn the_assignments_of_a_removed_repo_go_with_it() {
    let conn = db();
    set(
        &conn,
        &AssignRequest {
            repo: Some("beta".into()),
            ..request("review-pr", "agent")
        },
    );
    conn.execute("DELETE FROM repos WHERE id = 'r2'", [])
        .unwrap();
    assert!(live(&conn, Utc::now()).unwrap().is_empty());
}

#[test]
fn runs_left_out_assigns_outside_runs_and_unassigns_both() {
    let conn = db();
    let left_out = AssignRequest {
        runs: None,
        ..request("review-pr", "agent")
    };
    let assigned = set(&conn, &left_out).assigned;
    let runs: Vec<Runs> = assigned.iter().map(|a| a.runs).collect();
    assert_eq!(runs, [Runs::Outside]);

    let queue = AssignRequest {
        runs: Some(RunsChoice::Queue),
        ..request("review-pr", "check")
    };
    set(&conn, &queue);
    let gone = unassign(&conn, &config(&[]), "review-pr", None, None, Utc::now()).unwrap();
    assert_eq!(gone.removed.len(), 2);
}
