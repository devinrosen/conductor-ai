#!/usr/bin/env python3
"""The tests of the merge check's rules, pr-ready-rules.py (#4126).

Each test changes one or two facts of a PR that is ready to merge, and starts no process.
test-pr-ready-rules.sh runs this file; the script around the rules has its tests in
test-verify-and-merge-ready.sh and test-verify-and-merge-ready-gate.sh.
"""

from __future__ import annotations

import copy
import importlib.util
import sys
import unittest
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional

SCRIPTS = Path(__file__).resolve().parent.parent / "scripts"

sys.dont_write_bytecode = True
_spec = importlib.util.spec_from_file_location("pr_ready_rules", SCRIPTS / "pr-ready-rules.py")
assert _spec is not None and _spec.loader is not None
rules: Any = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(rules)

Json = Dict[str, Any]

HEAD = "a" * 40
OLD = "b" * 40
SIGNED = "c" * 40
APPROVAL = "a person must approve"


def facts(**changes: Any) -> Json:
    """The facts of a ready PR. A key such as `review__commit` changes a field inside `review`."""
    document: Json = {
        "pr": {
            "number": 7,
            "title": "feat: x",
            "url": "https://github.com/o/r/pull/7",
            "state": "open",
            "draft": False,
            "base": "main",
            "head": HEAD,
            "head_branch": "feat/x",
            "release_pr": False,
            "linked_issues": [3],
            "mergeable": "mergeable",
        },
        "local_head": HEAD,
        "verify_recipe": "present",
        "verify_recipe_path": ".conductor/verify-recipe.md",
        "review": {
            "id": 11,
            "commit": HEAD,
            "covers_head": {"kind": "exact"},
            "overall_approved": True,
            "incomplete": False,
            "data": "readable",
            "blocking_findings": [],
            "approval_withheld": None,
        },
        "acceptance": None,
        "acceptance_gap": None,
        "sign_off": None,
        "gate_sign_off": None,
        "github_approval": None,
        "answered_by": [],
        "earlier_acceptances": [],
        "ended_acceptances": [],
        "checks": {"kind": "reported", "passed": ["Test"], "running": [], "failed": []},
        "pipeline_files": [],
        "base": {"kind": "contained"},
        "request": {
            "confirm": False,
            "ask_sign_off": False,
            "after_gate": False,
            "signed_off": False,
            "auto_rereview": True,
            "wait_for_checks": True,
            "defer_base": False,
            "after_conflict": False,
            "dry_run": False,
        },
        "unreadable": [],
    }
    for path, value in changes.items():
        target = document
        *parents, last = path.split("__")
        for parent in parents:
            target = target[parent]
        assert last in target, path
        target[last] = value
    return document


def missing(fact: str, message: str, **changes: Any) -> Json:
    """The facts with `fact` null, since it couldn't be read."""
    document = facts(**changes)
    target = document
    *parents, last = fact.split(".")
    for parent in parents:
        target = target[parent]
    assert last in target, fact
    target[last] = None
    document["unreadable"].append({"fact": fact, "message": message})
    return document


def finding(file: str = "src/a.rs", **changes: Any) -> Json:
    return {
        "reviewer": "review-security",
        "file": file,
        "line": 4,
        "severity": "critical",
        "message": "unsafe",
        **changes,
    }


def removed_test(file: str = "tests/a.rs") -> Json:
    return finding(file, reviewer="review-tests", message="removes t", sign_off=True)


def blocked(findings: Optional[List[Any]] = None, **changes: Any) -> Json:
    """A review with these blocking findings, one by default."""
    return facts(
        **{
            "review__overall_approved": False,
            "review__blocking_findings": [finding()] if findings is None else findings,
            "acceptance_gap": "no approval at the review stop",
            **changes,
        }
    )


def accepted(commit: str = HEAD) -> Json:
    return {"at": "2026-01-02T01:00:00Z", "by": "devin", "commit": commit, "covers_head": None}


def failed(name: str, infrastructure_error: Optional[bool]) -> Json:
    return {"name": name, "infrastructure_error": infrastructure_error}


EXACT: Json = {"kind": "exact"}
NEW_COMMITS: Json = {"kind": "new_commits", "count": 2, "pipeline_files": []}
PLAIN: Json = {"kind": "plain_base_merges"}
BY_HAND: Json = {"kind": "hand_changed_base_merges", "files": ["src/a.rs"], "pipeline_files": []}
REBASED: Json = {"kind": "not_an_ancestor"}


