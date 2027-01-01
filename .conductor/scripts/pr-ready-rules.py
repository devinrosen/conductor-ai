#!/usr/bin/env python3
"""The rules of the merge check: may this PR be merged, and what has to happen first (#4126)?

Reads the facts that `conductor pipeline pr-facts` prints on stdin, and prints one decision as
JSON. It calls neither gh nor git and writes nothing. pipeline/README.md describes both documents;
their types are in pr_ready_types.py, next to this file.

A repo replaces these rules with a `pr-ready-rules` of its own in .conductor/scripts, in any
language, which can call this file and change its answer. A fixed floor stays under any rules:
`conductor pipeline pr-ready-check` turns a `ready` that no repo may give into a refusal.

Each rule is one function, and all of them run, in the order of RULES. The strongest outcome is the
decision, in the order of STRONGEST_FIRST, and its reasons are those of every rule that came to it.
The first reason is the one a person reads; check-pr-ready.sh prints the others as notes.

A refusal is a normal end: the PR stays as it is. When its first reason names the rule
`fact_unreadable` or `verify_recipe`, something is broken instead, and the run fails. A text says
"a person must approve" only when `conductor queue approve` would help: the queue parks on it.

Runs as `python3 -I -B`, with Python 3.9 or later and its standard library only.
"""

from __future__ import annotations

import json
import math
import re
import shlex
import sys
from pathlib import Path
from typing import Any, Callable, Dict, List, NamedTuple, Optional

# -I leaves the script's own folder out.
sys.path.insert(0, str(Path(__file__).resolve().parent))

from pr_ready_types import (  # noqa: E402
    Ask,
    AskedFinding,
    CoversHead,
    Decision,
    DecisionKind,
    NextReview,
    Pr,
    PrFacts,
    Reason,
    Review,
)

STRONGEST_FIRST: List[DecisionKind] = [
    "refuse",
    "bring_in_base",
    "review_again",
    "wait_for_checks",
    "ready",
]

# How a message in `unreadable` begins that isn't simply an error (pipeline::pr_facts writes them,
# and its tests look for these lines).
FETCH_FAILED = "could not fetch "
MERGE_NOT_REDONE = "could not redo the merge "
HAND_CHANGES_UNKNOWN = "could not tell which files were changed by hand "
FINDINGS_NOT_COMPARED = "could not compare the review "
REVIEW_NOT_COMPARABLE = "the last conductor review"

ASK_AGAIN = "run verify-and-merge again to be asked"
MOST_NAMED_FILES = 5
MOST_NAMED_FINDINGS = 3


class Outcome(NamedTuple):
    """What a rule came to."""

    decision: DecisionKind
    text: str
    # The name of the rule, when it isn't the function's.
    rule: Optional[str] = None
    # The review that follows.
    review: Optional[NextReview] = None


Rule = Callable[[PrFacts, Pr], Optional[Outcome]]


def refuse(text: str) -> Outcome:
    return Outcome("refuse", text)


def unreadable(text: str) -> Outcome:
    return Outcome("refuse", text, rule="fact_unreadable")


def why_unread(facts: PrFacts, fact: str) -> str:
    """Why `fact`, the path of a field, is null."""
    for gap in facts["unreadable"]:
        if gap["fact"] == fact:
            return gap["message"]
    return "the facts don't have it"


# --- the PR ------------------------------------------------------------------------------


