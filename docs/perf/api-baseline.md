# API baseline (#4072)

Measured with `scripts/replay-api.sh` on a release build of this branch, against a copy of the
real database in a scratch `CONDUCTOR_HOME`. The copy holds **1307 workflow runs, 10389 steps and
2479 agent runs**. The script replays 23 GET requests (14 app routes plus detail routes) five times
each, as client `conductor-replay/1` with `conductor://<page>` referers, while one `/api/events`
stream is open.

Caveats:

- The machine's 1-minute load average was about 15.9 during the run, so times are inflated; the
  statement and byte counts are exact.
- Statements that runkon-http runs on its own threads aren't counted, so those routes show a lower
  bound.
- `GET /api/agent/runs/{id}/timeline` answered 400 in the replay, so its numbers are of an error path.
- Medians of statements and bytes come from log-bucket histograms, so they are rounded (within 10%).

### The ten slowest (by p95)

| Route | Count | Median ms | p95 ms | Max ms | Median statements | Max statements | Median bytes | Max bytes |
|---|---|---|---|---|---|---|---|---|
| GET `/api/queue/recap` | 5 | 142.522 | 295.477 | 295.477 | 351.6762936703394 | 364 | 19259.09477551875 | 19383 |
| GET `/api/queue/milestone-report` | 5 | 45.412 | 45.412 | 46.481 | 164.0 | 164 | 2505.0 | 2505 |
| GET `/api/workflows/runs` | 25 | 23.304 | 37.531 | 45.181 | 180.4655450862207 | 264 | 189696.93511690298 | 1378553 |
| GET `/api/queue` | 10 | 19.259 | 33.939 | 33.939 | 39.0 | 39 | 31016.964726920713 | 125881 |
| GET `/api/needs-you` | 5 | 14.47 | 22.98 | 22.98 | 318.0 | 318 | 15.0 | 15 |
| GET `/api/agent/runs` | 5 | 8.168 | 9.883 | 10.312 | 2.0 | 2 | 1118404.0 | 1118404 |
| GET `/api/workflows/runs/{id}` | 5 | 3.81 | 6.077 | 6.077 | 92.60735952192373 | 93 | 14469.642956813483 | 14475 |
| GET `/api/pools` | 5 | 5.072 | 5.579 | 5.814 | 56.0 | 56 | 2150.820225314751 | 2192 |
| GET `/api/agent/runs/{id}/timeline` | 5 | 2.366 | 3.148 | 3.148 | 35.704146015465724 | 37 | 135.0 | 135 |
| GET `/api/milestones` | 5 | 2.863 | 2.863 | 2.935 | 52.27444018124337 | 56 | 21185.004253070627 | 21595 |

### The ten that run the most statements (by median)

| Route | Count | Median ms | p95 ms | Max ms | Median statements | Max statements | Median bytes | Max bytes |
|---|---|---|---|---|---|---|---|---|
| GET `/api/queue/recap` | 5 | 142.522 | 295.477 | 295.477 | 351.6762936703394 | 364 | 19259.09477551875 | 19383 |
| GET `/api/needs-you` | 5 | 14.47 | 22.98 | 22.98 | 318.0 | 318 | 15.0 | 15 |
| GET `/api/workflows/runs` | 25 | 23.304 | 37.531 | 45.181 | 180.4655450862207 | 264 | 189696.93511690298 | 1378553 |
| GET `/api/queue/milestone-report` | 5 | 45.412 | 45.412 | 46.481 | 164.0 | 164 | 2505.0 | 2505 |
| GET `/api/workflows/runs/{id}` | 5 | 3.81 | 6.077 | 6.077 | 92.60735952192373 | 93 | 14469.642956813483 | 14475 |
| GET `/api/pools` | 5 | 5.072 | 5.579 | 5.814 | 56.0 | 56 | 2150.820225314751 | 2192 |
| GET `/api/milestones` | 5 | 2.863 | 2.863 | 2.935 | 52.27444018124337 | 56 | 21185.004253070627 | 21595 |
| GET `/api/milestones/ticket` | 5 | 1.955 | 2.863 | 2.913 | 47.0 | 47 | 1565.0 | 1565 |
| GET `/api/queue` | 10 | 19.259 | 33.939 | 33.939 | 39.0 | 39 | 31016.964726920713 | 125881 |
| GET `/api/agent/runs/{id}/timeline` | 5 | 2.366 | 3.148 | 3.148 | 35.704146015465724 | 37 | 135.0 | 135 |

### The ten largest answers (by median bytes)

| Route | Count | Median ms | p95 ms | Max ms | Median statements | Max statements | Median bytes | Max bytes |
|---|---|---|---|---|---|---|---|---|
| GET `/api/agent/runs` | 5 | 8.168 | 9.883 | 10.312 | 2.0 | 2 | 1118404.0 | 1118404 |
| GET `/api/workflows/runs` | 25 | 23.304 | 37.531 | 45.181 | 180.4655450862207 | 264 | 189696.93511690298 | 1378553 |
| GET `/api/queue` | 10 | 19.259 | 33.939 | 33.939 | 39.0 | 39 | 31016.964726920713 | 125881 |
| GET `/api/milestones` | 5 | 2.863 | 2.863 | 2.935 | 52.27444018124337 | 56 | 21185.004253070627 | 21595 |
| GET `/api/queue/recap` | 5 | 142.522 | 295.477 | 295.477 | 351.6762936703394 | 364 | 19259.09477551875 | 19383 |
| GET `/api/workflows/runs/{id}` | 5 | 3.81 | 6.077 | 6.077 | 92.60735952192373 | 93 | 14469.642956813483 | 14475 |
| GET `/api/repos/{id}/worktrees` | 5 | 1.335 | 1.469 | 1.528 | 2.0 | 2 | 4126.0 | 4126 |
| GET `/api/workflows/runs/{id}/steps` | 5 | 0.566 | 0.734 | 0.734 | 2.0 | 2 | 4051.0 | 4051 |
| GET `/api/queue/milestone-report` | 5 | 45.412 | 45.412 | 46.481 | 164.0 | 164 | 2505.0 | 2505 |
| GET `/api/pools` | 5 | 5.072 | 5.579 | 5.814 | 56.0 | 56 | 2150.820225314751 | 2192 |


## Fix tickets

- #4493: `/api/queue/recap`, slowest, ~350 statements
- #4494: `/api/needs-you`, ~318 statements
- #4495: `/api/workflows/runs`, ~180 statements, up to 1.4 MB
- #4496: `/api/agent/runs`, 1.1 MB unpaginated
- #4497: milestone routes, 50-160 statements
- #4498: pools, pool-assignments and run detail, 35-93 statements