def stale(covers: Optional[Json], **changes: Any) -> Json:
    return {"review__commit": OLD, "review__covers_head": covers, **changes}


class RulesTest(unittest.TestCase):
    def decide(self, document: Json) -> Json:
        decision: Json = rules.decide(document)
        return decision

    def check(self, document: Json, decision: str, rule: str, *texts: str) -> Json:
        got = self.decide(document)
        self.assertEqual(got["decision"], decision, got)
        first = got["reasons"][0]
        self.assertEqual(first["rule"], rule, got)
        for text in texts:
            self.assertIn(text, first["text"])
        return got

    def refuses(self, document: Json, rule: str, *texts: str) -> Json:
        return self.check(document, "refuse", rule, *texts)

    def ready(self, document: Json, *texts: str) -> Json:
        return self.check(document, "ready", "review_all_clear", *texts)


class ThePr(RulesTest):
    def test_a_reviewed_pr_with_green_checks_is_ready(self) -> None:
        got = self.ready(facts(), "reviewed on aaaaaaa")
        self.assertEqual(got["ask"], [])
        self.assertNotIn("review", got)

    def test_a_pr_that_cannot_be_read_refuses(self) -> None:
        self.refuses(missing("pr", "HTTP 502"), "fact_unreadable", "could not read the PR: HTTP 502")

    def test_a_closed_or_merged_pr_refuses(self) -> None:
        for state in ("closed", "merged"):
            self.refuses(facts(pr__state=state), "pr_open", "PR #7 is not open")

    def test_a_draft_refuses(self) -> None:
        self.refuses(facts(pr__draft=True), "pr_open", "PR #7 is a draft")

    def test_a_release_pr_is_merged_by_hand(self) -> None:
        self.refuses(
            facts(pr__release_pr=True, pr__head_branch="release/1.0.0"),
            "release_pr",
            "release/1.0.0 -> main PRs are rebase-merged by hand, then finish.sh",
        )

    def test_an_unknown_default_branch_refuses(self) -> None:
        self.refuses(
            missing("pr.release_pr", "HTTP 502"),
            "fact_unreadable",
            "could not resolve the default branch",
        )

    def test_a_head_that_is_not_pushed_refuses(self) -> None:
        self.refuses(
            facts(local_head=OLD),
            "head_pushed",
            "local branch (bbbbbbb) is not the PR head (aaaaaaa); pull or push first",
        )
        self.refuses(
            missing("local_head", "no HEAD"),
            "fact_unreadable",
            "could not read the commit checked out here: no HEAD",
        )

    def test_a_branch_ahead_names_its_commits_and_how_to_push_or_drop_them_4766(self) -> None:
        """#4766: the refusal said only "pull or push first", and named no commit."""
        document = facts(local_head=OLD)
        document["local_ahead"] = {
            "commits": [{"sha": OLD, "subject": "fix: the failed criterion"}],
            "ahead": 1,
            "behind": 0,
        }
        self.refuses(
            document,
            "head_pushed",
            "local branch (bbbbbbb) is not the PR head (aaaaaaa): it has 1 commit that PR #7 "
            "lacks (bbbbbbb fix: the failed criterion); push them "
            "(`git push origin HEAD:feat/x`) or drop them (`git reset --hard aaaaaaa`) in the "
            "worktree, then retry",
        )
        document["local_ahead"]["ahead"] = 12
        self.refuses(document, "head_pushed", "12 commits", "fix: the failed criterion and 11 more")

    def test_a_branch_name_with_shell_characters_is_quoted_in_the_push_advice_4766(self) -> None:
        document = facts(local_head=OLD)
        document["pr"]["head_branch"] = "feat/x;touch$IFS/tmp/y"
        document["local_ahead"] = {
            "commits": [{"sha": OLD, "subject": "fix: the failed criterion"}],
            "ahead": 1,
            "behind": 0,
        }
        self.refuses(
            document,
            "head_pushed",
            "(`git push origin HEAD:'feat/x;touch$IFS/tmp/y'`)",
        )

    def test_a_diverged_branch_names_both_sides_4766(self) -> None:
        document = facts(local_head=OLD)
        document["local_ahead"] = {
            "commits": [{"sha": OLD, "subject": "a hand commit"}],
            "ahead": 1,
            "behind": 2,
        }
        self.refuses(
            document,
            "head_pushed",
            "is not the PR head (aaaaaaa): they diverged, the branch has 1 commit the PR lacks "
            "(bbbbbbb a hand commit) and lacks 2 commits of PR #7",
            "`git reset --hard aaaaaaa`",
        )

    def test_without_local_ahead_the_refusal_keeps_its_old_text(self) -> None:
        document = facts(local_head=OLD)
        document["local_ahead"] = None
        self.refuses(
            document,
            "head_pushed",
            "local branch (bbbbbbb) is not the PR head (aaaaaaa); pull or push first",
        )


