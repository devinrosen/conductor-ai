# Stuck signs over past agent steps (#4090)

Before any threshold was chosen, the four signs of #4090 were run over the stored logs of past
agent steps: how often would each have warned on a step that went well, and on one that didn't?
Only a sign that tells the two apart ships, because a warning that is usually wrong is soon
ignored.

This report holds numbers, run IDs, ticket numbers and thresholds only. The logs themselves hold
raw command output and file contents, and nothing else from them is in the repo.

## The sample

- **42 implement steps** from December 2026, with the 39 plan steps they came from.
- **30 completed** (went well) and **12 failed**: 11 stopped at the turn limit, 1 failed otherwise.
- **#4021's implement step** has four runs: three that stopped at the limit and one that completed
  (`01MA7DHV3FA78VBCXTG1K15NQJ`).

## How each sign was worked out from the logs

The worktree's earlier states aren't stored, so the signs were worked out from the edits and the
commands in each step's stream-json log, as far as that goes.

- **Turns** are the agent's own assistant messages, each counted once by its message ID, as the turn
  limit counts them. A helper's (subagent's) messages add no turns.
- **1. Nothing changes:** the longest stretch of turns, from the step's start or from the last change,
  without a change. A change is a successful `Edit`, `Write`, `MultiEdit` or `NotebookEdit`, or a
  shell command that writes (an in-place edit, a redirection, `tee`, `git commit`/`apply`/`checkout`,
  a formatter, a move, copy or delete, and the like).
- **2. The same thing fails again and again:** the most times one tool call, with the same input,
  failed with the same error (numbers and spaces in the error evened out).
- **3. The diff grows where the plan doesn't go:** the changed files the agent saw (in `git status`
  and `git diff --stat` output in its log) that the plan doesn't name. The `PLAN.md` files are gone,
  so the plan's text is taken from the plan step's log: its edits of `PLAN.md` and its final result.
- **4. Back and forth:** how often the set of changed files the agent saw returned to a set it had
  been before (not the one just before).

## What each sign would have warned on

A step warns when its count reaches the threshold.

| Sign | Threshold | Completed steps warned (of 30) | Failed steps warned (of 12) |
|---|---|---|---|
| 1 nothing changes | 10 turns | 10 | 10 |
| 1 nothing changes | 15 turns | 3 | 6 |
| 1 nothing changes | **20 turns** | **1** | **3** |
| 1 nothing changes | 25 turns | 1 | 0 |
| 1 nothing changes | 30 turns | 0 | 0 |
| 2 same failure | 2 times | 2 | 0 |
| 2 same failure | 3 times | 0 | 0 |
| 3 files outside the plan | 5 files | 5 | 3 |
| 3 files outside the plan | 10 files | 5 | 3 |
| 3 files outside the plan | 15 files | 4 | 2 |
| 3 files outside the plan | 20 files | 4 | 1 |
| 4 back and forth | 1 return | 6 | 1 |
| 4 back and forth | 2 returns | 6 | 0 |
| 4 back and forth | 3 returns | 3 | 0 |

The longest stretch without a change, per step:

- Completed: 2, 2, 3, 3, 3, 3, 3, 4, 4, 4, 5, 6, 6, 7, 7, 7, 7, 8, 9, 9, 10, 11, 11, 11, 12, 12,
  14, 15, 17, 25 turns.
- Failed: 5, 7, 10, 12, 12, 14, 15, 15, 18, 20, 20, 21 turns.

At 20 turns sign 1 warns on these steps:

| Run | Ticket | Step | Longest stretch without a change |
|---|---|---|---|
| `01MA1WE2Z7SA3PAG1S5MWET8SX` | #3982 | failed (turn limit) | 20 turns |
| `01MAERNCN2PNCTGSKK73727S9B` | #4217 | failed (turn limit) | 20 turns |
| `01MAMBGZZW2AA4RKM35NCA9AZ4` | [runkon #447](https://github.com/runkon/runkon/issues/447) | failed (turn limit) | 21 turns |
| `01MABGGBQKYN4N4K1NRZCR4103` | #4130 | completed | 25 turns |

## #4021's implement step

| Run | Status | Sign 1: longest stretch | Sign 2: most repeats | Sign 3: files outside the plan | Sign 4: returns |
|---|---|---|---|---|---|
| `01MA7B7BS4R6Z4QTQKX05X62MS` | stopped at the limit | 10 turns | 0 | 63 | 0 |
| `01MA7C195QRGRS5MC1871WCW0V` | stopped at the limit | 12 turns | 1 | 10 | 0 |
| `01MA7CQ727NGCNXFY9699J2N97` | stopped at the limit | 5 turns | 1 | 16 | 1 |
| `01MA7DHV3FA78VBCXTG1K15NQJ` | **completed** | 6 turns | 1 | 11 | 0 |

**The completed run, as recorded, gives no warning** with the sign that ships: its longest stretch
without a change is 6 turns, far under 20. It had changed files by its 4th turn. (Sign 3 would have
warned on it at 10 files, one more reason it doesn't ship.)

## Which signs ship, and the thresholds chosen

- **1. Nothing changes ships, at 20 turns** (`[agents] stuck_no_change_turns = 20`). It is the only
  sign that warns more often on failed steps than on completed ones. 20 is the threshold that
  catches the most failed steps (3 of 12) while warning on at most one completed step (1 of 30),
  and never on #4021's completed run. At 15 it warns on 3 completed steps; at 25 it catches no
  failed one.
- **2. The same failure doesn't ship.** No failed step in the sample repeats one failure even twice;
  the only repeats are in completed steps. There is nothing for it to catch here.
- **3. Files outside the plan doesn't ship.** It warns on completed steps at least as often as on
  failed ones at every threshold. Good steps change many files their plan doesn't name.
- **4. Back and forth doesn't ship.** It warns on 6 completed steps and at most 1 failed one: in
  good steps too the changed files often go back to an earlier set.

Signs 2 to 4 have no config keys, because they don't ship.

## Limits of this report

- **Live versus replay.** The live sign reads the worktree itself, as a git tree, every 5 turns and
  after an edit. The replay counts commands that may write; a command that changes nothing (a
  formatter on clean code, a delete of a missing file) counts as a change here but not live, so live
  stretches can be a little longer than these, and the live sign may warn a little more often than
  this report says. Reads every 5 turns also mean a change is seen up to 4 turns late, which only
  starts a stretch later, never warns sooner.
- **A small sample.** 12 failed steps, mostly big tickets that reached the turn limit while still
  working rather than agents going round in circles. Sign 1 catches about a quarter of them.
- **What counts as failed.** The index's step status: a step that stopped at the turn limit counts
  as failed even when its work was good, as several of #4021's runs show.
