"""The types of the merge check's facts and decision (#4126).

Generated from the Rust types by `cargo run --bin gen-pipeline-types`. Don't edit it.
"""

from __future__ import annotations

from typing import Any, List, Literal, Optional, TypedDict, Union


class Acceptance(TypedDict):
    at: str
    by: str
    commit: str
    covers_head: Optional[CoversHead]


ApprovalWithheld = Literal["pipeline_changed", "unchecked"]


# The PR changes these files of the review pipeline. Empty when the review couldn't check.
class AskPipelineChange(TypedDict):
    files: List[str]
    kind: Literal["pipeline_change"]


# The review blocks because the PR removes or flips a test.
class AskRemovedTest(TypedDict):
    # The acceptance of a finding about the same test at an earlier commit, only to show.
    earlier: Optional[EarlierAcceptance]
    finding: AskedFinding
    kind: Literal["removed_test"]


# The review blocks on a finding a person accepted, and a file it is about changed since.
class AskAcceptedFinding(TypedDict):
    # That acceptance, and what changed.
    earlier: EndedAcceptance
    finding: AskedFinding
    kind: Literal["accepted_finding"]


# A question for the person at the merge gate.
Ask = Union[AskPipelineChange, AskRemovedTest, AskAcceptedFinding]


# A finding as the merge gate shows and records it.
class AskedFinding(TypedDict):
    file: str
    # Null when the finding names no line.
    line: Optional[int]
    message: str
    reviewer: str
    severity: str


# The branch has all of it.
class BaseContained(TypedDict):
    kind: Literal["contained"]


# It moved, and merges in without a conflict.
class BaseBehind(TypedDict):
    kind: Literal["behind"]


class BaseConflicts(TypedDict):
    files: List[str]
    kind: Literal["conflicts"]


Base = Union[BaseContained, BaseBehind, BaseConflicts]


# None is reported, and the base says that the repo's PRs run no CI (#3812).
class ChecksNoneExpected(TypedDict):
    kind: Literal["none_expected"]


# The checks GitHub reports. All three are empty when it reports none.
class ChecksReported(TypedDict):
    failed: List[FailedCheck]
    kind: Literal["reported"]
    passed: List[str]
    running: List[str]


Checks = Union[ChecksNoneExpected, ChecksReported]


class CoversHeadExact(TypedDict):
    kind: Literal["exact"]


# Only merges of the base, each exactly what git makes of its two parents.
class CoversHeadPlainBaseMerges(TypedDict):
    kind: Literal["plain_base_merges"]


# Only merges of the base, and someone changed at least one by hand, in these files.
class CoversHeadHandChangedBaseMerges(TypedDict):
    files: List[str]
    kind: Literal["hand_changed_base_merges"]
    # Those of the review pipeline.
    pipeline_files: List[str]


class CoversHeadNewCommits(TypedDict):
    count: int
    kind: Literal["new_commits"]
    # The review-pipeline files the PR's own commits change, newest commit first.
    pipeline_files: List[str]


# The branch was rebased or force-pushed.
class CoversHeadNotAnAncestor(TypedDict):
    kind: Literal["not_an_ancestor"]


# What came after a commit up to the PR's head.
CoversHead = Union[CoversHeadExact, CoversHeadPlainBaseMerges, CoversHeadHandChangedBaseMerges, CoversHeadNewCommits, CoversHeadNotAnAncestor]


DataState = Literal["readable", "unreadable", "missing"]


class _DecisionOptional(TypedDict, total=False):
    # What the merge gate asks a person.
    ask: List[Ask]
    # The review blocks with findings an agent may fix, and the merge gate asks a person about none
    # of them: prepare-merge runs its one iterate-pr round (#4655). Left out when false.
    fix_round: bool
    # The review that follows. `review_again` needs one. With `bring_in_base`, null means that
    # accepted findings still cover the merged head.
    review: Optional[NextReview]


# What the merge check's rules print: one decision with every reason for it.
class Decision(_DecisionOptional):
    decision: DecisionKind
    # The first one is what a person reads as the reason; the others are notes.
    reasons: List[Reason]


# When rules disagree, the first of these wins.
DecisionKind = Literal["refuse", "bring_in_base", "review_again", "wait_for_checks", "ready"]


# An acceptance that is only shown to the person who is asked again.
class EarlierAcceptance(TypedDict):
    accepted_at: str
    accepted_by: str
    commit: str
    # Whether the finding's file changed since; null when git can't tell.
    file_changed: Optional[bool]


# An acceptance of a finding that no longer holds, and what ended it.
class EndedAcceptance(TypedDict):
    accepted_at: str
    accepted_by: str
    # The finding's file and those its text names, as far as they changed since.
    changed_files: List[str]
    commit: str
    # Their diff since the accepted commit. A long one is cut, and its last line says so.
    diff: str


class FailedCheck(TypedDict):
    # Its failed jobs all hit one, by the rules of `lib-ci-rerun.sh`; `None` when nobody could
    # tell yet.
    infrastructure_error: Optional[bool]
    name: str


class GateSignOff(TypedDict):
    commit: str
    covers_head: Optional[CoversHead]


class GithubApproval(TypedDict):
    # The newest approver; `None` when GitHub names nobody.
    by: Optional[str]


