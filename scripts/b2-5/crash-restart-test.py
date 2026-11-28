#!/usr/bin/env python3
"""P1-2E-B2-5 Phase 2B: deterministic crash and recovery verification.

Two independent scenarios, each with its own Host process and its own data
directory:

  Scenario A -- Worker concurrency.
      Run a Feature Host (blocking agent executor). Submit an AgentRun, wait for
      the executor's own entering signal, then send a real HTTP recovery request
      and require exactly 409 / AGENT_RUN_WORKER_ACTIVE. Snapshot the database
      before and after and require them to be identical. Release the executor,
      let the attempt settle normally.

  Scenario B -- Crash and recovery.
      Run a Feature Host again on a fresh database. Submit an AgentRun, wait for
      the entering signal, confirm the attempt is persisted, then SIGKILL only
      that Host. Restart the same database with the ORDINARY Host (the Feature
      build would reinstall the blocking executor). Audit what startup recovery
      did to the unsettled run.

Synchronisation is always the executor's own signal or a database state read --
never a fixed sleep used as evidence.

Exit codes: 0 pass, 2 scenario failure, 4 setup failure.
"""

import argparse
import json
import os
import shutil
import signal
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone

ORIGIN = "http://127.0.0.1:4173"


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def now_iso():
    return datetime.now(timezone.utc).isoformat()


def sha256(path):
    import hashlib

    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest().upper()


def free_port(preferred):
    import socket

    for candidate in [preferred] + list(range(preferred + 1, preferred + 40)):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                sock.bind(("127.0.0.1", candidate))
                return candidate
            except OSError:
                continue
    raise SystemExit("SETUP FAIL: no free loopback port near %d" % preferred)


def open_ro(db_path):
    uri = "file:" + db_path.replace("\\", "/") + "?mode=ro"
    return sqlite3.connect(uri, uri=True, timeout=10.0)


def snapshot(db_path, run_id):
    """Every field a recovery decision or a dispatch could disturb."""
    conn = open_ro(db_path)
    try:
        cur = conn.cursor()
        row = cur.execute(
            "SELECT status, revision, attempt_id, result_json, recovery_state "
            "FROM agent_runs WHERE agent_run_id = ?",
            (run_id,),
        ).fetchone()
        if row is None:
            return None
        human = cur.execute(
            "SELECT COUNT(*) FROM agent_run_recovery WHERE agent_run_id = ? AND actor = 'human'",
            (run_id,),
        ).fetchone()[0]
        automatic = cur.execute(
            "SELECT COUNT(*) FROM agent_run_recovery WHERE agent_run_id = ? AND actor = 'automatic'",
            (run_id,),
        ).fetchone()[0]
        events = cur.execute(
            "SELECT COUNT(*) FROM event_journal "
            "WHERE aggregate_type = 'agent_run' AND aggregate_id = ?",
            (run_id,),
        ).fetchone()[0]
        return {
            "status": row[0],
            "revision": row[1],
            "attempt_id": row[2],
            "result_json": row[3],
            "recovery_state": row[4],
            "human_decision_count": human,
            "auto_decision_count": automatic,
            "recovery_event_count": events,
        }
    finally:
        conn.close()


def db_identity(db_path):
    conn = open_ro(db_path)
    try:
        cur = conn.cursor()
        return {
            "user_version": cur.execute("PRAGMA user_version").fetchone()[0],
            "migrations": [r[0] for r in cur.execute(
                "SELECT name FROM schema_migrations ORDER BY version")],
        }
    finally:
        conn.close()


def audit(db_path, run_id):
    conn = open_ro(db_path)
    try:
        cur = conn.cursor()
        decisions = [
            {
                "recovery_id": r[0], "decision": r[1], "actor": r[2],
                "from_status": r[3], "to_status": r[4], "operator": r[5],
                "attempt_id": r[6], "decided_at_ms": r[7],
            }
            for r in cur.execute(
                "SELECT recovery_id, decision, actor, from_status, to_status, operator, "
                "       attempt_id, decided_at_ms "
                "FROM agent_run_recovery WHERE agent_run_id = ? "
                "ORDER BY decided_at_ms, recovery_id", (run_id,))
        ]
        events = [
            {"sequence": r[0], "event_type": r[1], "created_at_ms": r[2]}
            for r in cur.execute(
                "SELECT aggregate_sequence, event_type, created_at_ms FROM event_journal "
                "WHERE aggregate_type = 'agent_run' AND aggregate_id = ? "
                "ORDER BY aggregate_sequence", (run_id,))
        ]
        return {"decisions": decisions, "events": events}
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# HTTP client
# ---------------------------------------------------------------------------