def pr_open(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    if pr["state"] != "open":
        return refuse(f"PR #{pr['number']} is not open")
    if pr["draft"]:
        return refuse(f"PR #{pr['number']} is a draft")
    return None


def release_pr(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """A release branch goes into the default branch by hand."""
    if pr["release_pr"] is None:
        why = why_unread(facts, "pr.release_pr")
        return unreadable(f"could not resolve the default branch: {why}")
    if pr["release_pr"]:
        return refuse(
            f"{pr['head_branch']} -> {pr['base']} PRs are rebase-merged by hand, then finish.sh"
        )
    return None


def verify_recipe(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """verify-acceptance needs the repo's recipe. A PR older than the recipe gets it with its base
    (#3780)."""
    recipe, path, base = facts["verify_recipe"], facts["verify_recipe_path"], f"origin/{pr['base']}"
    if recipe is None:
        why = why_unread(facts, "verify_recipe")
        if why.startswith(FETCH_FAILED):
            error = why[len(f"{FETCH_FAILED}{base}: ") :]
            return unreadable(f"could not fetch {base} to look for {path}: {error}")
        return unreadable(f"could not look for {path}: {why}")
    if recipe == "missing":
        return refuse(f"no {path}; add one (see docs/workflow/verify-and-merge.md)")
    if recipe == "arrives_with_base":
        if facts["request"]["dry_run"]:
            # The branch is behind, which is no error.
            return Outcome(
                "refuse",
                f"{base} has {path} but the branch doesn't; update the branch first "
                "(dry run: not merging it in)",
                rule="base_contained",
            )
        if not facts["request"]["defer_base"]:
            return Outcome(
                "bring_in_base", f"no {path} on the branch; merging {base} brings it in"
            )
    return None


def head_pushed(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    local = facts["local_head"]
    if local is None:
        why = why_unread(facts, "local_head")
        return unreadable(f"could not read the commit checked out here: {why}")
    if local != pr["head"]:
        return refuse(head_not_pushed(facts, pr, local))
    return None


def head_not_pushed(facts: PrFacts, pr: Pr, local: str) -> str:
    """The refusal of a branch that isn't the PR head (#4766). With `local_ahead` it names the
    commits the PR lacks and a next step that can succeed; without it (an older conductor, or git
    couldn't tell) it is the old text. Every form keeps "is not the PR head": the queue reads it."""
    head = short(pr["head"])
    text = f"local branch ({short(local)}) is not the PR head ({head})"
    ahead = facts.get("local_ahead")
    if not ahead:
        return f"{text}; pull or push first"
    listed = ", ".join(f"{short(c['sha'])} {one_line(c['subject'])}" for c in ahead["commits"])
    more = ahead["ahead"] - len(ahead["commits"])
    if more > 0:
        listed += f" and {more} more"
    count = ahead["ahead"]
    commits = f"{count} commit{'' if count == 1 else 's'}"
    if ahead["behind"] > 0:
        behind = ahead["behind"]
        theirs = f"{behind} commit{'' if behind == 1 else 's'}"
        if count == 0:
            return (
                f"{text}: it lacks {theirs} of PR #{pr['number']}; pull them "
                f"(`git merge --ff-only {head}`) in the worktree, then retry"
            )
        return (
            f"{text}: they diverged, the branch has {commits} the PR lacks ({listed}) and lacks "
            f"{theirs} of PR #{pr['number']}; reset the worktree to the PR head "
            f"(`git reset --hard {head}`), or rebase the commits on it by hand and push them, "
            "then retry"
        )
    return (
        f"{text}: it has {commits} that PR #{pr['number']} lacks ({listed}); push them "
        f"(`git push origin HEAD:{shlex.quote(pr['head_branch'])}`) or drop them (`git reset --hard {head}`) "
        "in the worktree, then retry"
    )


def one_line(text: str) -> str:
    """A commit subject on one line, cut to a length a refusal can carry."""
    text = " ".join(str(text).split())
    return text if len(text) <= 80 else text[:80] + "…"


# --- the review --------------------------------------------------------------------------


def review_present(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    if facts["review"] is not None:
        return None
    if any(gap["fact"] == "review" for gap in facts["unreadable"]):
        why = why_unread(facts, "review")
        return unreadable(f"could not read the reviews of PR #{pr['number']}: {why}")
    return refuse(f"no conductor review by a trusted author on PR #{pr['number']}")


def review_covers_head(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """The review is on the head. With auto_rereview, what came after it is reviewed first: as after
    any merge of the base when it is only that (#3452), else since the reviewed commit (#3610).

    An acceptance of the review's findings also covers plain merges of the base: a new review would
    raise the accepted findings again (#3853).
    """
    review = facts["review"]
    if review is None or review["commit"] == pr["head"]:
        return None
    commit, head, base = short(review["commit"]), short(pr["head"]), pr["base"]
    late = f"last conductor review ({commit}) predates head {head}"
    accepted, auto = facts["acceptance"] is not None, facts["request"]["auto_rereview"]
    if not accepted and not auto:
        return refuse(late)
    covers = review["covers_head"]
    step = next_step(facts, review)
    if covers is None:
        why = why_unread(facts, "review.covers_head")
        if why.startswith(REVIEW_NOT_COMPARABLE):
            return refuse(why)
        if step is None and not why.startswith(HAND_CHANGES_UNKNOWN):
            return unreadable(why)
    elif covers["kind"] == "not_an_ancestor":
        return refuse(f"{late} and is not an ancestor of it (branch rebased or force-pushed?)")
    elif covers["kind"] == "plain_base_merges" and accepted:
        return None
    if step is None:
        return refuse(
            f"the review findings were accepted at {commit}, and head {head} has changes since "
            f"then that are not a plain merge of {base}; run iterate-pr"
        )
    if step == "as_after_a_base_merge":
        return Outcome(
            "bring_in_base",
            f"head {head} differs from the last review ({commit}) only by merges of {base}; "
            "re-reviewing with iterate-pr",
            review=FULL_REVIEW,
        )
    reviewed = review["commit"]
    if reviewed is None:
        # Not reached: such a review can't be compared with the head, which is answered above.
        return unreadable("the last conductor review has no commit id")
    blocking = not review["overall_approved"]
    had = ", which had blocking findings" if blocking else ""
    if covers is not None and covers["kind"] == "new_commits":
        since: NextReview = {"kind": "incremental", "since": reviewed}
        text = f"head {head} has {covers['count']} commit(s) since the last review ({commit}){had}"
        if not blocking:
            text += "; running an incremental review-pr"
    else:
        # The review leaves out the base's own files (#4487).
        since = {"kind": "resolution", "since": reviewed}
        text = (
            f"head {head} has merges of {base} since the last review ({commit}){had}, and one was "
            "changed by hand"
        )
    if blocking:
        text += f"; running review-pr (scope {since['kind']}), which checks whether each is fixed"
    return Outcome("review_again", text, review=since)


def review_complete(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """Every reviewer that should have run did (#3665)."""
    review = facts["review"]
    if review is None or not review["incomplete"]:
        return None
    return refuse(
        f"last conductor review ({short(review['commit'])}) is incomplete (a reviewer that should "
        "have run didn't); re-run review-pr"
    )


def review_all_clear(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """The review is All Clear, or a person accepted its findings at the review stop (#3853).

    Some findings wait for something else. New commits can answer a finding, so the review
    that follows decides, when it can check each one (#3870). And a removed or flipped test needs a
    person: a reply on the PR gets the whole PR reviewed again (#4141), and without one the merge
    gate asks (#4301). The gate also asks about a finding a person accepted before a file it is
    about changed (#4520). While no such file changes, the review doesn't block on it at all.
    """
    review = facts["review"]
    if review is None or review["incomplete"] or review["overall_approved"]:
        return None
    why = why_unread(facts, "acceptance")
    if why.startswith(FINDINGS_NOT_COMPARED):
        return unreadable(why)
    commit, head, base = short(review["commit"]), short(pr["head"]), pr["base"]
    step = next_step(facts, review)
    gap = facts["acceptance_gap"] or "not accepted"
    if facts["acceptance"] is not None:
        if step is None:
            return None
        gap = (
            f"the acceptance at {commit} doesn't cover the later changes in head {head}, which are "
            f"not a plain merge of {base}"
        )
    not_clear = (
        f"last conductor review ({commit}) is not All Clear, and its findings are not accepted: "
        f"{gap}"
    )
    listed = blocking_list(review)
    if step == "review_again":
        why_not = not_carryable(review)
        return refuse(f"{not_clear}; {why_not}") if why_not else None
    if step == "as_after_a_base_merge":
        return refuse(
            f"{not_clear}; head {head} differs from it only by plain merges of {base}, which "
            "answer none of its findings: push the fix in a commit of its own, or accept the "
            f"findings at iterate-pr's review stop{listed}"
        )
    people = answered_by(facts, pr, review)
    if people:
        return Outcome(
            "review_again",
            f"the last review ({commit}) is blocked only by sign-off findings (removed or flipped "
            f"tests), and {', '.join(people)} replied on the PR naming each test file since; "
            "running a full review-pr",
            review=FULL_REVIEW,
        )
    if gate_asks_about_findings(facts, pr, review):
        return None
    return refuse(f"{not_clear}{listed}")


# --- the changes to the review pipeline --------------------------------------------------


def pipeline_sign_off(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """A PR that changes the pipeline that reviewed it needs a person: an approval on GitHub,
    `queue approve`, or an answer at the merge gate (#3496, #3846).

    `queue approve` is about the PR as it was reviewed, so not about later commits (#3610). An answer
    at the gate is about its head and the merges of the base after it, unless one of them has a
    review-pipeline file that was changed by hand.
    """
    review, request = facts["review"], facts["request"]
    if review is None:
        return None
    on_github, can_ask = facts["github_approval"] is not None, may_ask(facts)
    if review["approval_withheld"] and not (on_github or request["signed_off"] or can_ask):
        return refuse(
            "review pipeline changed; a person must approve, or re-run with confirm=true"
        )
    if next_step(facts, review) == "review_again":
        covers = review["covers_head"]
        if covers is None:
            return refuse(f"{why_unread(facts, 'review.covers_head')}; run iterate-pr")
        files = pipeline_files_of(covers)
        if files and not on_github and not request["confirm"]:
            changed = f"review pipeline changed in commits after the last review ({first(files)})"
            if not request["ask_sign_off"]:
                return refuse(f"{changed}; a person must approve, or re-run with confirm=true")
            if request["signed_off"]:
                return refuse(f"{changed}, which the sign-off doesn't cover; {ASK_AGAIN}")
    if on_github or request["signed_off"] or not can_ask:
        return None
    if facts["pipeline_files"] is None:
        why = why_unread(facts, "pipeline_files")
        return unreadable(
            f"could not list the review-pipeline files PR #{pr['number']} changes: {why}"
        )
    if request["after_gate"] and pipeline_question(facts):
        return gate_sign_off_covers_head(facts, pr)
    return None


def gate_sign_off_covers_head(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """Nobody can be asked any more, so these texts don't ask for an approval."""
    answer, head, base = facts["gate_sign_off"], short(pr["head"]), pr["base"]
    if answer is None:
        return refuse(
            f"head {head} needs a sign-off for the review pipeline, and nobody was asked to sign "
            f"that off before the merge; {ASK_AGAIN}"
        )
    signed, covers = short(answer["commit"]), answer["covers_head"]
    if covers is None:
        why = why_unread(facts, "gate_sign_off.covers_head")
        if why.startswith((MERGE_NOT_REDONE, HAND_CHANGES_UNKNOWN)):
            return refuse(f"{why}, so the sign-off for {signed} may not cover it; {ASK_AGAIN}")
        return unreadable(f"could not check the head against the sign-off: {why}")
    if covers["kind"] in ("new_commits", "not_an_ancestor"):
        return refuse(
            f"the sign-off was given for {signed}, and head {head} has more than merges of {base} "
            f"since then; {ASK_AGAIN}"
        )
    files = pipeline_files_of(covers)
    if files:
        return refuse(
            f"a merge of {base} changed review-pipeline files by hand ({first(files)}), which the "
            f"sign-off for {signed} doesn't cover; {ASK_AGAIN}"
        )
    return None


# --- the checks and the base -------------------------------------------------------------


def required_checks(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """None fails and none still runs. One that an infrastructure error failed gets a rerun, so it
    counts as running (#4304). A PR without any passes: some repos run no CI (#3782)."""
    checks = facts["checks"]
    if checks is None:
        why = why_unread(facts, "checks")
        return unreadable(f"could not read required checks for PR #{pr['number']}: {why}")
    if checks["kind"] == "none_expected":
        return None
    failed = checks["failed"]
    if any(check["infrastructure_error"] is not True for check in failed):
        names = ", ".join(check["name"] for check in failed)
        return refuse(f"required check failing: {names}")
    pending = checks["running"] + [check["name"] for check in failed]
    review = facts["review"]
    if not pending or review is None:
        return None
    if next_step(facts, review) or answered_by(facts, pr, review):
        # The wait after the new review covers them.
        return None
    if facts["request"]["wait_for_checks"] or failed:
        how = reviewed_how(facts, pr, review)
        return Outcome(
            "wait_for_checks",
            f"PR #{pr['number']} is {how}; waiting for required checks: {', '.join(pending)}",
        )
    return refuse(f"required checks still running: {', '.join(pending)}")


def base_contained(facts: PrFacts, pr: Pr) -> Optional[Outcome]:
    """The branch has all of its base. Otherwise the base is merged in first, and with auto_rereview
    an agent resolves a conflict (#3869), also when a person accepted findings: a new review follows,
    and an acceptance holds while the finding's file stays the same (#4655). With defer_base
    merge-prepared does that later (#3855).
    """
    base, request, name = facts["base"], facts["request"], pr["base"]
    review = facts["review"]
    accepted = (
        facts["acceptance"] is not None
        and review is not None
        and next_step(facts, review) is None
    )
    agent_resolves = request["auto_rereview"] and not request["dry_run"]
    hint = "; run rebase-and-fix"
    # GitHub's report can lag behind a push, so where a merge is tried, that decides.
    reported = pr["mergeable"] == "conflicting" and not request["defer_base"]
    report = f"PR #{pr['number']} has merge conflicts with {name}"
    if reported and not agent_resolves:
        return refuse(f"{report}{hint}")
    if base is None:
        why = why_unread(facts, "base")
        if why.startswith(FETCH_FAILED):
            return unreadable(why)
        # An old git can't compare them, but it can merge.
    elif base["kind"] == "contained":
        return refuse(f"{report}{hint}") if reported else None
    if request["defer_base"]:
        return None
    if request["dry_run"]:
        return refuse(f"branch does not contain origin/{name} (dry run: not merging it in)")
    conflicts = base is not None and base["kind"] == "conflicts"
    if conflicts and not agent_resolves:
        return refuse(f"branch conflicts with {name}{hint}")
    following = None if accepted and not conflicts else review_after_merge(facts, pr)
    return Outcome("bring_in_base", f"origin/{name} is not in the branch", review=following)


RULES: List[Rule] = [
    pr_open,
    release_pr,
    verify_recipe,
    head_pushed,
    review_present,
    review_covers_head,
    review_complete,
    review_all_clear,
    pipeline_sign_off,
    required_checks,
    base_contained,
]


def decide(facts: PrFacts) -> Decision:
    pr = facts["pr"]
    if pr is None:
        # Every other fact is about it.
        text = f"could not read the PR: {why_unread(facts, 'pr')}"
        return {"decision": "refuse", "reasons": [{"rule": "fact_unreadable", "text": text}]}
    outcomes: List[Outcome] = []
    for rule in RULES:
        outcome = rule(facts, pr)
        if outcome:
            outcomes.append(outcome._replace(rule=outcome.rule or rule.__name__))
    kinds: List[DecisionKind] = [outcome.decision for outcome in outcomes]
    kinds.append("ready")
    kind = min(kinds, key=STRONGEST_FIRST.index)
    winners = [outcome for outcome in outcomes if outcome.decision == kind]
    reasons: List[Reason] = [{"rule": o.rule or "", "text": o.text} for o in winners]
    review = facts["review"]
    if kind == "ready" and review is not None:
        text = reviewed_how(facts, pr, review)
        reasons = [{"rule": review_all_clear.__name__, "text": text}]
    decision: Decision = {"decision": kind, "reasons": reasons, "ask": questions(facts, pr)}
    if kind in ("bring_in_base", "review_again"):
        # base_contained is the last rule, and knows best what a merge needs.
        reviews = [outcome.review for outcome in winners if outcome.review]
        decision["review"] = reviews[-1] if reviews else None
    if review is not None and fix_round(facts, pr, review, decision["ask"]):
        decision["fix_round"] = True
    return decision


def fix_round(facts: PrFacts, pr: Pr, review: Review, ask: List[Ask]) -> bool:
    """prepare-merge's one iterate-pr round (#4655): the review is of the head itself, isn't All
    Clear, and has blocking findings nobody accepted, and the gate won't ask a person about any of
    them: an agent must not rewrite what a person decides about."""
    covers = review["covers_head"]
    if covers is None or covers["kind"] != "exact" or not review["blocking_findings"]:
        return False
    if not findings_block(facts, pr, review):
        return False
    return not any(question["kind"] in ("removed_test", "accepted_finding") for question in ask)


# --- what follows, and what the gate asks ------------------------------------------------

# The largest line the decision's types hold (a u32 in Rust).
MAX_LINE = 2**32 - 1

FULL_REVIEW: NextReview = {"kind": "full"}


def next_step(facts: PrFacts, review: Review) -> Optional[str]:
    """What auto_rereview does about commits after the review: `review_again`, or
    `as_after_a_base_merge` when they are only merges of the base. None without such commits, when
    an acceptance covers them, and when it can do nothing."""
    covers, accepted = review["covers_head"], facts["acceptance"] is not None
    if not facts["request"]["auto_rereview"]:
        return None
    findings_open = not review["overall_approved"] and not review["incomplete"]
    if covers is None:
        why = why_unread(facts, "review.covers_head")
        if not why.startswith((MERGE_NOT_REDONE, HAND_CHANGES_UNKNOWN)):
            return None
        # They are merges of the base. Whether one was changed by hand matters only when that can
        # answer a finding.
        if not findings_open:
            return "as_after_a_base_merge"
        return "review_again" if why.startswith(HAND_CHANGES_UNKNOWN) else None
    if covers["kind"] == "new_commits":
        return "review_again"
    if covers["kind"] == "hand_changed_base_merges":
        return "review_again" if findings_open else "as_after_a_base_merge"
    if covers["kind"] == "plain_base_merges" and not accepted:
        return "as_after_a_base_merge"
    return None


def review_after_merge(facts: PrFacts, pr: Pr) -> NextReview:
    """The review of an agent's resolution covers what changed since the last review too, when that
    one's commit is in the branch (#4211)."""
    review = facts["review"]
    if review is None:
        return {"kind": "resolution", "since": pr["head"]}
    if answered_by(facts, pr, review):
        return FULL_REVIEW
    covers = review["covers_head"]
    in_branch = next_step(facts, review) is not None or (
        covers is not None and covers["kind"] != "not_an_ancestor"
    )
    reviewed = review["commit"]
    since = reviewed if in_branch and reviewed is not None else pr["head"]
    return {"kind": "resolution", "since": since}


def answered_by(facts: PrFacts, pr: Pr, review: Review) -> List[str]:
    """The people whose replies to the removed-test findings get the PR reviewed again. One round
    only: a reply counts when it is newer than the review."""
    request = facts["request"]
    if not request["auto_rereview"] or request["dry_run"] or not findings_block(facts, pr, review):
        return []
    return facts["answered_by"] or []


def findings_block(facts: PrFacts, pr: Pr, review: Review) -> bool:
    """A complete review of the head itself isn't All Clear, and nobody accepted its findings."""
    return (
        review["commit"] == pr["head"]
        and not review["overall_approved"]
        and not review["incomplete"]
        and facts["acceptance"] is None
    )


def gate_asks_about_findings(facts: PrFacts, pr: Pr, review: Review) -> bool:
    request = facts["request"]
    return (
        request["ask_sign_off"]
        and not request["after_gate"]
        and findings_block(facts, pr, review)
        and bool(finding_questions(facts, review))
        and not answered_by(facts, pr, review)
    )


def may_ask(facts: PrFacts) -> bool:
    return facts["request"]["confirm"] or facts["request"]["ask_sign_off"]


def pipeline_question(facts: PrFacts) -> Optional[Ask]:
    """A review that the changed pipeline wrote may not say so itself, so the PR's files count
    too."""
    review = facts["review"]
    if review is None or facts["github_approval"] or facts["request"]["signed_off"]:
        return None
    withheld, files = review["approval_withheld"], facts["pipeline_files"] or []
    if not may_ask(facts) or not (withheld or files):
        return None
    return {"kind": "pipeline_change", "files": [] if withheld == "unchecked" else files}


def questions(facts: PrFacts, pr: Pr) -> List[Ask]:
    """What the merge gate asks a person. After the gate it says what was asked about."""
    question, review = pipeline_question(facts), facts["review"]
    asked: List[Ask] = [question] if question else []
    if review is not None and gate_asks_about_findings(facts, pr, review):
        asked += finding_questions(facts, review)
    return asked


def finding_questions(facts: PrFacts, review: Review) -> List[Ask]:
    """A question about each blocking finding: a removed or flipped test (#4301), or a finding whose
    acceptance ended because a file it is about changed (#4520). None at all when a finding is
    neither, since that one has to be fixed or accepted first."""
    earlier, ended = facts["earlier_acceptances"], facts["ended_acceptances"]
    asked: List[Ask] = []
    for number, finding in enumerate(review["blocking_findings"]):
        accepted = ended[number] if number < len(ended) else None
        if is_test(finding):
            asked.append(
                {
                    "kind": "removed_test",
                    "finding": asked_finding(finding),
                    "earlier": earlier[number] if number < len(earlier) else None,
                }
            )
        elif accepted is not None:
            asked.append(
                {
                    "kind": "accepted_finding",
                    "finding": asked_finding(finding),
                    "earlier": accepted,
                }
            )
        else:
            return []
    return asked


# --- the findings ------------------------------------------------------------------------


def text_of(finding: Dict[str, Any], key: str, default: str = "") -> str:
    value = finding.get(key)
    if value is None or value is False:
        value = default
    return (value if isinstance(value, str) else json.dumps(value)).strip()


def line_of(finding: Dict[str, Any]) -> Optional[int]:
    """The line the finding names; None when it names none."""
    value = finding.get("line")
    if isinstance(value, bool):
        return None
    try:
        line = math.floor(float(value or 0))
    except (TypeError, ValueError, OverflowError):
        return None
    return line if 0 < line <= MAX_LINE else None


def asked_finding(finding: Dict[str, Any]) -> AskedFinding:
    """As `finding_key` in lib-findings.sh, which the gate's record is compared by."""
    return {
        "reviewer": text_of(finding, "reviewer"),
        "file": text_of(finding, "file"),
        "line": line_of(finding),
        "severity": text_of(finding, "severity", "warning"),
        "message": text_of(finding, "message", text_of(finding, "title")),
    }


def is_test(finding: Any) -> bool:
    """The finding is about a removed or flipped test, and names its file (#3986)."""
    return (
        isinstance(finding, dict)
        and finding.get("sign_off") is True
        and bool(text_of(finding, "file"))
    )


def not_carryable(review: Review) -> Optional[str]:
    """Why a review of the new commits can't check the last review's findings: it carries over only
    those with a file, from readable data (#3587)."""
    findings = review["blocking_findings"]
    if review["data"] != "readable":
        return (
            "its data payload can't be read, so a re-review of the new commits couldn't check its "
            "findings; re-run review-pr"
        )
    if not findings:
        return (
            "its data lists no blocking findings, so a re-review of the new commits couldn't check "
            "what kept it from All Clear; re-run review-pr"
        )
    if not all(isinstance(f, dict) and text_of(f, "file") for f in findings):
        return (
            "its blocking findings include one with no file (a reviewer that failed?), which a "
            f"re-review of the new commits can't check; re-run review-pr{blocking_list(review)}"
        )
    return None


def blocking_list(review: Review) -> str:
    """The first blocking findings as `reviewer file:line`. Never their messages: one could say
    "a person must approve", which the queue reads as a request (#3870)."""

    def part(finding: Dict[str, Any], key: str, default: str) -> str:
        return re.sub(r"\s+", " ", text_of(finding, key, default))[:100]

    findings = [f for f in review["blocking_findings"] if isinstance(f, dict)]
    if not findings:
        return ""
    named = []
    for finding in findings[:MOST_NAMED_FINDINGS]:
        place = part(finding, "file", "") or "(no file)"
        line = line_of(finding)
        if line is not None and place != "(no file)":
            place += f":{line}"
        named.append(f"{part(finding, 'reviewer', 'reviewer')} {place}")
    more = len(findings) - len(named)
    return f"; blocking: {', '.join(named)}" + (f", +{more} more" if more else "")


# --- wording -----------------------------------------------------------------------------


def short(commit: Optional[str]) -> str:
    return (commit or "")[:7]


def first(files: List[str]) -> str:
    return ", ".join(files[:MOST_NAMED_FILES])


def pipeline_files_of(covers: CoversHead) -> List[str]:
    if covers["kind"] == "new_commits" or covers["kind"] == "hand_changed_base_merges":
        return covers["pipeline_files"]
    return []


def reviewed_how(facts: PrFacts, pr: Pr, review: Review) -> str:
    acceptance = facts["acceptance"]
    how = f"reviewed on {short(pr['head'])}"
    if acceptance is not None:
        by = acceptance["by"]
        how = f"reviewed on {short(review['commit'])}, its findings accepted by {by}"
    if gate_asks_about_findings(facts, pr, review):
        kinds = [question["kind"] for question in finding_questions(facts, review)]
        tests, accepted = kinds.count("removed_test"), kinds.count("accepted_finding")
        parts = [f"{tests} removed or flipped test finding(s)"] if tests else []
        if accepted:
            parts.append(f"{accepted} finding(s) accepted before the code changed")
        how += f", a person is asked about {' and '.join(parts)} before the merge"
    return how


if __name__ == "__main__":
    print(json.dumps(decide(json.loads(sys.stdin.buffer.read()))))