class TheVerifyRecipe(RulesTest):
    def test_a_repo_without_one_refuses_and_names_the_path(self) -> None:
        self.refuses(
            facts(verify_recipe="missing", verify_recipe_path="docs/v.md"),
            "verify_recipe",
            "no docs/v.md; add one (see docs/workflow/verify-and-merge.md)",
        )

    def test_a_recipe_only_the_base_has_comes_with_it_3780(self) -> None:
        """#3780: a PR older than the recipe was refused."""
        behind: Json = {"verify_recipe": "arrives_with_base", "base": {"kind": "behind"}}
        got = self.check(
            facts(**behind), "bring_in_base", "verify_recipe", "merging origin/main brings it in"
        )
        self.assertEqual([r["rule"] for r in got["reasons"]], ["verify_recipe", "base_contained"])
        self.refuses(
            facts(**behind, request__dry_run=True),
            "base_contained",
            "origin/main has .conductor/verify-recipe.md but the branch doesn't",
        )
        self.ready(facts(**behind, request__defer_base=True))

    def test_a_recipe_nobody_could_look_for_refuses(self) -> None:
        self.refuses(
            missing("verify_recipe", "could not fetch origin/main: no route"),
            "fact_unreadable",
            "could not fetch origin/main to look for .conductor/verify-recipe.md: no route",
        )
        self.refuses(
            missing("verify_recipe", "bad object"),
            "fact_unreadable",
            "could not look for .conductor/verify-recipe.md: bad object",
        )


class TheReviewedCommit(RulesTest):
    def test_a_pr_without_a_review_refuses(self) -> None:
        self.refuses(
            facts(review=None), "review_present", "no conductor review by a trusted author on PR #7"
        )
        self.refuses(
            missing("review", "HTTP 502"),
            "fact_unreadable",
            "could not read the reviews of PR #7: HTTP 502",
        )

    def test_without_auto_rereview_an_older_review_refuses(self) -> None:
        reviews: List[Callable[..., Json]] = [facts, blocked]
        for covers in (NEW_COMMITS, PLAIN, BY_HAND, REBASED):
            for review in reviews:
                self.refuses(
                    review(**stale(covers), request__auto_rereview=False),
                    "review_covers_head",
                    "last conductor review (bbbbbbb) predates head aaaaaaa",
                )

    def test_new_commits_get_an_incremental_review(self) -> None:
        got = self.check(
            facts(**stale(NEW_COMMITS)),
            "review_again",
            "review_covers_head",
            "head aaaaaaa has 2 commit(s) since the last review (bbbbbbb); "
            "running an incremental review-pr",
        )
        self.assertEqual(got["review"], {"kind": "incremental", "since": OLD})

    def test_new_commits_after_blocking_findings_are_reviewed_too(self) -> None:
        got = self.check(
            blocked(**stale(NEW_COMMITS)),
            "review_again",
            "review_covers_head",
            "which had blocking findings; running review-pr (scope incremental)",
        )
        self.assertEqual(got["review"], {"kind": "incremental", "since": OLD})

    def test_plain_merges_of_the_base_are_reviewed_as_after_one(self) -> None:
        self.check(
            facts(**stale(PLAIN)),
            "bring_in_base",
            "review_covers_head",
            "head aaaaaaa differs from the last review (bbbbbbb) only by merges of main; "
            "re-reviewing with iterate-pr",
        )

    def test_a_merge_changed_by_hand_can_answer_a_finding(self) -> None:
        got = self.check(
            blocked(**stale(BY_HAND)),
            "review_again",
            "review_covers_head",
            "which had blocking findings",
            "was changed by hand",
            "(scope resolution)",
        )
        self.assertEqual(got["review"], {"kind": "resolution", "since": OLD})
        self.check(facts(**stale(BY_HAND)), "bring_in_base", "review_covers_head")

    def test_a_rebased_branch_refuses(self) -> None:
        self.refuses(
            facts(**stale(REBASED)),
            "review_covers_head",
            "predates head aaaaaaa and is not an ancestor of it (branch rebased or force-pushed?)",
        )

    def test_a_review_that_cannot_be_compared_refuses(self) -> None:
        for why in (
            "the last conductor review has no commit id, so x",
            "the last conductor review's commit bbbbbbb is not in this checkout, so x",
        ):
            self.refuses(
                missing("review.covers_head", why, review__commit=OLD), "review_covers_head", why
            )
        self.refuses(
            missing("review.covers_head", "could not list commits x", review__commit=OLD),
            "fact_unreadable",
            "could not list commits x",
        )

    def test_a_merge_nobody_could_redo_is_a_merge(self) -> None:
        for why in ("could not redo the merge x", "could not tell which files were changed by hand x"):
            self.check(
                missing("review.covers_head", why, review__commit=OLD),
                "bring_in_base",
                "review_covers_head",
            )
        open_findings: Json = {
            "review__commit": OLD,
            "review__overall_approved": False,
            "review__blocking_findings": [finding()],
        }
        self.refuses(
            missing("review.covers_head", "could not redo the merge x", **open_findings),
            "fact_unreadable",
            "could not redo the merge x",
        )
        why = "could not tell which files were changed by hand x"
        self.refuses(
            missing("review.covers_head", why, **open_findings), "pipeline_sign_off", why, "iterate-pr"
        )

    def test_an_incomplete_review_refuses(self) -> None:
        self.refuses(
            facts(review__incomplete=True),
            "review_complete",
            "last conductor review (aaaaaaa) is incomplete "
            "(a reviewer that should have run didn't); re-run review-pr",
        )
        # Nor can anyone accept its findings, or a new commit answer them.
        cases: List[Json] = [{}, stale(NEW_COMMITS)]
        for changes in cases:
            document = blocked(**changes, review__incomplete=True, acceptance_gap=None)
            self.refuses(document, "review_complete", "is incomplete")


