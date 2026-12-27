# Test fixtures

## `transcript-cc-2.1.317.jsonl`

A small, hand-anonymised Claude Code session transcript, shaped after a real
**Claude Code 2.1.317** transcript (RFC 021 §9, #3165). All text, ids and paths are
placeholders. It is shaped to exercise the ingester:

- two prompts (`promptId` `P1`, `P2`); assistant entries have no `promptId` and reach it
  through `parentUuid`, including through an `attachment` entry;
- 9 assistant entries that are 8 messages (`m1` repeats, once per content block);
- a rejected tool use (`toolUseResult: "User rejected tool use"`) followed by a
  `[Request interrupted by user for tool use]` entry;
- two `cost-state` entries (only the latest counts), the latest with a side-call model
  (`claude-haiku-5-5`) so the totals exceed the per-message sums;
- a non-JSON line, an `api-request-blob`, and unknown entry types.

The transcript format is internal to Claude Code and undocumented; if a Claude Code update
changes it, refresh this fixture and note the new version here.

## `stopped-*.jsonl`

Transcripts of headless workflow-step runs that ended without a `result` event (#4541),
hand-anonymised and shaped after **Claude Code 2.1.330** transcripts. Each ends with the
`cost-state` entry Claude Code writes when its process exits, which is where the cost of
such a run is read from:

- `stopped-max-turns.jsonl`: a fresh session stopped at its turn limit, mid tool use.
  `cost-state`: $12.3456; tokens 1500 in, 22000 out, 3400000 cache read, 210000 cache
  creation.
- `stopped-usage-limit.jsonl`: a fresh session ending on the usage-limit API error
  message. Its `cost-state` has two models, summed: $9.125; 1200 in, 14050 out, 2600000
  cache read, 150000 cache creation.
- `stopped-cancelled.jsonl`: a fresh session interrupted (`[Request interrupted by user]`).
  `cost-state`: $1.75; 250 in, 3200 out, 410000 cache read, 45000 cache creation.
- `stopped-resumed.jsonl`: a resumed session. An earlier process (from 09:00 on
  2026-12-05) ends with a `cost-state` of $4.5; the run (from 11:00) ends with the
  cumulative $11.0. The run's own part is $6.5; 800 in, 11000 out, 1800000 cache read,
  50000 cache creation.
