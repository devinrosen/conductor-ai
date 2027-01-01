#!/usr/bin/env python3
"""Which run of a cancelled check counts for a commit (#4775)? The rule, for lib-pr-checks.sh.

gh lists a check as cancelled when the newest run it knows of was cancelled, and it can pick an
older run of the same commit over a newer one that is still queued (as after closing and reopening
a PR). The newest run of a check name on the commit counts. This file holds that rule and the
mapping of a check run to gh's bucket; lib-pr-checks.sh only fetches what it reads.

  newest-check-run.py list      stdin: gh's checks (JSON array). Prints "<job id>\\t<name>" for each
                                cancelled check with an Actions job link.
  newest-check-run.py resolve   stdin: {"checks": [...], "runs": {"<name>": <check-runs response>}}.
                                Prints the checks, each cancelled one replaced (link, bucket) by
                                the newest run of its name when that run is newer than its own.

Runs as `python3 -I -B`, with Python 3.9 or later and its standard library only.
"""

import json
import re
import sys

JOB_LINK = re.compile(r"/actions/runs/[0-9]+/job/([0-9]+)")
BUCKETS = {"success": "pass", "skipped": "skipping", "neutral": "skipping",
           "cancelled": "cancel", "stale": "pending"}


def job_id(check):
    """The check run ID in a cancelled check's Actions link, or None."""
    if check.get("bucket") != "cancel":
        return None
    match = JOB_LINK.search(check.get("link") or "")
    return int(match.group(1)) if match else None


def bucket_of(run):
    if run.get("status") != "completed":
        return "pending"
    return BUCKETS.get(run.get("conclusion") or "", "fail")


def resolve(checks, runs):
    out = []
    for check in checks:
        jid = job_id(check)
        found = (runs.get(check.get("name")) or {}).get("check_runs") or []
        if jid is not None and found:
            newest = max(found, key=lambda r: r["id"])
            if newest["id"] > jid:
                check = dict(check, link=newest.get("html_url"), bucket=bucket_of(newest))
        out.append(check)
    return out


def main():
    mode = sys.argv[1] if len(sys.argv) > 1 else ""
    doc = json.load(sys.stdin)
    if mode == "list":
        for check in doc:
            jid = job_id(check)
            if jid is not None:
                print("%d\t%s" % (jid, check.get("name")))
    elif mode == "resolve":
        print(json.dumps(resolve(doc["checks"], doc["runs"]), separators=(",", ":")))
    else:
        sys.exit("usage: newest-check-run.py list|resolve")


if __name__ == "__main__":
    main()