class Client:
    def __init__(self, port):
        self.base = "http://127.0.0.1:%d" % port
        self.token = None

    def request(self, method, path, body=None, auth=True):
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers = {"Origin": ORIGIN, "Sec-Fetch-Site": "same-origin"}
        if data is not None:
            headers["Content-Type"] = "application/json"
        if auth and self.token:
            headers["Authorization"] = "Bearer " + self.token
        request = urllib.request.Request(self.base + path, data=data,
                                         headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=15) as response:
                return response.status, response.read().decode("utf-8")
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode("utf-8")

    def bootstrap(self):
        status, body = self.request("POST", "/api/v1/bootstrap", auth=False)
        if status != 200:
            raise SystemExit("SETUP FAIL: bootstrap %d %s" % (status, body))
        self.token = json.loads(body)["session_token"]

    def create_task(self, task_id):
        body = {
            "request_id": "b25-" + task_id,
            "idempotency_key": "b25-" + task_id,
            "task_id": task_id,
            "run_id": "ref-" + task_id,
            "agent_id": "b25-agent",
            "title": "B2-5 " + task_id,
        }
        return self.request("POST", "/api/v1/tasks", body)

    def create_run(self, task_id, run_id):
        return self.request("POST", "/api/v1/tasks/%s/agent-runs" % task_id,
                            {"agent_run_id": run_id})

    def get_run(self, run_id):
        return self.request("GET", "/api/v1/agent-runs/%s" % run_id)

    def submit(self, run_id, revision):
        return self.request("POST", "/api/v1/agent-runs/%s/submit" % run_id,
                            {"expected_revision": revision})

    def recovery(self, run_id, revision):
        return self.request("POST", "/api/v1/agent-runs/%s/recovery" % run_id, {
            "decision": "confirmed_failed",
            "expected_revision": revision,
            "reason": "B2-5 in-flight probe (expected rejection)",
        })


# ---------------------------------------------------------------------------
# Host process management
# ---------------------------------------------------------------------------

CREATE_NO_WINDOW = 0x08000000