class TheFindings(RulesTest):
    def test_blocking_findings_refuse_and_are_listed(self) -> None:
        findings = [finding(f"src/{n}.rs") for n in range(5)]
        got = self.refuses(
            blocked(findings),
            "review_all_clear",
            "last conductor review (aaaaaaa) is not All Clear, and its findings are not accepted: "
            "no approval at the review stop; blocking: review-security src/0.rs:4, "
            "review-security src/1.rs:4, review-security src/2.rs:4, +2 more",
        )
        self.assertNotIn("unsafe", got["reasons"][0]["text"])

    def test_the_list_takes_a_finding_in_any_shape(self) -> None:
        odd = ["x", {}, {"file": " a\nb ", "line": "7", "reviewer": None}, finding("c", line="?")]
        self.refuses(
            blocked(odd),
            "review_all_clear",
            "; blocking: reviewer (no file), reviewer a b:7, review-security c",
        )

    def test_a_finding_an_agent_may_fix_gets_the_fix_round_4655(self) -> None:
        got = self.refuses(blocked([finding("src/a.rs")]), "review_all_clear")
        self.assertIs(got.get("fix_round"), True)

    def test_no_fix_round_when_nothing_is_left_to_fix_4655(self) -> None:
        self.assertNotIn("fix_round", self.ready(blocked(acceptance=accepted())))
        self.assertNotIn("fix_round", self.refuses(blocked([]), "review_all_clear"))

    def test_no_fix_round_for_findings_the_gate_asks_about_4655(self) -> None:
        got = self.ready(blocked([removed_test()], earlier_acceptances=[None], request__ask_sign_off=True))
        self.assertNotIn("fix_round", got)
        # Without ask_sign_off nobody is asked, so a removed-test finding is a finding to fix.
        got = self.refuses(blocked([removed_test()]), "review_all_clear")
        self.assertIs(got.get("fix_round"), True)

    def test_accepted_findings_pass(self) -> None:
        self.ready(
            blocked(acceptance=accepted()), "reviewed on aaaaaaa, its findings accepted by devin"
        )

    def test_an_acceptance_covers_plain_merges_only(self) -> None:
        self.ready(blocked(**stale(PLAIN), acceptance=accepted(OLD)), "reviewed on bbbbbbb")
        for covers in (NEW_COMMITS, BY_HAND):
            changed = blocked(**stale(covers), acceptance=accepted(OLD))
            self.check(changed, "review_again", "review_covers_head")
            changed["request"]["auto_rereview"] = False
            self.refuses(
                changed,
                "review_covers_head",
                "the review findings were accepted at bbbbbbb, and head aaaaaaa has changes since "
                "then that are not a plain merge of main; run iterate-pr",
            )

    def test_findings_nobody_could_compare_refuse(self) -> None:
        document = blocked(acceptance_gap=None)
        why = "could not compare the review with the acceptance"
        document["unreadable"].append({"fact": "acceptance", "message": why})
        self.refuses(document, "fact_unreadable", why)

    def test_an_unreadable_acceptance_is_none(self) -> None:
        document = blocked(acceptance_gap="the database can't be read")
        document["unreadable"].append({"fact": "acceptance", "message": "locked"})
        self.refuses(document, "review_all_clear", "not accepted: the database can't be read")

    def test_plain_merges_answer_no_finding(self) -> None:
        self.refuses(
            blocked(**stale(PLAIN)),
            "review_all_clear",
            "differs from it only by plain merges of main, which answer none of its findings",
            "; blocking: review-security src/a.rs:4",
        )

    def test_findings_a_new_review_cannot_check_refuse(self) -> None:
        self.refuses(
            blocked([finding(""), finding()], **stale(NEW_COMMITS)), "review_all_clear", "one with no file"
        )
        self.refuses(
            blocked([], **stale(NEW_COMMITS)), "review_all_clear", "lists no blocking findings"
        )
        for data in ("unreadable", "missing"):
            self.refuses(
                blocked([], **stale(NEW_COMMITS), review__data=data),
                "review_all_clear",
                "its data payload can't be read",
            )

    def test_replies_to_removed_tests_get_a_full_review(self) -> None:
        answered = blocked([removed_test()], answered_by=["ana", "bo"])
        got = self.check(
            answered,
            "review_again",
            "review_all_clear",
            "blocked only by sign-off findings (removed or flipped tests), and ana, bo replied",
        )
        self.assertEqual(got["review"], {"kind": "full"})
        for setting in ("dry_run", "auto_rereview"):
            document = blocked([removed_test()], answered_by=["ana"])
            document["request"][setting] = setting == "dry_run"
            self.refuses(document, "review_all_clear", "not All Clear")

    def test_the_gate_asks_about_removed_tests(self) -> None:
        earlier = {
            "commit": OLD,
            "accepted_by": "devin",
            "accepted_at": "2026-01-01T00:00:00Z",
            "file_changed": None,
        }
        document = blocked(
            [removed_test("tests/a.rs"), removed_test("tests/b.rs")],
            earlier_acceptances=[None, earlier],
            request__ask_sign_off=True,
        )
        got = self.ready(document, "a person is asked about 2 removed or flipped test finding(s)")
        self.assertEqual([a["kind"] for a in got["ask"]], ["removed_test", "removed_test"])
        self.assertEqual([a["earlier"] for a in got["ask"]], [None, earlier])
        self.assertEqual(
            got["ask"][0]["finding"],
            {
                "reviewer": "review-tests",
                "file": "tests/a.rs",
                "line": 4,
                "severity": "critical",
                "message": "removes t",
            },
        )
        document["request"]["after_gate"] = True
        self.refuses(document, "review_all_clear", "not All Clear")

    def test_the_gate_asks_about_a_finding_whose_acceptance_ended(self) -> None:
        ended = {
            "commit": OLD,
            "accepted_by": "devin",
            "accepted_at": "2026-01-01T00:00:00Z",
            "changed_files": ["src/a.rs"],
            "diff": "-a\n+b",
        }
        document = blocked([finding()], ended_acceptances=[ended], request__ask_sign_off=True)
        got = self.ready(
            document, "a person is asked about 1 finding(s) accepted before the code changed"
        )
        self.assertEqual([a["kind"] for a in got["ask"]], ["accepted_finding"])
        self.assertEqual(got["ask"][0]["earlier"], ended)
        self.assertEqual(got["ask"][0]["finding"]["file"], "src/a.rs")

        both = blocked(
            [removed_test(), finding()],
            earlier_acceptances=[None, None],
            ended_acceptances=[None, ended],
            request__ask_sign_off=True,
        )
        got = self.ready(both, "1 removed or flipped test finding(s) and 1 finding(s) accepted")
        self.assertEqual([a["kind"] for a in got["ask"]], ["removed_test", "accepted_finding"])

        for change in ("after_gate", "ask_sign_off"):
            closed = copy.deepcopy(document)
            closed["request"][change] = change == "after_gate"
            self.refuses(closed, "review_all_clear", "not All Clear")
        beside = blocked(
            [finding(), finding("src/b.rs")],
            ended_acceptances=[ended, None],
            request__ask_sign_off=True,
        )
        self.refuses(beside, "review_all_clear", "not All Clear")

    def test_a_finding_without_a_line_is_asked_with_a_null_line(self) -> None:
        lines = [None, 0, -3, "?", True, 2**40, "7", 7.9]
        document = blocked(
            [removed_test(f"tests/{n}.rs") | {"line": line} for n, line in enumerate(lines)],
            earlier_acceptances=[None] * len(lines),
            request__ask_sign_off=True,
        )
        got = self.ready(document, "a person is asked about 8 removed or flipped test finding(s)")
        self.assertEqual(
            [a["finding"]["line"] for a in got["ask"]], [None] * 6 + [7, 7]
        )

    def test_the_gate_does_not_ask_about_other_findings(self) -> None:
        cases: List[List[Json]] = [[removed_test(), finding()], [removed_test("")], []]
        for findings in cases:
            self.refuses(
                blocked(findings, request__ask_sign_off=True), "review_all_clear", "not All Clear"
            )