# The commits on the branch checked out that the PR head doesn't have, and the other way round.
class LocalAhead(TypedDict):
    # How many commits the branch has that the PR head doesn't.
    ahead: int
    # How many commits the PR head has that the branch doesn't: more than 0 when they diverged.
    behind: int
    # The first of the commits the PR head doesn't have, oldest first: at most
    # [`MAX_LOCAL_COMMITS`]. `ahead` counts them all.
    commits: List[LocalCommit]


# A commit, for a person to recognise.
class LocalCommit(TypedDict):
    # The full SHA.
    sha: str
    # The first line of its message.
    subject: str


Mergeable = Literal["mergeable", "conflicting", "unknown"]


# The whole PR.
class NextReviewFull(TypedDict):
    kind: Literal["full"]


# The commits since the last review.
class NextReviewIncremental(TypedDict):
    kind: Literal["incremental"]
    # The commit it starts after.
    since: str


# What was changed by hand in merges of the base, and the PR's own files.
class NextReviewResolution(TypedDict):
    kind: Literal["resolution"]
    # The commit it starts after.
    since: str


# The review that follows a decision.
NextReview = Union[NextReviewFull, NextReviewIncremental, NextReviewResolution]


class Pr(TypedDict):
    base: str
    draft: bool
    head: str
    head_branch: str
    # The same-repo issues its text closes, else the ticket's.
    linked_issues: List[int]
    # GitHub's own report of conflicts with the base, which can lag behind a push.
    mergeable: Mergeable
    number: int
    # It merges a `release/*` branch into the default branch, which a person does.
    release_pr: Optional[bool]
    state: PrState
    title: str
    url: str


# The answer of `conductor pipeline pr-facts`.
class PrFacts(TypedDict):
    # A person's acceptance of that review's blocking findings.
    acceptance: Optional[Acceptance]
    # Why the review's findings don't count as accepted; null when they do, and when the review
    # has none to accept.
    acceptance_gap: Optional[str]
    # The people who replied to every removed-test finding of the review.
    answered_by: Optional[List[str]]
    base: Optional[Base]
    # The required checks.
    checks: Optional[Checks]
    # For each blocking finding of the review, in its order, the newest acceptance of a finding
    # about the same test at an earlier commit, to show at the merge gate. Nothing is accepted by
    # it. Null without one, and for a finding that the gate can't ask about.
    earlier_acceptances: List[Optional[EarlierAcceptance]]
    # For each blocking finding of the review, in its order, a person's acceptance of that same
    # finding which ended because a file it is about changed (#4520). The merge gate can ask about
    # it again. Null without one, for a finding about a removed test, and when the gate can't ask.
    ended_acceptances: List[Optional[EndedAcceptance]]
    # A person's sign-off at this run's own merge gate.
    gate_sign_off: Optional[GateSignOff]
    github_approval: Optional[GithubApproval]
    # How the branch checked out differs from the PR head (#4766), when they differ: the commits
    # the PR lacks and how many of the PR's the branch lacks. Null when they are the same, and
    # when git can't tell (the PR head isn't in the object store). Never a reason to refuse by
    # itself: it only says what the refusal of a head that isn't pushed names.
    local_ahead: Optional[LocalAhead]
    # The commit checked out.
    local_head: Optional[str]
    # The review-pipeline files the whole PR changes.
    pipeline_files: Optional[List[str]]
    pr: Optional[Pr]
    request: Request
    # The standing review: the newest one by a trusted author that isn't dismissed.
    review: Optional[Review]
    # A person's sign-off of the PR's withheld review in an earlier `prepare-merge` run.
    sign_off: Optional[SignOff]
    # The facts above that couldn't be read.
    unreadable: List[Unreadable]
    verify_recipe: Optional[VerifyRecipe]
    # Where the repo's verify recipe belongs, from the root of the checkout.
    verify_recipe_path: str


PrState = Literal["open", "closed", "merged"]


class Reason(TypedDict):
    # The name of the rule that gives it.
    rule: str
    text: str


# The step's inputs, which the document repeats.
class Request(TypedDict):
    # An agent resolved a conflict with the base in this run: an earlier run's sign-off of the
    # review pipeline's changes doesn't count.
    after_conflict: bool
    # The merge gate is over: nobody can be asked any more.
    after_gate: bool
    # The merge gate asks a person about a withheld review and removed tests.
    ask_sign_off: bool
    auto_rereview: bool
    # A person looks at the merge gate before the merge, whatever the rules ask.
    confirm: bool
    defer_base: bool
    dry_run: bool
    # A person approved the withheld review with `queue approve`.
    signed_off: bool
    wait_for_checks: bool


class Review(TypedDict):
    # Why its approval doesn't count without a person's; null when it does.
    approval_withheld: Optional[ApprovalWithheld]
    # As the review has them, in any shape; empty unless `data` is readable.
    blocking_findings: List[Any]
    commit: Optional[str]
    covers_head: Optional[CoversHead]
    data: DataState
    id: int
    # A reviewer that should have run didn't.
    incomplete: bool
    # The verdict of its data, else of its heading.
    overall_approved: bool


class SignOff(TypedDict):
    at: str
    by: str
    commit: str
    covers_head: Optional[CoversHead]
    # The run whose gate asked.
    run_id: str


# A fact that is null because it couldn't be read.
class Unreadable(TypedDict):
    # The path of the null field: `checks`, `review.covers_head`.
    fact: str
    message: str


VerifyRecipe = Literal["present", "missing", "arrives_with_base"]
