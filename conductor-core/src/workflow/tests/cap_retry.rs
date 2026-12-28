//! A queue retry of a run the cost cap paused at a step boundary, with the real engine (#4561):
//! the retry without options resumes the root with no step, so the run goes on where it paused,
//! whatever its next node is, and a paused child run is resumed in place.

use runkon_queue::QueueStore as _;

use super::stop::{
    conn, env, run_ids_of, script_step, steps_named, wf, write_script, write_workflow, Engine, Env,
};
use super::*;
use crate::queue::runkon::mapping::RunkonItem;
use crate::queue::watch::cost_cap::COST_CAP_BY;
use crate::queue::{
    edit_item, get_item, insert_item, park_item, retry_item, retry_plan, Actor, IssueCloser,
    ParkedFrom, QueueItem, QueueState, RetryAction, RetryRequest,
};

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> crate::error::Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// A run whose step `slow` waits for `release`: the run, and the paths of `release` and of the
/// file each step writes its name to when it runs.
struct CapRun {
    run_id: String,
    release: std::path::PathBuf,
    ran: std::path::PathBuf,
}

impl CapRun {
    /// The steps that ran, in order, once a line each time.
    fn ran(&self) -> Vec<String> {
        std::fs::read_to_string(&self.ran)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }
}

/// A script that writes its name to `ran`.
fn counting(e: &Env, name: &str) {
    let ran = e.ws.path().join("ran");
    write_script(e, name, &format!("echo {name} >> '{}'\n", ran.display()));
}

/// A script `name` that writes its name to `ran`, says it started, waits for `release`, then
/// prints `out` on stdout.
fn slow(e: &Env, name: &str, out: &str) {
    let ran = e.ws.path().join("ran");
    let started = e.ws.path().join("slow-started");
    let release = e.ws.path().join("release");
    write_script(
        e,
        name,
        &format!(
            "echo {name} >> '{ran}'\ntouch '{started}'\nn=0\n\
             while [ ! -f '{release}' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done\n{out}",
            ran = ran.display(),
            started = started.display(),
            release = release.display()
        ),
    );
}

/// Start the workflow `name` with `body` in worktree `w1` of repo `r1`, and return once the slow
/// step runs.
fn start(e: &Env, name: &str, body: &str) -> (Engine, CapRun) {
    write_workflow(e, name, body);
    let def = runkon_flow::dsl::parse_workflow_str(&wf(name, body), "<test>").unwrap();
    let (engine, run_id) =
        super::gates::spawn_standalone_in(def, e.ws.path(), &e.db_path, Some(("w1", "r1")));
    let started = e.ws.path().join("slow-started");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the slow step never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let run = CapRun {
        run_id,
        release: e.ws.path().join("release"),
        ran: e.ws.path().join("ran"),
    };
    (engine, run)
}

/// Ask for the pause as the cost cap does, on the root, while the slow step runs; let the step
/// end, and wait for the engine to return, paused.
fn cap_pauses(e: &Env, engine: Engine, run: &CapRun) {
    crate::queue::pause_run(
        &conn(e),
        &run.run_id,
        COST_CAP_BY,
        Some("over the cap of watch mode `night`"),
    )
    .expect("the cap's pause is asked for");
    std::fs::write(&run.release, "").unwrap();
    let result = engine.join().unwrap().expect("a paused run is no error");
    assert!(result.suspended.is_some(), "the run paused");
    let stored = crate::workflow::get_workflow_run(&conn(e), &run.run_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, WorkflowRunStatus::Waiting);
    assert!(
        stored.waiting_on.as_ref().is_some_and(|w| w.is_paused()),
        "{:?}",
        stored.waiting_on
    );
}