class ThePipeline(RulesTest):
    FILES = [".conductor/scripts/x.sh"]

    def withheld(self, **changes: Any) -> Json:
        return facts(
            **{
                "review__approval_withheld": "pipeline_changed",
                "pipeline_files": self.FILES,
                **changes,
            }
        )

    def test_a_withheld_approval_needs_a_person(self) -> None:
        self.refuses(
            self.withheld(),
            "pipeline_sign_off",
            "review pipeline changed; a person must approve, or re-run with confirm=true",
        )
        self.ready(self.withheld(github_approval={"by": "ana"}))
        self.ready(self.withheld(request__signed_off=True))

    def test_the_gate_asks_about_the_files(self) -> None:
        ask = [{"kind": "pipeline_change", "files": self.FILES}]
        for setting in ("request__confirm", "request__ask_sign_off"):
            self.assertEqual(self.ready(self.withheld(**{setting: True}))["ask"], ask)
            # The changed pipeline may have left the notice out of its review.
            quiet = self.withheld(**{setting: True, "review__approval_withheld": None})
            self.assertEqual(self.ready(quiet)["ask"], ask)
        unchecked = self.withheld(request__confirm=True, review__approval_withheld="unchecked")
        self.assertEqual(
            self.ready(unchecked)["ask"], [{"kind": "pipeline_change", "files": []}]
        )

    def test_files_nobody_could_list_refuse(self) -> None:
        self.refuses(
            missing("pipeline_files", "bad object", request__ask_sign_off=True),
            "fact_unreadable",
            "could not list the review-pipeline files PR #7 changes: bad object",
        )
        self.ready(missing("pipeline_files", "bad object", github_approval={"by": None}))

    def test_later_commits_to_the_pipeline_need_a_person_too(self) -> None:
        names = [f".conductor/{n}" for n in range(7)]
        later = stale({**NEW_COMMITS, "pipeline_files": names})
        got = self.refuses(
            facts(**later),
            "pipeline_sign_off",
            "review pipeline changed in commits after the last review (.conductor/0, .conductor/1, "
            ".conductor/2, .conductor/3, .conductor/4); a person must approve",
        )
        self.assertNotIn(".conductor/5", got["reasons"][0]["text"])
        self.check(facts(**later, request__confirm=True), "review_again", "review_covers_head")
        self.check(facts(**later, request__ask_sign_off=True), "review_again", "review_covers_head")
        got = self.refuses(
            facts(**later, request__ask_sign_off=True, request__signed_off=True),
            "pipeline_sign_off",
            "which the sign-off doesn't cover; run verify-and-merge again to be asked",
        )
        self.assertNotIn(APPROVAL, got["reasons"][0]["text"])

    def after_gate(self, covers: Optional[Json]) -> Json:
        return self.withheld(
            request__ask_sign_off=True,
            request__after_gate=True,
            gate_sign_off={"commit": SIGNED, "covers_head": covers},
        )

    def test_the_sign_off_at_the_gate_covers_plain_merges(self) -> None:
        for covers in (EXACT, PLAIN, BY_HAND):
            self.ready(self.after_gate(covers))

    def test_the_sign_off_at_the_gate_covers_nothing_else(self) -> None:
        by_hand = {**BY_HAND, "pipeline_files": self.FILES}
        cases = [
            (self.after_gate(NEW_COMMITS), "has more than merges of main since then"),
            (self.after_gate(REBASED), "has more than merges of main since then"),
            (self.after_gate(by_hand), "changed review-pipeline files by hand"),
        ]
        nobody = self.after_gate(None)
        nobody["gate_sign_off"] = None
        cases.append((nobody, "nobody was asked to sign that off before the merge"))
        for document, text in cases:
            got = self.refuses(document, "pipeline_sign_off", text, "run verify-and-merge again")
            self.assertNotIn(APPROVAL, got["reasons"][0]["text"])

    def test_a_sign_off_nobody_could_compare_refuses(self) -> None:
        cases = {
            "could not redo the merge x": "pipeline_sign_off",
            "could not tell which files were changed by hand x": "pipeline_sign_off",
            "bad object": "fact_unreadable",
        }
        for why, rule in cases.items():
            document = self.after_gate(None)
            document["unreadable"].append({"fact": "gate_sign_off.covers_head", "message": why})
            self.refuses(document, rule, why)


