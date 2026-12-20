"""PAIF output and exit codes of `pyreverseetl execute`.

The end-to-end test needs a local Postgres reachable with `psql` (skipped
otherwise): rows are read by the real Postgres source and sent by the real
webhook adapter to a local server that rejects one of them.
"""

import getpass
import json
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from cryptography.fernet import Fernet
from pyreverseetl import paif_report

jsonschema = pytest.importorskip("jsonschema")
SCHEMA = json.loads((Path(__file__).parent / "paif-1.0.schema.json").read_text())
USER = getpass.getuser()
DATABASE = "prx_consent_test"
TABLE = "audience_paif"


def _valid(doc):
    jsonschema.validate(doc, SCHEMA)
    return doc


_KEYS: dict = {}


def _key(state):
    return _KEYS.setdefault(str(state), Fernet.generate_key().decode())


def _run(state, *args, env=None):
    return subprocess.run(
        [sys.executable, "-m", "pyreverseetl.cli", *args],
        capture_output=True,
        text=True,
        env={
            "PYREVERSEETL_STATE_PATH": str(state),
            # one key per state file, so the OS keyring is never touched
            "PYREVERSEETL_STATE_KEY": _key(state),
            "PATH": "/usr/bin:/bin",
            **(env or {}),
        },
        check=False,
    )


def _doc(activation_id, result, activation=None, workflow=None):
    doc = paif_report.new_document(["execute", activation_id], activation_id)
    paif_report.add_run(doc, activation_id, result, activation=activation, workflow=workflow)
    return doc, _valid(json.loads(doc.dumps()))


def _rules(doc):
    return {f["rule_id"]: f for f in doc["findings"]}


def test_successful_run_reports_counts_and_links_table_and_destination():
    result = {
        "status": "success",
        "run_id": "r1",
        "rows_read": 10,
        "rows_synced": 7,
        "rows_failed": 3,
        "rows_dead_lettered": 2,
        "rows_skipped_idempotent": 3,
        "rows_suppressed_consent": 1,
        "consent_suppressions": {"purpose_denied": 1},
        "rows_suppressed_erasure": 0,
        "rows_suppressed_restriction": 0,
        "compliance_violations": ["email not masked"],
        "schema_changes": ["added column tier"],
    }
    workflow = {"table": "marts.customer_ltv"}
    activation = {"destination": "hubspot", "consent_policy": {"purpose": "advertising"}}
    obj, doc = _doc("ltv_to_hubspot", result, activation, workflow)
    rules = _rules(doc)
    assert set(rules) == {
        "REVERSE_ETL.ROWS.FAILED",
        "REVERSE_ETL.ROWS.DEAD_LETTERED",
        "REVERSE_ETL.COMPLIANCE.VIOLATION",
        "REVERSE_ETL.SCHEMA.CHANGED",
        "REVERSE_ETL.ROWS.SUPPRESSED",
    }
    related = rules["REVERSE_ETL.ROWS.FAILED"]["related_resources"]
    assert {"id": "dataset:marts.customer_ltv", "relation": "upstream", "distance": 1} in related
    assert {"id": "reverse_etl.destination:hubspot", "relation": "downstream", "distance": 1} in related
    counts = {c["stage"]: c["count"] for c in doc["counts"]}
    assert counts == {"input": 10, "output": 7, "rejected": 3, "deduplicated": 3}
    assert paif_report.exit_code(obj, "high") == 1
    assert paif_report.exit_code(obj, "critical") == 0


def test_no_consent_policy_is_reported():
    result = {"status": "success", "rows_read": 1, "rows_synced": 1}
    _obj, doc = _doc("a", result, {"destination": "webhook"}, {"table": "t"})
    assert "REVERSE_ETL.CONSENT.NOT_ENFORCED" in _rules(doc)
    assert {"kind": "consent", "passed": False} in [
        {k: c[k] for k in ("kind", "passed")} for c in doc["checks"]
    ]


