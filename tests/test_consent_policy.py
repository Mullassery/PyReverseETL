"""Consent re-check before export, end to end through the Python binding.

Needs a local Postgres reachable with `psql` (skipped otherwise). Rows are
read by the real Postgres source and sent by the real webhook adapter to a
local HTTP server. The test reuses one database (`prx_consent_test`) and
overwrites its rows on every run, so nothing has to be cleaned up.
"""

import getpass
import json
import shutil
import subprocess
import sys

import pytest

_core = pytest.importorskip("pyreverseetl._core")

USER = getpass.getuser()
DATABASE = "prx_consent_test"


def _psql(db, sql):
    return subprocess.run(
        ["psql", "-q", "-h", "127.0.0.1", "-d", db, "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True,
        text=True,
        check=False,
    )


@pytest.fixture
def database():
    if shutil.which("psql") is None or _psql("postgres", "select 1").returncode != 0:
        pytest.skip("no local Postgres")
    if _psql(DATABASE, "select 1").returncode != 0:
        subprocess.run(["createdb", "-h", "127.0.0.1", DATABASE], check=False)
    # One table per test file, so their row counts never interfere.
    for table in ("audience_consent", "audience_erasure", "audience_restriction"):
        created = _psql(
            DATABASE,
            f"CREATE TABLE IF NOT EXISTS {table} (id text primary key, segment text, consent jsonb)",
        )
        assert created.returncode == 0, created.stderr
    return DATABASE


_HOOK_SERVER = """
import http.server, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        with open(sys.argv[1], "ab") as f:
            f.write(body + b"\\n")
        self.send_response(200); self.end_headers(); self.wfile.write(b"{}")
    def log_message(self, *a): pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
print(s.server_port, flush=True)
s.serve_forever()
"""


@pytest.fixture
def hook(tmp_path):
    # run_sync holds the GIL while it runs, so the receiving server must be
    # a separate process, not a thread in this one.
    log = tmp_path / "hook.log"
    log.write_bytes(b"")
    proc = subprocess.Popen(
        [sys.executable, "-c", _HOOK_SERVER, str(log)],
        stdout=subprocess.PIPE,
        text=True,
    )
    port = int(proc.stdout.readline())

    def received():
        return [json.loads(line) for line in log.read_text().splitlines() if line]

    yield f"http://127.0.0.1:{port}/hook", received
    proc.terminate()
    proc.wait(timeout=5)


def record(subject, status="active", advertising="granted", meta="granted", revision=1):
    rec = {
        "schema": "consent.v1",
        "consent_id": f"c-{subject}",
        "subject_id": subject,
        "source": "cmp",
        "policy_version": "2026.1",
        "consent_revision": revision,
        "status": status,
        "purposes": {"advertising": advertising},
        "vendors": {"meta": meta},
        "collected_at": "2026-01-01T00:00:00Z",
        "effective_at": "2026-01-01T00:00:00Z",
    }
    if status == "withdrawn":
        rec["withdrawn_at"] = "2026-02-01T00:00:00Z"
    return json.dumps(rec)


def _upsert(db, rows, table="audience_consent"):
    values = ",".join(
        f"('{i}', 'vip', {('$$' + c + '$$::jsonb') if c else 'NULL'})" for i, c in rows
    )
    result = _psql(
        db,
        f"INSERT INTO {table} VALUES {values} "
        "ON CONFLICT (id) DO UPDATE SET segment = EXCLUDED.segment, consent = EXCLUDED.consent",
    )
    assert result.returncode == 0, result.stderr


def test_only_consented_rows_are_exported_and_replays_recheck(database, hook, tmp_path):
    url, received = hook
    _upsert(
        database,
        [
            ("u1", record("u1")),
            ("u2", record("u2", advertising="denied")),
            ("u3", record("u3", meta="denied")),
            ("u4", None),
        ],
    )

    def sync():
        return _core.run_sync(
            source_type="postgres",
            source_config=json.dumps(
                {
                    "host": "127.0.0.1",
                    "port": 5432,
                    "database": database,
                    "username": USER,
                    "password": "",
                    "table": "audience_consent",
                }
            ),
            destination_type="webhook",
            destination_config=json.dumps({"url": url, "auth": {"type": "none"}}),
            idempotency_store_path=str(tmp_path / "ledger.db"),
            dlq_store_path=str(tmp_path / "dlq.db"),
            consent_policy=json.dumps({"purpose": "advertising", "vendor": "meta"}),
        )

    first = sync()
    assert first.rows_written == 1
    assert first.rows_suppressed_consent == 3
    assert dict(first.consent_suppressions) == {
        "consent:DENY:purpose_denied": 1,
        "consent:DENY:vendor_denied": 1,
        "consent:UNKNOWN:no_record": 1,
    }
    assert len(received()) == 1
    assert "consent" not in json.dumps(received()[0])

    # u1 withdraws. The exported payload is unchanged, so the idempotency
    # ledger alone would skip it; the consent re-check suppresses it first.
    _upsert(database, [("u1", record("u1", status="withdrawn", revision=2))])
    replay = sync()
    assert replay.rows_written == 0
    assert replay.rows_skipped_idempotent == 0
    assert replay.consent_suppressions["consent:DENY:withdrawn"] == 1
    assert len(received()) == 1


def test_invalid_consent_policy_is_rejected():
    with pytest.raises(ValueError, match="unknown consent purpose"):
        _core.run_sync(
            source_type="postgres",
            source_config="{}",
            destination_type="webhook",
            destination_config="{}",
            consent_policy=json.dumps({"purpose": "fun"}),
        )


def test_create_activation_stores_the_consent_policy(monkeypatch, tmp_path):
    from cryptography.fernet import Fernet
    from pyreverseetl.cli import CLIInterface

    monkeypatch.setenv("PYREVERSEETL_STATE_PATH", str(tmp_path / "state.json"))
    monkeypatch.setenv("PYREVERSEETL_STATE_KEY", Fernet.generate_key().decode())
    cli = CLIInterface()
    cli.create_workflow("wf", "wf", "postgres", "audience", {})
    policy = {"purpose": "advertising", "vendor": "meta"}
    assert (
        cli.create_activation("act", "wf", "webhook", consent_policy=policy)["status"]
        == "success"
    )
    assert cli.activations["act"]["consent_policy"] == policy