class TheChecks(RulesTest):
    def checks(self, running: List[str], failures: List[Json], **changes: Any) -> Json:
        reported = {"kind": "reported", "passed": [], "running": running, "failed": failures}
        return facts(checks=reported, **changes)

    def test_a_repo_without_ci_passes_3782(self) -> None:
        """#3782: a repo whose PRs run no check could merge nothing."""
        self.ready(facts(checks={"kind": "none_expected"}))
        self.ready(self.checks([], []))

    def test_checks_nobody_could_read_refuse_3782(self) -> None:
        self.refuses(
            missing("checks", "the answer is empty"),
            "fact_unreadable",
            "could not read required checks for PR #7: the answer is empty",
        )

    def test_a_failed_check_refuses(self) -> None:
        for judged in (False, None):
            self.refuses(
                self.checks(["Lint"], [failed("Test", judged), failed("Clippy", True)]),
                "required_checks",
                "required check failing: Test, Clippy",
            )

    def test_a_check_an_infrastructure_error_failed_counts_as_running(self) -> None:
        for wait in (True, False):
            self.check(
                self.checks(["Lint"], [failed("Test", True)], request__wait_for_checks=wait),
                "wait_for_checks",
                "required_checks",
                "PR #7 is reviewed on aaaaaaa; waiting for required checks: Lint, Test",
            )

    def test_running_checks_wait_or_refuse(self) -> None:
        self.check(self.checks(["Test"], []), "wait_for_checks", "required_checks")
        self.refuses(
            self.checks(["Test"], [], request__wait_for_checks=False),
            "required_checks",
            "required checks still running: Test",
        )

    def test_a_review_that_follows_waits_for_them_later(self) -> None:
        for wait in (True, False):
            changes = {**stale(NEW_COMMITS), "request__wait_for_checks": wait}
            document = self.checks(["Test"], [], **changes)
            self.check(document, "review_again", "review_covers_head")

    def test_a_failed_check_refuses_before_a_review_that_would_follow(self) -> None:
        for covers in (NEW_COMMITS, PLAIN):
            self.refuses(
                self.checks([], [failed("Test", False)], **stale(covers)),
                "required_checks",
                "required check failing: Test",
            )