/// A queue item on `run`, parked in its run lane by the cap, as the runner leaves it.
fn parked_item(e: &Env, run: &CapRun) -> QueueItem {
    let c = conn(e);
    let id = insert_item(&c, "r1", "7");
    edit_item(&c, &id, |item| {
        item.state = QueueState::Running;
        item.workflow_run_id = Some(run.run_id.clone());
        item.worktree_id = Some("w1".into());
    })
    .unwrap();
    park_item(
        &c,
        &id,
        "its runs cost $23.41, over the cap of $20.00 of watch mode `night`; a person's \
         `conductor queue retry` resumes it from there without stopping it again at this cap",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    get_item(&c, &id).unwrap()
}

/// The plan of the parked `item` recommends going on where the run paused: the command has no
/// `--from-step`, the API's option is a resume with no step, and the text is `description`.
fn recommends_going_on(e: &Env, item: &QueueItem, description: &str) {
    let plan = retry_plan(&conn(e), item).unwrap().expect("a retry plan");
    let label = item.label();
    assert_eq!(
        plan.command(&label),
        format!("conductor queue retry {label}")
    );
    let option = plan.recommended().unwrap();
    assert_eq!(option.action, RetryAction::Resume);
    assert_eq!(option.from_step, None);
    assert_eq!(option.description, description);
    assert_eq!(
        option.option,
        Some(runkon_queue::RetryOption::ResumeFrom {
            run_id: item.workflow_run_id.clone().unwrap(),
            step: None,
        })
    );
}

/// `conductor queue retry <item>`, a person's, with no options; then the run resumed as the
/// queue's launcher resumes it, from the step the item holds (none). Returns the item after the
/// retry.
fn retry_and_resume(e: &Env, item: &QueueItem) -> QueueItem {
    let c = conn(e);
    let outcome = retry_item(
        &c,
        &item.label(),
        &RetryRequest::Default,
        &NoClose,
        Actor::Person,
    )
    .expect("the retry without options is accepted");
    assert_eq!(outcome.action, RetryAction::Resume);
    assert_eq!(outcome.resume_from_step, None);
    let retried = get_item(&c, &item.id).unwrap();
    assert_eq!(retried.state, QueueState::Ready);
    assert_eq!(retried.workflow_run_id, item.workflow_run_id);
    assert_eq!(retried.resume_from_step, None);
    // Stored for runkon as a resume of that run with no step, not as a fresh start.
    let stored: RunkonItem = runkon_queue::SqliteQueueStore::open(&e.db_path)
        .unwrap()
        .get(&item.id.parse().unwrap())
        .unwrap()
        .unwrap()
        .decode()
        .unwrap();
    match &stored.phase {
        runkon_queue::PhaseState::InPhase {
            resume: Some(resume),
            ..
        } => {
            assert_eq!(Some(&resume.run_id), item.workflow_run_id.as_ref());
            assert_eq!(resume.step, None);
        }
        other => panic!("not a resume: {other:?}"),
    }

    let params = WorkflowResumeStandalone {
        config: Config::default(),
        workflow_run_id: item.workflow_run_id.clone().unwrap(),
        model: None,
        runtime: None,
        from_step: retried.resume_from_step.clone(),
        restart: false,
        db_path: Some(e.db_path.clone()),
        conductor_bin_dir: None,
        shutdown: None,
        event_sinks: vec![],
        usage_admission: crate::workflow::UsageAdmission::Skip,
    };
    let result = crate::workflow::resume_workflow_standalone(&params).expect("the resume runs");
    assert!(result.suspended.is_none(), "{:?}", result.suspended);
    assert!(result.all_succeeded, "the resumed run succeeds");
    retried
}

/// The run `run_id` as stored.
fn stored_status(e: &Env, run_id: &str) -> WorkflowRunStatus {
    crate::workflow::get_workflow_run(&conn(e), run_id)
        .unwrap()
        .unwrap()
        .status
        .clone()
}

const EMIT_GO: &str = "echo '<<<FLOW_OUTPUT>>>'\n\
     echo '{\"markers\": [\"go\"], \"context\": \"go\"}'\n\
     echo '<<<END_FLOW_OUTPUT>>>'\n";

#[test]
fn a_run_the_cap_paused_before_an_if_resumes_with_a_retry_without_options_and_runs_its_branch() {
    let e = env();
    counting(&e, "first");
    slow(&e, "slow", EMIT_GO);
    counting(&e, "yes");
    counting(&e, "no");
    let body = format!(
        "{}\n{}\n if slow.go {{\n{}\n }}\n unless slow.go {{\n{}\n }}",
        script_step("first"),
        script_step("slow"),
        script_step("yes"),
        script_step("no")
    );
    let (engine, run) = start(&e, "capped-if", &body);
    cap_pauses(&e, engine, &run);
    assert_eq!(run.ran(), ["first", "slow"]);

    let item = parked_item(&e, &run);
    recommends_going_on(&e, &item, "Goes on where it paused, after step slow.");
    retry_and_resume(&e, &item);

    assert_eq!(stored_status(&e, &run.run_id), WorkflowRunStatus::Completed);
    // The branch `slow.go` gives runs, and no finished step runs again.
    assert_eq!(run.ran(), ["first", "slow", "yes"]);
    assert!(steps_named(&e, &run.run_id, "no").is_empty());
}

#[test]
fn a_run_the_cap_paused_before_a_script_step_with_no_row_resumes_with_a_retry_without_options() {
    let e = env();
    counting(&e, "first");
    slow(&e, "slow", "");
    counting(&e, "after");
    let body = format!(
        "{}\n{}\n{}",
        script_step("first"),
        script_step("slow"),
        script_step("after")
    );
    let (engine, run) = start(&e, "capped-script", &body);
    cap_pauses(&e, engine, &run);
    assert!(
        steps_named(&e, &run.run_id, "after").is_empty(),
        "`after` has no row yet"
    );

    let item = parked_item(&e, &run);
    recommends_going_on(&e, &item, "Goes on where it paused, after step slow.");
    retry_and_resume(&e, &item);

    assert_eq!(stored_status(&e, &run.run_id), WorkflowRunStatus::Completed);
    assert_eq!(run.ran(), ["first", "slow", "after"]);
    for step in ["first", "slow", "after"] {
        assert_eq!(steps_named(&e, &run.run_id, step).len(), 1, "{step}");
    }
}

#[test]
fn a_child_run_the_cap_paused_is_resumed_in_place_by_a_retry_without_options() {
    let e = env();
    slow(&e, "one", "");
    counting(&e, "two");
    write_workflow(
        &e,
        "capped-child",
        &format!("{}\n{}", script_step("one"), script_step("two")),
    );
    let (engine, run) = start(&e, "capped-parent", " call workflow capped-child");
    cap_pauses(&e, engine, &run);
    let children = run_ids_of(&e, "capped-child");
    assert_eq!(children.len(), 1, "{children:?}");
    let child = children[0].clone();
    assert_eq!(stored_status(&e, &child), WorkflowRunStatus::Waiting);
    assert!(
        steps_named(&e, &child, "two").is_empty(),
        "paused before `two`"
    );
    assert_eq!(run.ran(), ["one"]);

    let item = parked_item(&e, &run);
    recommends_going_on(&e, &item, "Goes on where it paused, after step one.");
    retry_and_resume(&e, &item);

    // The same child run went on: no second child row, `one` didn't run again and `two` ran.
    assert_eq!(run_ids_of(&e, "capped-child"), std::slice::from_ref(&child));
    assert_eq!(stored_status(&e, &child), WorkflowRunStatus::Completed);
    assert_eq!(stored_status(&e, &run.run_id), WorkflowRunStatus::Completed);
    assert_eq!(run.ran(), ["one", "two"]);
    assert_eq!(steps_named(&e, &child, "one").len(), 1);
    assert_eq!(steps_named(&e, &child, "two").len(), 1);
}

#[test]
fn a_from_step_that_isnt_in_the_run_the_cap_paused_is_still_refused() {
    let e = env();
    counting(&e, "first");
    slow(&e, "slow", "");
    counting(&e, "after");
    let body = format!(
        "{}\n{}\n{}",
        script_step("first"),
        script_step("slow"),
        script_step("after")
    );
    let (engine, run) = start(&e, "capped-nope", &body);
    cap_pauses(&e, engine, &run);
    let item = parked_item(&e, &run);

    let refused = retry_item(
        &conn(&e),
        &item.label(),
        &RetryRequest::Resume(Some("nope".into())),
        &NoClose,
        Actor::Person,
    )
    .unwrap_err();
    assert!(
        refused.to_string().contains("step 'nope' not found"),
        "{refused}"
    );
    assert_eq!(
        get_item(&conn(&e), &item.id).unwrap(),
        item,
        "nothing changed"
    );
}