def test_blocked_and_failed_runs_are_high():
    blocked = {
        "status": "error",
        "message": "Blocked by validation gate",
        "validation": {"reason": "validation report did not pass", "violations": ["x"]},
    }
    _o, doc = _doc("a", blocked)
    finding = _rules(doc)["REVERSE_ETL.ACTIVATION.BLOCKED"]
    assert finding["severity"] == "high"
    assert finding["evidence"]["issues"] == ["x"]

    _o, doc = _doc("a", {"status": "error", "message": "Sync failed: connection refused"})
    assert _rules(doc)["REVERSE_ETL.ACTIVATION.FAILED"]["evidence"]["error"].endswith("refused")


def _setup(state, source_config, url):
    created = _run(state, "create-workflow", "wf", "wf", "postgres", TABLE, "--source-config", json.dumps(source_config))
    assert created.returncode == 0, created.stdout + created.stderr
    act = _run(
        state,
        "create-activation",
        "act",
        "wf",
        "webhook",
        "--dest-config",
        json.dumps({"url": url, "auth": {"type": "none"}}),
    )
    assert act.returncode == 0, act.stdout + act.stderr


def test_unknown_activation_exits_2(tmp_path):
    proc = _run(tmp_path / "state.json", "execute", "nope")
    assert proc.returncode == 2, proc.stdout


def test_blocked_run_exits_1_and_writes_paif(tmp_path):
    state = tmp_path / "state.json"
    _setup(state, {"host": "127.0.0.1", "database": "x", "username": "u", "password": "", "table": TABLE}, "http://127.0.0.1:1/hook")
    report = tmp_path / "gate.json"
    report.write_text(json.dumps({"passed": False, "violations": ["amount < 0"]}))
    out = tmp_path / "run.paif.json"
    inbox = tmp_path / "inbox"
    proc = _run(
        state, "execute", "act", "--validation-report", str(report), "--paif", str(out),
        env={"PAIF_OUTPUT_DIR": str(inbox)},
    )
    # Before: printed the error and exited 0, so a scheduler saw success.
    assert proc.returncode == 1, proc.stdout + proc.stderr
    doc = _valid(json.loads(out.read_text()))
    assert doc["findings"][0]["rule_id"] == "REVERSE_ETL.ACTIVATION.BLOCKED"
    assert doc["findings"][0]["resource"]["id"] == "reverse_etl.activation:act"
    assert len(list(inbox.glob("pyreverseetl-*.paif.json"))) == 1

    # Without --paif the exit code still says the run did not happen.
    assert _run(state, "execute", "act", "--validation-report", str(report)).returncode == 1


def test_bad_flags_exit_2(tmp_path):
    state = tmp_path / "state.json"
    assert _run(state, "execute", "nope", "--fail-on", "loud").returncode == 2
    _setup(state, {"host": "127.0.0.1", "database": "x", "username": "u", "password": "", "table": TABLE}, "http://127.0.0.1:1/hook")
    report = tmp_path / "gate.json"
    report.write_text(json.dumps({"passed": False}))
    proc = _run(state, "execute", "act", "--validation-report", str(report), "--paif", "-")
    assert proc.returncode == 2


_HOOK_SERVER = """
import http.server, json, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        bad = b'"reject"' in body
        self.send_response(400 if bad else 200); self.end_headers()
        self.wfile.write(b'{"error":"rejected"}' if bad else b"{}")
    def log_message(self, *a): pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
print(s.server_port, flush=True)
s.serve_forever()
"""


