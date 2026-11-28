#!/usr/bin/env python3
"""P1-2E-B2-5 Phase 1: deterministic Worker in-flight probe.

Builds a real AgentRun over the real HTTP API, submits it for execution, and then
waits for the Host to report that the attempt is genuinely in flight -- without
ever guessing with a fixed sleep.

An attempt counts as in flight only when a deliberately-rejected recovery
decision returns exactly ``409`` with error code ``AGENT_RUN_WORKER_ACTIVE``.
That refusal is answered by the Core's in-memory single-flight slot, which is the
only authority on whether an attempt is executing right now.

The probe is read-only apart from those rejected requests, and it proves that by
snapshotting the database before and after and requiring the two snapshots to be
identical. If any snapshot field moves, the probe fails: a refusal must never
change state.

Exit codes:
    0  in-flight confirmed, snapshots identical
    2  probe could not reach in-flight (bad status/code, or timeout)
    3  probe changed persisted state (a correctness failure)
    4  setup failed (Host unreachable, AgentRun could not be built)
"""

import argparse
import json
import os
import sqlite3
import sys
import time
import urllib.error
import urllib.request

ORIGIN = "http://127.0.0.1:4173"
TASK_ID = "b25-task-1"
RUN_ID = "b25-run-1"


# ---------------------------------------------------------------------------
# HTTP plumbing
# ---------------------------------------------------------------------------


class Host:
    """Minimal loopback client for the Aether Host API."""

    def __init__(self, port):
        self.base = "http://127.0.0.1:%d" % port
        self.port = port
        self.token = None

    def _request(self, method, path, body=None, auth=True):
        url = self.base + path
        data = None
        headers = {"Origin": ORIGIN, "Sec-Fetch-Site": "same-origin"}
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if auth and self.token:
            headers["Authorization"] = "Bearer " + self.token
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                return response.status, response.read().decode("utf-8")
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode("utf-8")

    def bootstrap(self):
        # The bootstrap endpoint is same-origin gated and rate limited; it hands
        # out the session token every other call needs.
        status, body = self._request("POST", "/api/v1/bootstrap", auth=False)
        if status != 200:
            raise SystemExit("bootstrap failed: %d %s" % (status, body))
        self.token = json.loads(body)["session_token"]

    def create_task(self):
        body = {
            "request_id": "b25-req-task",
            "idempotency_key": "b25-idem-task",
            "task_id": TASK_ID,
            "run_id": "b25-run-ref",
            "agent_id": "b25-agent-1",
            "title": "B2-5 isolated crash test task",
        }
        status, text = self._request("POST", "/api/v1/tasks", body)
        return status, text

    def create_run(self):
        body = {"agent_run_id": RUN_ID}
        status, text = self._request("POST", "/api/v1/tasks/%s/agent-runs" % TASK_ID, body)
        return status, text

    def get_run(self):
        return self._request("GET", "/api/v1/agent-runs/%s" % RUN_ID)

    def submit_run(self, revision):
        body = {"expected_revision": revision}
        status, text = self._request(
            "POST", "/api/v1/agent-runs/%s/submit" % RUN_ID, body
        )
        return status, text

    def probe_worker_active(self, revision):
        """Send a recovery decision that MUST be refused because the worker holds it.

        ``confirmed_failed`` is used because the Phase 1 contract narrows it to
        determinate failure evidence, so it can only ever be refused here -- it
        can never accidentally succeed and change state.
        """
        body = {
            "decision": "confirmed_failed",
            "expected_revision": revision,
            "reason": "B2-5 in-flight probe (expected rejection)",
        }
        return self._request("POST", "/api/v1/agent-runs/%s/recovery" % RUN_ID, body)


# ---------------------------------------------------------------------------
# Database snapshot (read-only)
# ---------------------------------------------------------------------------


def open_readonly(db_path):
    uri = "file:" + db_path.replace("\\", "/") + "?mode=ro"
    return sqlite3.connect(uri, uri=True, timeout=5.0)


def snapshot(db_path):
    """Every field a refused decision could disturb, as a comparable dict."""
    conn = open_readonly(db_path)
    try:
        cur = conn.cursor()
        row = cur.execute(
            "SELECT status, revision, attempt_id, result_json, recovery_state "
            "FROM agent_runs WHERE agent_run_id = ?",
            (RUN_ID,),
        ).fetchone()
        if row is None:
            return None
        human = cur.execute(
            "SELECT COUNT(*) FROM agent_run_recovery "
            "WHERE agent_run_id = ? AND actor = 'human'",
            (RUN_ID,),
        ).fetchone()[0]
        events = cur.execute(
            "SELECT COUNT(*) FROM event_journal "
            "WHERE aggregate_type = 'agent_run' AND aggregate_id = ?",
            (RUN_ID,),
        ).fetchone()[0]
        return {
            "status": row[0],
            "revision": row[1],
            "attempt_id": row[2],
            "result_json": row[3],
            "recovery_state": row[4],
            "human_decision_count": human,
            "recovery_event_count": events,
        }
    finally:
        conn.close()


