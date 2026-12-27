#!/usr/bin/env bash
# Replay the apps' requests against a copy of a conductor database and print what they cost
# (#4072): the copy's size, the server's `GET /api/debug/timings` and the ten slowest routes, the
# ten that run the most statements and the ten largest answers.
#
# Usage: scripts/replay-api.sh [--bin <conductor>] [--db <conductor.db>] [--port <port>] [--rounds <n>] [--gzip]
#
#   --bin     the conductor to serve with, a release build of this branch (default
#             target/release/conductor). Debug-build times would mislead.
#   --db      the database to copy (default ~/.conductor/conductor.db). It is only read, with
#             sqlite3's `.backup`, which is safe while other processes use it.
#   --port    the port to serve on (default 7599).
#   --rounds  how many times each request is sent (default 5).
#   --gzip    send `Accept-Encoding: gzip` (#4505) and print, per path, the median bytes on the
#             wire and the median time the client waited (curl's size_download and time_total).
#             The timings report counts the size before compression either way. For a before and
#             after, run it with --gzip against a release build of the base and of the change: a
#             server without compression ignores the header.
#
# The server runs in a scratch CONDUCTOR_HOME under mktemp, with CONDUCTOR_DB_PATH unset, so a
# newer schema migrates only the copy. Its config turns the ticket timer, the Tailscale lookup and
# the merged-worktree cleanup off, and a `gh` that always fails comes first on PATH, so nothing
# reaches GitHub. Everything is removed on exit.
#
# Needs: bash, curl, jq, sqlite3.

set -euo pipefail

BIN=target/release/conductor
DB="${HOME}/.conductor/conductor.db"
PORT=7599
ROUNDS=5
GZIP=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --bin) BIN="$2"; shift 2 ;;
        --db) DB="$2"; shift 2 ;;
        --port) PORT="$2"; shift 2 ;;
        --rounds) ROUNDS="$2"; shift 2 ;;
        --gzip) GZIP=1; shift ;;
        -h|--help) sed -n '2,25p' "$0"; exit 0 ;;
        *) echo "replay-api: unknown argument: $1" >&2; exit 2 ;;
    esac
done

for tool in curl jq sqlite3; do
    command -v "$tool" >/dev/null || { echo "replay-api: $tool is needed" >&2; exit 2; }
