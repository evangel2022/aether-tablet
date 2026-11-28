#!/usr/bin/env python3
"""P1-2E-B2-5 Phase 1: restart the test Host and audit what recovery did.

Restarts the isolated Host against the SAME test data directory, then reads (never
writes) the AgentRun, its recovery decisions and its event journal, so a later
phase can compare the crash state with the post-restart state.

The database is opened read-only for every query; the restart itself is the only
process-level action, and it uses the same launcher contract as
start-isolated-host.ps1 (see restart_guard below).

Exit codes:
    0  restart succeeded and the audit was read
    2  restart failed (Host did not come back, or identity changed)
    3  database identity changed across the restart
    4  setup problem (missing state file, missing database)
"""

import argparse
import json
import os
import sqlite3
import subprocess
import sys
import time

STATE_NAME = "host-state.json"


# ---------------------------------------------------------------------------
# Read-only database access
# ---------------------------------------------------------------------------


def open_ro(db_path):
    uri = "file:" + db_path.replace("\\", "/") + "?mode=ro"
    return sqlite3.connect(uri, uri=True, timeout=10.0)


def db_identity(db_path):
    """A stable identity for the file, independent of WAL contents."""
    conn = open_ro(db_path)
    try:
        cur = conn.cursor()
        users = cur.execute("PRAGMA user_version").fetchone()[0]
        migrations = [r[0] for r in cur.execute("SELECT name FROM schema_migrations ORDER BY version")]
        system = cur.execute("SELECT COUNT(*) FROM system_meta").fetchone()[0]
        return {"user_version": users, "migrations": migrations, "system_meta_rows": system}
    finally:
        conn.close()


def audit(db_path, run_id):
    conn = open_ro(db_path)
    try:
        cur = conn.cursor()
        row = cur.execute(
            "SELECT status, revision, attempt_id, result_json, recovery_state, "
            "       started_at_ms, finished_at_ms, failure_code "
            "FROM agent_runs WHERE agent_run_id = ?",
            (run_id,),
        ).fetchone()
        agent_run = None
        if row:
            agent_run = {
                "status": row[0],
                "revision": row[1],
                "attempt_id": row[2],
                "result_json_present": row[3] is not None,
                "recovery_state": row[4],
                "started_at_ms": row[5],
                "finished_at_ms": row[6],
                "failure_code": row[7],
            }

        decisions = [
            {
                "recovery_id": r[0],
                "decision": r[1],
                "actor": r[2],
                "from_status": r[3],
                "to_status": r[4],
                "operator": r[5],
                "decided_at_ms": r[6],
            }
            for r in cur.execute(
                "SELECT recovery_id, decision, actor, from_status, to_status, operator, decided_at_ms "
                "FROM agent_run_recovery WHERE agent_run_id = ? ORDER BY decided_at_ms, recovery_id",
                (run_id,),
            )
        ]

        events = [
            {
                "sequence": r[0],
                "event_type": r[1],
                "created_at_ms": r[2],
                "event_id": r[3],
            }
            for r in cur.execute(
                "SELECT aggregate_sequence, event_type, created_at_ms, event_id "
                "FROM event_journal "
                "WHERE aggregate_type = 'agent_run' AND aggregate_id = ? "
                "ORDER BY aggregate_sequence",
                (run_id,),
            )
        ]

        return {"agent_run": agent_run, "decisions": decisions, "events": events}
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Restart
# ---------------------------------------------------------------------------