class TheBase(RulesTest):
    BEHIND = {"kind": "behind"}
    CONFLICTS = {"kind": "conflicts", "files": ["src/a.rs"]}

    def test_a_base_that_moved_is_merged_in(self) -> None:
        got = self.check(facts(base=self.BEHIND), "bring_in_base", "base_contained")
        self.assertEqual(got["review"], {"kind": "resolution", "since": HEAD})
        self.refuses(
            facts(base=self.BEHIND, request__dry_run=True),
            "base_contained",
            "branch does not contain origin/main (dry run: not merging it in)",
        )
        self.ready(facts(base=self.BEHIND, request__defer_base=True))

    def test_accepted_findings_still_cover_the_merge(self) -> None:
        got = self.check(
            blocked(base=self.BEHIND, acceptance=accepted()), "bring_in_base", "base_contained"
        )
        self.assertIsNone(got["review"])

    def test_an_agent_resolves_a_conflict_since_the_last_review(self) -> None:
        got = self.check(
            facts(base=self.CONFLICTS, **stale(NEW_COMMITS)), "bring_in_base", "base_contained"
        )
        self.assertEqual(got["review"], {"kind": "resolution", "since": OLD})

    def test_after_a_reply_the_whole_pr_is_reviewed(self) -> None:
        document = blocked([removed_test()], answered_by=["ana"], base=self.CONFLICTS)
        got = self.check(document, "bring_in_base", "base_contained")
        self.assertEqual(got["review"], {"kind": "full"})

    def test_a_conflict_nobody_resolves_refuses(self) -> None:
        self.refuses(
            facts(base=self.CONFLICTS, request__auto_rereview=False),
            "base_contained",
            "branch conflicts with main; run rebase-and-fix",
        )
        self.refuses(
            blocked(base=self.CONFLICTS, acceptance=accepted(), request__auto_rereview=False),
            "base_contained",
            "branch conflicts with main; run rebase-and-fix",
        )

    def test_accepted_findings_do_not_keep_an_agent_from_resolving_a_conflict_4655(self) -> None:
        for findings in ([finding()], [removed_test()], [finding(), removed_test()]):
            for ask in (False, True):
                changes: Json = {"acceptance": accepted(), "request__ask_sign_off": ask}
                document = blocked(findings, base=self.CONFLICTS, **changes)
                got = self.check(document, "bring_in_base", "base_contained")
                self.assertEqual(got["review"], {"kind": "resolution", "since": HEAD})
                # The acceptance covers a plain merge, so that needs no review.
                got = self.check(
                    blocked(findings, base=self.BEHIND, **changes),
                    "bring_in_base",
                    "base_contained",
                )
                self.assertIsNone(got["review"])

    def test_githubs_report_of_a_conflict_4075(self) -> None:
        """#4075: a merge is tried where one is allowed, and GitHub's report decides elsewhere."""
        report = "PR #7 has merge conflicts with main; run rebase-and-fix"
        conflicting: Json = {"pr__mergeable": "conflicting"}
        self.check(facts(**conflicting, base=self.BEHIND), "bring_in_base", "base_contained")
        self.refuses(facts(**conflicting), "base_contained", report)
        self.refuses(
            facts(**conflicting, base=self.BEHIND, request__auto_rereview=False),
            "base_contained",
            report,
        )
        self.ready(facts(**conflicting, request__defer_base=True))
        self.ready(facts(pr__mergeable="unknown"))

    def test_a_base_nobody_could_read(self) -> None:
        self.refuses(
            missing("base", "could not fetch origin/main: no route"),
            "fact_unreadable",
            "could not fetch origin/main: no route",
        )
        # The merge itself decides.
        self.check(missing("base", "git is too old"), "bring_in_base", "base_contained")


class WhichDecisionWins(RulesTest):
    def test_the_strongest_one_with_all_its_reasons_in_the_order_of_the_rules(self) -> None:
        running = {"kind": "reported", "passed": [], "running": ["Test"], "failed": []}
        steps: List[Any] = [
            ({"checks": running}, "wait_for_checks", ["required_checks"]),
            (stale(NEW_COMMITS), "review_again", ["review_covers_head"]),
            ({"base": {"kind": "behind"}}, "bring_in_base", ["base_contained"]),
            ({"local_head": OLD}, "refuse", ["head_pushed"]),
            ({"pr__draft": True}, "refuse", ["pr_open", "head_pushed"]),
        ]
        changes: Json = {}
        for change, decision, names in steps:
            changes.update(change)
            got = self.decide(facts(**changes))
            self.assertEqual(got["decision"], decision)
            self.assertEqual([reason["rule"] for reason in got["reasons"]], names)

    def test_only_a_text_that_queue_approve_answers_asks_for_an_approval(self) -> None:
        for document in (facts(pr__draft=True), blocked(), facts(review=None)):
            for reason in self.decide(document)["reasons"]:
                self.assertNotIn(APPROVAL, reason["text"])


if __name__ == "__main__":
    unittest.main()