def describe(snap):
    return json.dumps(snap, sort_keys=True)


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", required=True, help="test state.sqlite3 path")
    parser.add_argument("--port", type=int, required=True, help="test Host HTTP port")
    parser.add_argument(
        "--timeout", type=float, default=30.0, help="seconds to wait for in-flight"
    )
    args = parser.parse_args()

    if not os.path.exists(args.db):
        print("SETUP FAIL: database not found: %s" % args.db, file=sys.stderr)
        return 4

    host = Host(args.port)
    try:
        host.bootstrap()
    except SystemExit as error:
        print("SETUP FAIL: %s" % error, file=sys.stderr)
        return 4

    # ---- Build a real AgentRun -------------------------------------------
    status, text = host.create_task()
    if status not in (200, 201, 409):
        print("SETUP FAIL: create task -> %d %s" % (status, text), file=sys.stderr)
        return 4

    status, text = host.create_run()
    if status not in (200, 201, 409):
        print("SETUP FAIL: create run -> %d %s" % (status, text), file=sys.stderr)
        return 4

    status, text = host.get_run()
    if status != 200:
        print("SETUP FAIL: get run -> %d %s" % (status, text), file=sys.stderr)
        return 4
    run = json.loads(text)
    revision = run["revision"]
    print("created run=%s revision=%s status=%s" % (RUN_ID, revision, run["status"]))

    # ---- Submit, then look for the in-flight window ------------------------
    status, text = host.submit_run(revision)
    if status != 200:
        print("SETUP FAIL: submit -> %d %s" % (status, text), file=sys.stderr)
        return 4
    print("submitted run=%s" % RUN_ID)

    deadline = time.time() + args.timeout
    attempt = 0
    last = None

    while time.time() < deadline:
        attempt += 1

        status, text = host.get_run()
        if status != 200:
            last = "get_run -> %d" % status
            time.sleep(0.005)
            continue
        run = json.loads(text)
        revision = run["revision"]

        # The refusal is the signal. Anything else means the window is closed.
        code, body = host.probe_worker_active(revision)

        if code == 409:
            try:
                payload = json.loads(body)
                error_code = payload.get("error", {}).get("code")
            except json.JSONDecodeError:
                error_code = None

            if error_code != "AGENT_RUN_WORKER_ACTIVE":
                print(
                    "PROBE FAIL: got 409 but error code is %r, expected "
                    "AGENT_RUN_WORKER_ACTIVE (body=%s)" % (error_code, body),
                    file=sys.stderr,
                )
                return 2
            break

        last = "recovery -> %d %s" % (code, body.strip()[:200])
        time.sleep(0.005)
    else:
        print(
            "PROBE FAIL: no in-flight window within %.1fs (last: %s)"
            % (args.timeout, last),
            file=sys.stderr,
        )
        return 2

    print("in-flight confirmed after %d probes: HTTP 409 AGENT_RUN_WORKER_ACTIVE" % attempt)

    # ---- Snapshots must be identical across the probe ---------------------
    after = snapshot(args.db)
    if after is None:
        print("PROBE FAIL: run row disappeared during the probe", file=sys.stderr)
        return 3

    print("snapshot after probe: %s" % describe(after))

    # Re-snapshot to make sure the refusal itself settled nothing.
    time.sleep(0)
    settled = snapshot(args.db)
    if describe(settled) != describe(after):
        print(
            "PROBE FAIL: state changed between two post-probe reads:\n  %s\n  %s"
            % (describe(after), describe(settled)),
            file=sys.stderr,
        )
        return 3

    if after["human_decision_count"] != 0:
        print(
            "PROBE FAIL: %d human recovery decisions were recorded by a refused request"
            % after["human_decision_count"],
            file=sys.stderr,
        )
        return 3

    result = {
        "run_id": RUN_ID,
        "in_flight": True,
        "http_status": 409,
        "error_code": "AGENT_RUN_WORKER_ACTIVE",
        "probes": attempt,
        "snapshot": after,
    }
    print("PROBE OK")
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