def restart(args, state):
    """Start the Host again against the same data dir, using the ping feeder.

    Mirrors start-isolated-host.ps1: the Host exits on stdin EOF, so stdin is fed
    from `ping`, which keeps the pipe open for the Host's whole life.
    """
    exe = state["exe_path"]
    data_dir = state["data_dir"]
    port = state["port"]

    env = dict(os.environ)
    env["AETHER_DATA_DIR"] = data_dir
    env["AETHER_HTTP_PORT"] = str(port)

    stdout_log = os.path.join(data_dir, "restart.stdout.log")
    stderr_log = os.path.join(data_dir, "restart.stderr.log")
    for path in (stdout_log, stderr_log):
        if os.path.exists(path):
            os.remove(path)

    # cmd /c '<feeder> | "<exe>" serve'
    launcher = 'ping -n 14400 127.0.0.1 | "%s" serve' % exe
    with open(stdout_log, "wb") as out, open(stderr_log, "wb") as err:
        process = subprocess.Popen(
            ["cmd.exe", "/c", launcher],
            cwd=data_dir,
            env=env,
            stdout=out,
            stderr=err,
            stdin=subprocess.DEVNULL,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )

    deadline = time.time() + args.timeout
    reported_pid = None
    while time.time() < deadline:
        if os.path.exists(stdout_log):
            with open(stdout_log, "r", encoding="utf-8", errors="replace") as handle:
                for line in handle:
                    if line.startswith("running_pid="):
                        reported_pid = int(line.strip().split("=", 1)[1])
        if reported_pid:
            return {
                "launcher_pid": process.pid,
                "host_pid": reported_pid,
                "stdout_log": stdout_log,
                "stderr_log": stderr_log,
            }
        time.sleep(0.1)

    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data-dir", required=True, help="isolated test data directory")
    parser.add_argument("--run-id", required=True, help="AgentRun id to audit")
    parser.add_argument(
        "--before",
        help="JSON file holding the pre-crash audit (written by wait-in-flight.py output or a manual snapshot)",
    )
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument(
        "--no-restart",
        action="store_true",
        help="only read the database; do not start the Host",
    )
    args = parser.parse_args()

    state_path = os.path.join(args.data_dir, STATE_NAME)
    if not os.path.exists(state_path):
        print("SETUP FAIL: no %s in %s" % (STATE_NAME, args.data_dir), file=sys.stderr)
        return 4
    with open(state_path, "r", encoding="utf-8-sig") as handle:
        state = json.load(handle)

    db_path = state["db_path"]
    if not os.path.exists(db_path):
        print("SETUP FAIL: database missing: %s" % db_path, file=sys.stderr)
        return 4

    identity_before = db_identity(db_path)
    print("db identity before: %s" % json.dumps(identity_before, sort_keys=True))

    if not args.no_restart:
        started = restart(args, state)
        if not started:
            print("RESTART FAIL: Host did not report running_pid", file=sys.stderr)
            with open(os.path.join(args.data_dir, "restart.stderr.log"), "r",
                      encoding="utf-8", errors="replace") as handle:
                print(handle.read(), file=sys.stderr)
            return 2
        print("restarted: host_pid=%s launcher_pid=%s" % (started["host_pid"], started["launcher_pid"]))
    else:
        started = None

    identity_after = db_identity(db_path)
    print("db identity after : %s" % json.dumps(identity_after, sort_keys=True))
    if identity_before != identity_after:
        print("FAIL: database identity changed across the restart", file=sys.stderr)
        return 3

    post = audit(db_path, args.run_id)
    print("--- agent_run ---")
    print(json.dumps(post["agent_run"], indent=2, sort_keys=True))
    print("--- decisions (%d) ---" % len(post["decisions"]))
    for decision in post["decisions"]:
        print("  " + json.dumps(decision, sort_keys=True))
    print("--- events (%d) ---" % len(post["events"]))
    for event in post["events"]:
        print("  seq=%s type=%s at=%s" % (event["sequence"], event["event_type"], event["created_at_ms"]))

    pre = None
    if args.before and os.path.exists(args.before):
        with open(args.before, "r", encoding="utf-8-sig") as handle:
            pre = json.load(handle)
        print("--- pre-crash snapshot loaded from %s ---" % args.before)

    result = {
        "db_identity_before": identity_before,
        "db_identity_after": identity_after,
        "restarted": started,
        "post": post,
        "pre": pre,
    }
    print("AUDIT OK")
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