def _psql(db, sql):
    return subprocess.run(
        ["psql", "-q", "-h", "127.0.0.1", "-d", db, "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True,
        text=True,
        check=False,
    )


def test_real_sync_dead_letters_a_rejected_row(tmp_path):
    pytest.importorskip("pyreverseetl._core")
    if shutil.which("psql") is None or _psql("postgres", "select 1").returncode != 0:
        pytest.skip("no local Postgres")
    if _psql(DATABASE, "select 1").returncode != 0:
        subprocess.run(["createdb", "-h", "127.0.0.1", DATABASE], check=False)
    for sql in (
        f"CREATE TABLE IF NOT EXISTS {TABLE} (id text primary key, segment text)",
        f"DELETE FROM {TABLE}",
        f"INSERT INTO {TABLE} VALUES ('u1','vip'),('u2','reject'),('u3','vip')",
    ):
        done = _psql(DATABASE, sql)
        assert done.returncode == 0, done.stderr
    hook = subprocess.Popen([sys.executable, "-c", _HOOK_SERVER], stdout=subprocess.PIPE, text=True)
    try:
        port = int(hook.stdout.readline())
        state = tmp_path / "state.json"
        source = {"host": "127.0.0.1", "port": 5432, "database": DATABASE, "username": USER, "password": "", "table": TABLE}
        _setup(state, source, f"http://127.0.0.1:{port}/hook")
        out = tmp_path / "run.paif.json"
        proc = _run(state, "execute", "act", "--dlq-store", str(tmp_path / "dlq.db"), "--paif", str(out))
        result = json.loads(proc.stdout.strip().splitlines()[-1])
        assert result["status"] == "partial_failure", result
        # the engine counts a dead-lettered row as failed too
        assert result["rows_failed"] == 1 and result["rows_dead_lettered"] == 1, result
        doc = _valid(json.loads(out.read_text()))
        counts = {c["stage"]: c["count"] for c in doc["counts"]}
        assert counts["input"] == 3 and counts["output"] == 2 and counts["rejected"] == 1
        rules = _rules(doc)
        assert "REVERSE_ETL.CONSENT.NOT_ENFORCED" in rules
        # kept for replay is medium, so the default --fail-on high passes
        assert "REVERSE_ETL.ROWS.FAILED" not in rules
        assert rules["REVERSE_ETL.ROWS.DEAD_LETTERED"]["severity"] == "medium"
        assert proc.returncode == 0, proc.stdout + proc.stderr

        # without a dead-letter queue the refused row is lost: high, exit 1
        out2 = tmp_path / "lost.paif.json"
        proc = _run(state, "execute", "act", "--paif", str(out2))
        lost = _rules(_valid(json.loads(out2.read_text())))
        assert lost["REVERSE_ETL.ROWS.FAILED"]["evidence"]["rows_not_kept"] == 1
        assert proc.returncode == 1, proc.stdout + proc.stderr
        assert {"id": f"dataset:{TABLE}", "relation": "upstream", "distance": 1} in next(iter(rules.values()))["related_resources"]
    finally:
        hook.terminate()
        hook.wait(timeout=5)


class _Result:
    def __init__(self, written, failed, skipped=0):
        self.rows_written, self.rows_failed = written, failed
        self.rows_skipped_idempotent = skipped


@pytest.mark.parametrize(
    "written, failed, dead, skipped, status, code",
    [
        (3, 0, 0, 0, "success", 0),
        (0, 0, 0, 0, "success", 0),  # nothing to send is not a failure
        (2, 1, 1, 0, "partial_failure", 0),  # kept for replay
        (2, 1, 0, 0, "partial_failure", 1),  # lost
        (0, 1, 1, 9, "partial_failure", 0),  # the rest arrived in an earlier run
        (0, 3, 0, 0, "failed", 1),
        (0, 3, 3, 0, "failed", 1),  # kept, but nothing arrived
    ],
)
def test_status_and_exit_code_follow_refused_rows(written, failed, dead, skipped, status, code):
    from pyreverseetl.cli import _delivery_exit_code, _run_status

    assert _run_status(_Result(written, failed, skipped)) == status
    result = {
        "status": status,
        "rows_read": written + failed + skipped,
        "rows_synced": written,
        "rows_failed": failed,
        "rows_dead_lettered": dead,
    }
    assert _delivery_exit_code(result) == code
    # --paif must agree with the plain exit code.
    obj, _ = _doc("a", result, {"destination": "webhook", "consent_policy": {}}, {"table": "t"})
    assert paif_report.exit_code(obj, "high") == code


def test_scheduled_job_fails_when_every_row_is_refused(tmp_path):
    from pyreverseetl import ops

    class Cli:
        state_path = str(tmp_path / "state.json")

        def execute_activation(self, *_args, **_kwargs):
            return {"status": "failed", "message": "0 rows written to webhook, 3 refused"}

    job = {"name": "sync", "run": "execute", "with": {"activation": "a"}}
    assert ops.run_job(Cli(), job)["outcome"] == "failed"