done
[[ -x "$BIN" ]] || { echo "replay-api: no conductor at $BIN (build it: cargo build --release --bin conductor)" >&2; exit 2; }
[[ -f "$DB" ]] || { echo "replay-api: no database at $DB" >&2; exit 2; }
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/conductor-replay.XXXXXX")"
SERVER_PID=""
EVENTS_PID=""
cleanup() {
    [[ -n "$EVENTS_PID" ]] && kill "$EVENTS_PID" 2>/dev/null || true
    [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
    [[ -n "$SERVER_PID" ]] && wait "$SERVER_PID" 2>/dev/null || true
    rm -rf "$SCRATCH"
}
trap cleanup EXIT

export CONDUCTOR_HOME="$SCRATCH/home"
unset CONDUCTOR_DB_PATH CONDUCTOR_DB_TRACE CONDUCTOR_SERVER_TOKEN CONDUCTOR_HOST CONDUCTOR_PORT
mkdir -p "$CONDUCTOR_HOME" "$SCRATCH/bin"
COPY="$CONDUCTOR_HOME/conductor.db"
sqlite3 "$DB" ".backup '$COPY'"

cat >"$CONDUCTOR_HOME/config.toml" <<'EOF'
[general]
sync_interval_minutes = 0
auto_cleanup_merged_branches = false

[server]
tailscale_hosts = false
EOF

# Nothing may reach GitHub from the copy.
printf '#!/bin/sh\necho "replay-api: gh is off" >&2\nexit 1\n' >"$SCRATCH/bin/gh"
chmod +x "$SCRATCH/bin/gh"
export PATH="$SCRATCH/bin:$PATH"

# The first value `$1` selects from the copy, or nothing.
# A failing query stops the script: an empty answer from a broken query would drop routes silently.
q() {
    local out
    out="$(sqlite3 -noheader "$COPY" "$1")" || { echo "replay-api: query failed: $1" >&2; exit 1; }
    printf '%s\n' "$out" | head -n 1
}

RUNS="$(q "SELECT COUNT(*) FROM workflow_runs")"
STEPS="$(q "SELECT COUNT(*) FROM workflow_run_steps")"
AGENT_RUNS="$(q "SELECT COUNT(*) FROM agent_runs")"
[[ -n "$RUNS" && -n "$STEPS" ]] || { echo "replay-api: the copy has no run counts" >&2; exit 1; }
echo "Database copy: $RUNS workflow runs, $STEPS steps, $AGENT_RUNS agent runs"

# IDs for the detail routes, from the copy: the newest run with a finished step, its step, the
# newest agent run, a repo with worktrees, an active worktree and a milestone ticket.
RUN_ID="$(q "SELECT r.id FROM workflow_runs r JOIN workflow_run_steps s ON s.workflow_run_id = r.id
             WHERE s.status = 'completed' ORDER BY r.started_at DESC LIMIT 1")"
STEP_NAME="$(q "SELECT step_name FROM workflow_run_steps WHERE workflow_run_id = '$RUN_ID'
                AND status = 'completed' ORDER BY started_at DESC LIMIT 1")"
AGENT_RUN_ID="$(q "SELECT id FROM agent_runs ORDER BY started_at DESC LIMIT 1")"
REPO_ID="$(q "SELECT repo_id FROM worktrees GROUP BY repo_id ORDER BY COUNT(*) DESC LIMIT 1")"
WORKTREE_ID="$(q "SELECT id FROM worktrees WHERE status = 'active' ORDER BY created_at DESC LIMIT 1")"
MILESTONE_REPO="$(q "SELECT r.slug FROM milestone_tickets t JOIN repos r ON r.id = t.repo_id LIMIT 1")"
MILESTONE_TICKET="$(q "SELECT t.number FROM milestone_tickets t JOIN repos r ON r.id = t.repo_id
                       WHERE r.slug = '$MILESTONE_REPO' LIMIT 1")"
MILESTONE_TITLE="$(q "SELECT m.title FROM milestones m JOIN repos r ON r.id = m.repo_id
                      WHERE r.slug = '$MILESTONE_REPO' LIMIT 1")"
[[ -n "$RUN_ID" ]] || echo "replay-api: WARNING: no workflow run with a finished step; the run detail routes are skipped" >&2
SINCE="$(date -u -d '-1 day' +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -v-1d +%Y-%m-%dT%H:%M:%SZ)"

BASE="http://127.0.0.1:$PORT"
"$BIN" server run --port "$PORT" >"$SCRATCH/server.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 100); do
    curl -sf "$BASE/health" >/dev/null 2>&1 && break
    kill -0 "$SERVER_PID" 2>/dev/null || { cat "$SCRATCH/server.log" >&2; exit 1; }
    sleep 0.2
done
curl -sf "$BASE/health" >/dev/null || { echo "replay-api: the server didn't answer" >&2; exit 1; }
# Let the start-up jobs (reapers, first polls) settle, so they don't skew the first requests.
sleep 5

# A live-event stream stays open through the replay, as the apps keep one.
curl -sN -A "conductor-replay/1" "$BASE/api/events" >/dev/null 2>&1 &
EVENTS_PID=$!

urlencode() { jq -rn --arg v "$1" '$v|@uri'; }

# (page, path) pairs: the start page, a run's detail, the queue, milestones, history.
REQUESTS=(
    "now /api/needs-you"
    "now /api/workflows/runs?limit=50"
    "now /api/queue"
    "now /api/pools"
    "now /api/pool-assignments"
    "queue /api/queue?items=all"
    "queue /api/queue/recap?since=$(urlencode "$SINCE")"
    "history /api/workflows/runs?limit=200"
    "history /api/workflows/runs?top_level_only=true&limit=100"
    "history /api/workflows/runs?status=completed&limit=100"
    "history /api/workflows/runs?min_percentile=90"
    "history /api/agent/runs"
    "repos /api/repos"
    "milestones /api/milestones"
)
[[ -n "$RUN_ID" ]] && REQUESTS+=(
    "run /api/workflows/runs/$RUN_ID"
    "run /api/workflows/runs/$RUN_ID/steps"
)
[[ -n "$RUN_ID" && -n "$STEP_NAME" ]] && REQUESTS+=(
    "run /api/workflows/runs/$RUN_ID/steps/$(urlencode "$STEP_NAME")/log"
)
[[ -n "$AGENT_RUN_ID" ]] && REQUESTS+=(
    "run /api/agent/runs/$AGENT_RUN_ID"
    "run /api/agent/runs/$AGENT_RUN_ID/timeline"
)
[[ -n "$REPO_ID" ]] && REQUESTS+=("repos /api/repos/$REPO_ID/worktrees")
[[ -n "$WORKTREE_ID" ]] && REQUESTS+=("repos /api/worktrees/$WORKTREE_ID")
[[ -n "$MILESTONE_REPO" && -n "$MILESTONE_TICKET" ]] && REQUESTS+=(
    "milestones /api/milestones/ticket?repo=$(urlencode "$MILESTONE_REPO")&number=$MILESTONE_TICKET"
)
[[ -n "$MILESTONE_REPO" && -n "$MILESTONE_TITLE" ]] && REQUESTS+=(
    "milestones /api/queue/milestone-report?repo=$(urlencode "$MILESTONE_REPO")&milestone=$(urlencode "$MILESTONE_TITLE")"
)

TOTAL=0
FAILED=0
# With --gzip: one "path<TAB>bytes on the wire<TAB>seconds" line per request.
WIRE="$SCRATCH/wire.tsv"
: >"$WIRE"
CURL_GZIP=()
[[ -n "$GZIP" ]] && CURL_GZIP=(-H "Accept-Encoding: gzip")
echo "Replaying ${#REQUESTS[@]} requests $ROUNDS times each"
for _ in $(seq 1 "$ROUNDS"); do
    for entry in "${REQUESTS[@]}"; do
        page="${entry%% *}"
        path="${entry#* }"
        out="$(curl -s -o /dev/null -w '%{http_code} %{size_download} %{time_total}' ${CURL_GZIP[@]+"${CURL_GZIP[@]}"} \
            -A "conductor-replay/1" -e "conductor://$page" "$BASE$path")" || out="000 0 0"
        read -r code wire_bytes wire_seconds <<<"$out"
        [[ -n "$GZIP" ]] && printf '%s\t%s\t%s\n' "$path" "$wire_bytes" "$wire_seconds" >>"$WIRE"
        TOTAL=$((TOTAL + 1))
        if [[ ! "$code" =~ ^2 ]]; then
            FAILED=$((FAILED + 1))
            echo "replay-api: $code for $path" >&2
        fi
    done
done

echo "Replayed $TOTAL requests, $((TOTAL - FAILED)) answered 2xx, $FAILED did not"
if (( FAILED > 0 )); then
    echo "replay-api: WARNING: $FAILED requests failed; don't record this as a baseline" >&2
    REPLAY_FAILED=1
fi

REPORT="$SCRATCH/timings.json"
curl -sf "$BASE/api/debug/timings" >"$REPORT"

echo
echo "Load average (1 min): $(jq -r '.load_average_1m // "n/a"' "$REPORT")"
echo "Live events: $(jq -c '.live_events' "$REPORT")"

table() {
    local title="$1" key="$2"
    echo
    echo "### $title"
    echo
    echo "| Route | Count | Median ms | p95 ms | Max ms | Median statements | Max statements | Median bytes | Max bytes |"
    echo "|---|---|---|---|---|---|---|---|---|"
    jq -r --arg key "$key" '
        [.routes[] | select(.route != "/api/debug/timings")]
        | sort_by(-.[$key]) | .[:10][]
        | "| \(.method) `\(.route)` | \(.count) | \(.median_ms) | \(.p95_ms) | \(.max_ms) | \(.median_statements) | \(.max_statements) | \(.median_bytes) | \(.max_bytes) |"
    ' "$REPORT"
}

table "The ten slowest (by p95)" p95_ms
table "The ten that run the most statements (by median)" median_statements
table "The ten largest answers (by median bytes)" median_bytes

if [[ -n "$GZIP" ]]; then
    echo
    echo "### On the wire, with Accept-Encoding: gzip (medians per path)"
    echo
    echo "| Path | Count | Median wire bytes | Median client ms |"
    echo "|---|---|---|---|"
    jq -R -s -r '
        def median: sort | if length == 0 then 0 else .[(length - 1) / 2 | floor] end;
        split("\n") | map(select(length > 0) | split("\t"))
        | group_by(.[0])
        | map({path: .[0][0], count: length,
               bytes: (map(.[1] | tonumber) | median),
               ms: (map(.[2] | tonumber * 1000) | median | . * 10 | round / 10)})
        | sort_by(-.bytes)[]
        | "| `\(.path)` | \(.count) | \(.bytes) | \(.ms) |"
    ' "$WIRE"
fi

echo
echo "Full report:"
jq '{routes, live_events, load_average_1m, slow_request_ms}' "$REPORT"
[[ -z "${REPLAY_FAILED:-}" ]] || exit 1
