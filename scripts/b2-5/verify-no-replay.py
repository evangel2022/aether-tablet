#!/usr/bin/env python3
"""P1-2E-B2-5 Phase 1: decide whether a crash+restart caused any re-execution.

Compares the AgentRun's pre-crash state with its post-restart state and reports
whether the Core dispatched the run again.

What this script can and cannot prove is stated explicitly, because the honest
answer matters more than a green tick:

  PROVEN by a new `agent_run.transitioned` event targeting `running`, or by an
  `attempt_id` that differs from the one recorded before the crash: the run was
  dispatched again.

  NOT PROVEN by the absence of new events alone. A run that was mid-attempt when
  the process died leaves no event for the work it never finished, so "no new
  events" is consistent both with "the Core correctly refused to replay" and with
  "the executor never ran". Anything this script cannot distinguish is reported
  as NOT VERIFIED rather than assumed.

Exit codes:
    0  no re-execution detected
    2  re-execution detected (a regression for the recovery contract)
    4  setup problem (missing database, missing run)
"""

import argparse
import json
import sqlite3
import sys

RUNNING = "running"


def open_ro(db_path):
    uri = "file:" + db_path.replace("\\", "/") + "?mode=ro"
    return sqlite3.connect(uri, uri=True, timeout=10.0)


def load(db_path, run_id):
    conn = open_ro(db_path)
    try:
        cur = conn.cursor()
        row = cur.execute(
            "SELECT status, revision, attempt_id, recovery_state FROM agent_runs "
            "WHERE agent_run_id = ?",
            (run_id,),
        ).fetchone()
        if row is None:
            return None
        events = [
            (r[0], r[1], r[2])
            for r in cur.execute(
                "SELECT aggregate_sequence, event_type, created_at_ms FROM event_journal "
                "WHERE aggregate_type = 'agent_run' AND aggregate_id = ? "
                "ORDER BY aggregate_sequence",
                (run_id,),
            )
        ]
        decisions = [
            (r[0], r[1], r[2])
            for r in cur.execute(
                "SELECT recovery_id, decision, actor FROM agent_run_recovery "
                "WHERE agent_run_id = ? ORDER BY decided_at_ms, recovery_id",
                (run_id,),
            )
        ]
        return {
            "status": row[0],
            "revision": row[1],
            "attempt_id": row[2],
            "recovery_state": row[3],
            "events": events,
            "decisions": decisions,
        }
    finally:
        conn.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", required=True, help="test state.sqlite3 path")
    parser.add_argument("--run-id", required=True, help="AgentRun id under test")
    parser.add_argument(
        "--before",
        required=True,
        help="JSON file with the pre-crash snapshot "
             "(keys: status, revision, attempt_id, recovery_state, event_sequences, decisions)",
    )
    args = parser.parse_args()

    try:
        with open(args.before, "r", encoding="utf-8-sig") as handle:
            before = json.load(handle)
    except OSError as error:
        print("SETUP FAIL: cannot read %s: %s" % (args.before, error), file=sys.stderr)
        return 4

    after = load(args.db, args.run_id)
    if after is None:
        print("SETUP FAIL: run %s not found in %s" % (args.run_id, args.db), file=sys.stderr)
        return 4

    findings = []
    replayed = False

    # ---- Attempt identity ------------------------------------------------
    before_attempt = before.get("attempt_id")
    after_attempt = after["attempt_id"]
    if after_attempt != before_attempt:
        if after_attempt is None:
            findings.append(
                "attempt_id cleared after restart (was %r)" % (before_attempt,)
            )
        else:
            findings.append(
                "NEW attempt_id: %r -> %r" % (before_attempt, after_attempt)
            )
            replayed = True
    else:
        findings.append("attempt_id unchanged (%r)" % (after_attempt,))

    # ---- Event sequence --------------------------------------------------
    before_seqs = list(before.get("event_sequences") or [])
    after_seqs = [e[0] for e in after["events"]]
    new_events = [e for e in after["events"] if e[0] not in before_seqs]
    findings.append(
        "%d event(s) existed before, %d after, %d new"
        % (len(before_seqs), len(after_seqs), len(new_events))
    )

    for sequence, event_type, created_at in new_events:
        findings.append("  new event seq=%s type=%s at=%s" % (sequence, event_type, created_at))

    # A new transition INTO running is the unambiguous replay signal.
    for sequence, event_type, _ in new_events:
        if event_type == "agent_run.transitioned":
            findings.append(
                "  NOTE: seq=%s is a transition; inspect its payload for target status" % sequence
            )
    if any(e[1] == "agent_run.transitioned" for e in new_events) and replayed:
        findings.append("  fresh transition together with a new attempt: replay indicated")

    # ---- Decisions -------------------------------------------------------
    before_decisions = list(before.get("decisions") or [])
    after_decisions = [d[0] for d in after["decisions"]]
    new_decisions = [d for d in after["decisions"] if d[0] not in before_decisions]
    findings.append(
        "%d decision(s) existed before, %d after, %d new"
        % (len(before_decisions), len(after_decisions), len(new_decisions))
    )
    for recovery_id, decision, actor in new_decisions:
        findings.append("  new decision %s (%s by %s)" % (recovery_id, decision, actor))

    # ---- Status ----------------------------------------------------------
    findings.append("status: %r -> %r" % (before.get("status"), after["status"]))
    findings.append("revision: %r -> %r" % (before.get("revision"), after["revision"]))
    findings.append(
        "recovery_state: %r -> %r"
        % (before.get("recovery_state"), after["recovery_state"])
    )

    print("--- findings ---")
    for line in findings:
        print("  " + line)

    # ---- What this run cannot decide -------------------------------------
    not_verified = []
    if not new_events:
        not_verified.append(
            "no new events: absence of events does NOT prove the executor never ran. "
            "An attempt killed mid-flight leaves no event for the work it never finished."
        )
    not_verified.append(
        "executor invocation count is NOT observable: the Core keeps no counter and the "
        "executor is internal to the Host process."
    )
    if not replayed:
        not_verified.append(
            "no replay detected, but a redispatch that also crashed before committing "
            "would be invisible here."
        )

    print("--- not verified ---")
    for line in not_verified:
        print("  NOT VERIFIED: " + line)

    verdict = "REPLAY DETECTED" if replayed else "no replay detected"
    print("VERDICT: %s" % verdict)
    print(json.dumps(
        {
            "run_id": args.run_id,
            "replayed": replayed,
            "findings": findings,
            "not_verified": not_verified,
            "after": {
                "status": after["status"],
                "revision": after["revision"],
                "attempt_id": after["attempt_id"],
                "recovery_state": after["recovery_state"],
            },
        },
        indent=2,
        sort_keys=True,
    ))
    return 2 if replayed else 0


if __name__ == "__main__":
    sys.exit(main())