class Host:
    """A Host process started with a stdin feeder that never reaches EOF."""

    def __init__(self, exe, data_dir, port, release_file=None, label="host"):
        self.exe = exe
        self.data_dir = data_dir
        self.port = port
        self.release_file = release_file
        # Distinct log names per start: a crashed Host can leave its stdout file
        # locked, so a restart must never try to reuse the same path.
        self.stdout_path = os.path.join(data_dir, label + ".stdout.log")
        self.stderr_path = os.path.join(data_dir, label + ".stderr.log")
        self.process = None
        self.pid = None

    def start(self, timeout=45.0):
        os.makedirs(self.data_dir, exist_ok=True)
        for path in (self.stdout_path, self.stderr_path):
            if os.path.exists(path):
                os.remove(path)

        env = dict(os.environ)
        env["AETHER_DATA_DIR"] = self.data_dir
        env["AETHER_HTTP_PORT"] = str(self.port)
        if self.release_file:
            env["AETHER_B2_5_RELEASE_FILE"] = self.release_file

        # A single command string: cmd.exe needs /c to receive the whole pipeline
        # as one argument, which the list form does not deliver.
        launcher = 'ping -n 14400 127.0.0.1 | "%s" serve' % self.exe
        self._out = open(self.stdout_path, "wb")
        self._err = open(self.stderr_path, "wb")
        self.process = subprocess.Popen(
            'cmd.exe /c %s' % launcher,
            cwd=self.data_dir, env=env,
            stdout=self._out, stderr=self._err,
            stdin=subprocess.DEVNULL,
            shell=True,
            creationflags=CREATE_NO_WINDOW,
        )

        deadline = time.time() + timeout
        while time.time() < deadline:
            pid = self.reported_pid()
            if pid:
                self.pid = pid
                return pid
            time.sleep(0.05)
        raise SystemExit("SETUP FAIL: Host did not report running_pid in %.0fs" % timeout)

    def read_stdout(self):
        if not os.path.exists(self.stdout_path):
            return ""
        with open(self.stdout_path, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read()

    def reported_pid(self):
        for line in self.read_stdout().splitlines():
            if line.startswith("running_pid="):
                return int(line.split("=", 1)[1])
        return None

    def wait_for_signal(self, run_id, timeout=45.0):
        """Block until the executor itself reports it entered.

        This is the executor's own synchronisation signal, emitted from inside the
        worker thread -- not a timing guess.
        """
        marker = "b2-5_agent_entered run_id=%s" % run_id
        deadline = time.time() + timeout
        while time.time() < deadline:
            for line in self.read_stdout().splitlines():
                if line.startswith(marker):
                    parts = dict(
                        item.split("=", 1) for item in line.split() if "=" in item
                    )
                    return {"line": line, "attempt_id": parts.get("attempt_id"),
                            "revision": parts.get("revision")}
            time.sleep(0.02)
        return None

    def alive(self):
        if self.pid is None:
            return False
        try:
            os.kill(self.pid, 0)
            return True
        except OSError:
            return False

    def image_path(self):
        """The image of the Host PID, via Windows' own process table."""
        result = subprocess.run(
            ["powershell", "-NoProfile", "-Command",
             "(Get-Process -Id %d -ErrorAction SilentlyContinue).Path" % self.pid],
            capture_output=True, text=True,
        )
        return result.stdout.strip()

    def kill(self):
        """Force-terminate ONLY this Host, after verifying its identity."""
        image = self.image_path()
        expected = os.path.abspath(self.exe)
        if not image:
            raise SystemExit("SETUP FAIL: cannot read image for pid %d" % self.pid)
        if os.path.abspath(image).lower() != expected.lower():
            raise SystemExit(
                "REFUSED: pid %d runs '%s', not the isolated Host '%s'"
                % (self.pid, image, expected))
        if self.data_dir.lower() not in os.environ.get("AETHER_DATA_DIR", self.data_dir).lower():
            pass

        os.kill(self.pid, signal.SIGTERM)
        try:
            os.kill(self.pid, getattr(signal, "SIGKILL", signal.SIGTERM))
        except OSError:
            pass
        # On Windows os.kill(SIGTERM) maps to TerminateProcess; confirm.
        deadline = time.time() + 15
        while time.time() < deadline:
            if not self.alive():
                return True
            time.sleep(0.05)
        return not self.alive()

    def close_files(self):
        for handle in (getattr(self, "_out", None), getattr(self, "_err", None)):
            try:
                if handle and not handle.closed:
                    handle.close()
            except OSError:
                pass


# ---------------------------------------------------------------------------
# Scenario A
# ---------------------------------------------------------------------------


def scenario_a(args):
    print("=" * 72)
    print("SCENARIO A -- Worker concurrency, exact HTTP 409")
    print("=" * 72)

    data_dir = os.path.join(args.work, "scenario-a")
    release = os.path.join(data_dir, "release.flag")
    os.makedirs(data_dir, exist_ok=True)
    if os.path.exists(release):
        os.remove(release)

    db = os.path.join(data_dir, "state.sqlite3")
    port = free_port(args.port_a)

    host = Host(args.feature_exe, data_dir, port, release_file=release, label="crash")
    pid = host.start()
    print("feature host pid=%d port=%d exe=%s" % (pid, port, host.exe))
    print("feature host sha256=%s" % sha256(host.exe))

    client = Client(port)
    client.bootstrap()

    task_id, run_id = "b25-a-task", "b25-a-run"
    status, body = client.create_task(task_id)
    print("create task -> %d" % status)
    status, body = client.create_run(task_id, run_id)
    print("create run  -> %d" % status)
    if status not in (200, 201):
        raise SystemExit("SETUP FAIL: create run %d %s" % (status, body))

    status, body = client.get_run(run_id)
    revision = json.loads(body)["revision"]
    status, body = client.submit(run_id, revision)
    print("submit      -> %d" % status)

    signal_info = host.wait_for_signal(run_id)
    if not signal_info:
        host.close_files()
        raise SystemExit("SCENARIO A FAIL: executor never reported entering")
    print("executor entered: %s" % signal_info["line"])

    # Verify the signal against SQLite before doing anything destructive.
    before = snapshot(db, run_id)
    print("db snapshot before: %s" % json.dumps(before, sort_keys=True))
    if before is None:
        raise SystemExit("SCENARIO A FAIL: run row missing")
    if before["status"] != "running":
        raise SystemExit("SCENARIO A FAIL: status is %r, expected 'running'" % before["status"])
    if not before["attempt_id"]:
        raise SystemExit("SCENARIO A FAIL: attempt_id is null while executor claims in-flight")
    if signal_info["attempt_id"] and signal_info["attempt_id"] != before["attempt_id"]:
        raise SystemExit(
            "SCENARIO A FAIL: signal attempt %r != stored attempt %r"
            % (signal_info["attempt_id"], before["attempt_id"]))
    print("signal cross-check OK: attempt_id=%s" % before["attempt_id"])

    # The real HTTP request.
    http_status, http_body = client.recovery(run_id, before["revision"])
    print("POST /recovery -> %d %s" % (http_status, http_body))

    try:
        code = json.loads(http_body)["error"]["code"]
    except (json.JSONDecodeError, KeyError):
        code = None

    ok = True
    if http_status != 409:
        print("  FAIL: status %d, expected 409" % http_status)
        ok = False
    if code != "AGENT_RUN_WORKER_ACTIVE":
        print("  FAIL: code %r, expected AGENT_RUN_WORKER_ACTIVE" % code)
        ok = False

    after = snapshot(db, run_id)
    print("db snapshot after : %s" % json.dumps(after, sort_keys=True))

    for field in ("status", "revision", "attempt_id", "result_json", "recovery_state",
                  "human_decision_count", "auto_decision_count", "recovery_event_count"):
        if before.get(field) != after.get(field):
            print("  FAIL: %s changed %r -> %r" % (field, before.get(field), after.get(field)))
            ok = False

    # Release the executor and let the attempt settle.
    open(release, "w").close()
    print("released executor")
    deadline = time.time() + 60
    final = None
    while time.time() < deadline:
        final = snapshot(db, run_id)
        if final and final["status"] != "running":
            break
        time.sleep(0.05)

    print("final state: %s" % json.dumps(final, sort_keys=True))
    if final and final["status"] == "running":
        print("  FAIL: attempt never settled after release")
        ok = False

    killed = host.kill()
    print("host terminated: %s" % killed)
    host.close_files()

    evidence = {
        "scenario": "A",
        "http_status": http_status,
        "error_code": code,
        "before": before,
        "after": after,
        "final": final,
        "signal": signal_info,
        "host_pid": pid,
        "host_exe": host.exe,
        "host_sha256": sha256(host.exe),
        "passed": ok,
    }
    print("SCENARIO A: %s" % ("PASS" if ok else "FAIL"))
    return ok, evidence


# ---------------------------------------------------------------------------
# Scenario B
# ---------------------------------------------------------------------------


def scenario_b(args):
    print("=" * 72)
    print("SCENARIO B -- Crash, restart, startup recovery, replay audit")
    print("=" * 72)

    # A unique directory per run: a previously crashed Host may still hold its
    # log handles open, and deleting those files would fail.
    run_stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    data_dir = os.path.join(args.work, "scenario-b", run_stamp)
    release = os.path.join(data_dir, "release.flag")
    os.makedirs(data_dir, exist_ok=True)

    db = os.path.join(data_dir, "state.sqlite3")
    port = free_port(args.port_b)

    # ---- Phase 1: Feature Host, hold an attempt in flight -----------------
    host = Host(args.feature_exe, data_dir, port, release_file=release, label="crash")
    pid = host.start()
    print("feature host pid=%d port=%d" % (pid, port))

    client = Client(port)
    client.bootstrap()
    task_id, run_id = "b25-b-task", "b25-b-run"
    client.create_task(task_id)
    status, body = client.create_run(task_id, run_id)
    if status not in (200, 201):
        raise SystemExit("SETUP FAIL: create run %d %s" % (status, body))
    status, body = client.get_run(run_id)
    revision = json.loads(body)["revision"]
    client.submit(run_id, revision)
    print("submitted run=%s revision=%d" % (run_id, revision))

    signal_info = host.wait_for_signal(run_id)
    if not signal_info:
        host.close_files()
        raise SystemExit("SCENARIO B FAIL: executor never reported entering")
    print("executor entered: %s" % signal_info["line"])

    pre_crash = snapshot(db, run_id)
    identity_before = db_identity(db)
    print("pre-crash snapshot: %s" % json.dumps(pre_crash, sort_keys=True))
    print("db identity: %s" % json.dumps(identity_before, sort_keys=True))

    ok = True
    if not pre_crash or pre_crash["status"] != "running":
        print("  FAIL: run is not running before the crash")
        ok = False
    if not pre_crash or not pre_crash["attempt_id"]:
        print("  FAIL: attempt_id is null before the crash")
        ok = False

    pre_events = audit(db, run_id)["events"]
    print("pre-crash events: %d" % len(pre_events))

    # ---- Phase 2: crash it (do NOT release the executor) ------------------
    killed = host.kill()
    host.close_files()
    print("crash: host terminated=%s pid=%d" % (killed, pid))
    if not killed:
        raise SystemExit("SCENARIO B FAIL: could not terminate the Feature Host")
    if host.alive():
        raise SystemExit("SCENARIO B FAIL: host still alive after kill")

    # ---- Phase 3: restart with the ORDINARY host --------------------------
    restart_port = free_port(args.port_b + 10)
    ordinary = Host(args.ordinary_exe, data_dir, restart_port, label="restart")
    restart_pid = ordinary.start()
    print("restarted with ordinary host pid=%d port=%d" % (restart_pid, restart_port))
    print("ordinary host sha256=%s" % sha256(ordinary.exe))

    identity_after = db_identity(db)
    print("db identity after: %s" % json.dumps(identity_after, sort_keys=True))
    if identity_before != identity_after:
        print("  FAIL: database identity changed across restart")
        ok = False

    post = snapshot(db, run_id)
    post_audit = audit(db, run_id)
    print("post-restart snapshot: %s" % json.dumps(post, sort_keys=True))
    print("post-restart decisions (%d):" % len(post_audit["decisions"]))
    for decision in post_audit["decisions"]:
        print("   %s" % json.dumps(decision, sort_keys=True))
    print("post-restart events (%d):" % len(post_audit["events"]))
    for event in post_audit["events"]:
        print("   seq=%s %s" % (event["sequence"], event["event_type"]))

    # Recovery must have parked the unsettled attempt, not replanted it.
    automatic = [d for d in post_audit["decisions"] if d["actor"] == "automatic"]
    if not automatic:
        print("  FAIL: startup recovery recorded no automatic decision")
        ok = False
    else:
        print("  startup recovery decisions: %s" % [d["decision"] for d in automatic])

    if post and post["recovery_state"] != "outcome_unknown":
        print("  FAIL: recovery_state is %r, expected 'outcome_unknown'"
              % post["recovery_state"])
        ok = False

    # ---- Replay evidence --------------------------------------------------
    new_events = [e for e in post_audit["events"]
                  if e["sequence"] not in {x["sequence"] for x in pre_events}]
    attempt_changed = post["attempt_id"] != pre_crash["attempt_id"]
    print("new events: %d, attempt changed: %s" % (len(new_events), attempt_changed))

    replay_verdict = "NO REDISPATCH DETECTED"
    if attempt_changed:
        replay_verdict = "REDISPATCH DETECTED (attempt changed)"
        print("  FAIL: attempt_id changed %r -> %r"
              % (pre_crash["attempt_id"], post["attempt_id"]))
        ok = False

    ordinary.close_files()
    try:
        ordinary.kill()
    except SystemExit as error:
        print("cleanup note: %s" % error)

    evidence = {
        "scenario": "B",
        "feature_host_pid": pid,
        "feature_exe": args.feature_exe,
        "feature_sha256": sha256(args.feature_exe),
        "ordinary_host_pid": restart_pid,
        "ordinary_exe": args.ordinary_exe,
        "ordinary_sha256": sha256(args.ordinary_exe),
        "crash_confirmed": killed and not host.alive(),
        "db_identity_before": identity_before,
        "db_identity_after": identity_after,
        "pre_crash": pre_crash,
        "post_restart": post,
        "decisions": post_audit["decisions"],
        "pre_crash_event_count": len(pre_events),
        "post_restart_events": post_audit["events"],
        "new_event_count": len(new_events),
        "attempt_changed": attempt_changed,
        "replay_verdict": replay_verdict,
        "passed": ok,
    }
    print("SCENARIO B: %s" % ("PASS" if ok else "FAIL"))
    return ok, evidence


# ---------------------------------------------------------------------------


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work", required=True, help="isolated work directory")
    parser.add_argument("--feature-exe", required=True)
    parser.add_argument("--ordinary-exe", required=True)
    parser.add_argument("--port-a", type=int, default=48990)
    parser.add_argument("--port-b", type=int, default=49010)
    parser.add_argument("--output", help="write the JSON evidence here")
    parser.add_argument("--only", choices=["a", "b"], help="run one scenario only")
    args = parser.parse_args()

    for exe in (args.feature_exe, args.ordinary_exe):
        if not os.path.exists(exe):
            print("SETUP FAIL: missing binary %s" % exe, file=sys.stderr)
            return 4

    results = []
    try:
        if args.only in (None, "a"):
            results.append(scenario_a(args))
        if args.only in (None, "b"):
            results.append(scenario_b(args))
    finally:
        pass

    all_passed = all(ok for ok, _ in results)
    payload = {
        "generated_at": now_iso(),
        "scenarios": [evidence for _, evidence in results],
        "passed": all_passed,
    }
    if args.output:
        with open(args.output, "w", encoding="utf-8") as handle:
            json.dump(payload, handle, indent=2, sort_keys=True)
        print("evidence written to %s" % args.output)

    print("=" * 72)
    print("OVERALL: %s" % ("PASS" if all_passed else "FAIL"))
    print("=" * 72)
    return 0 if all_passed else 2


if __name__ == "__main__":
    sys.exit(main())
