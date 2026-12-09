"""pyreverseetl ops: backups, restore with DLQ erasure purge, YAML config,
privacy checks and the scheduler. No Rust engine or network needed."""

from __future__ import annotations

import io
import json
import os
import sqlite3
from datetime import datetime, timedelta, timezone

import pytest
from pyreverseetl import ops
from pyreverseetl.secure_state import load_state, save_state

KEY = os.urandom(32)
NOW = datetime(2026, 12, 9, 2, 0, tzinfo=timezone.utc)
STATE_KEY = (
    "Zm9yLXRlc3RzLW9ubHktZm9yLXRlc3RzLW9ubHktMDA="  # 32-byte Fernet key, tests only
)


@pytest.fixture
def env(tmp_path, monkeypatch):
    monkeypatch.setenv("PYREVERSEETL_STATE_KEY", STATE_KEY)
    state = str(tmp_path / "state.json")
    save_state(
        state,
        {
            "workflows": {
                "wf": {
                    "id": "wf",
                    "name": "W",
                    "source": "postgres",
                    "table": "t",
                    "source_config": {"host": "db", "password": "pw-src"},
                }
            },
            "activations": {
                "act": {
                    "id": "act",
                    "workflow_id": "wf",
                    "destination": "webhook",
                    "destination_config": {
                        "url": "https://hook",
                        "auth": {"token": "tok-1"},
                    },
                }
            },
            "runs": {},
        },
    )
    dlq = str(tmp_path / "dlq.db")
    with sqlite3.connect(dlq) as c:
        c.execute(
            "CREATE TABLE dead_letters (id INTEGER PRIMARY KEY, run_id TEXT, destination_key TEXT,"
            " record_id TEXT, reason TEXT, payload TEXT, failed_at TEXT)"
        )
        c.executemany(
            "INSERT INTO dead_letters (run_id, destination_key, record_id, reason, payload, failed_at)"
            " VALUES ('r', 'd', ?, 'x', ?, '2026-12-01T00:00:00+00:00')",
            [
                ("1", '{"email":"gone@example.com"}'),
                ("2", '{"email":"kept@example.com"}'),
            ],
        )
    return state, dlq, tmp_path


def test_encryption_round_trip_and_tamper(monkeypatch):
    monkeypatch.setattr(ops, "CHUNK", 8)
    data = os.urandom(50)
    sealed = io.BytesIO()
    ops.encrypt_stream(io.BytesIO(data), sealed, KEY)
    out = io.BytesIO()
    ops.decrypt_stream(io.BytesIO(sealed.getvalue()), out, KEY)
    assert out.getvalue() == data
    with pytest.raises(ValueError):
        ops.decrypt_stream(io.BytesIO(sealed.getvalue()[:-30]), io.BytesIO(), KEY)


def test_backup_restore_and_erased_dead_letters_are_purged(env, monkeypatch):
    pydsr = pytest.importorskip("pydsr")
    state, dlq, tmp = env
    report = ops.backup(state, str(tmp / "b"), dlq_store=dlq, key=KEY, now=NOW)
    assert report["included"] == ["state.json", "dlq.db"] and report["encrypted"]
    assert oct(os.stat(tmp / "b" / report["file"]).st_mode & 0o777) == "0o600"
    assert b"gone@example.com" not in (tmp / "b" / report["file"]).read_bytes()

    # After the backup: the person is erased and an erasure policy is set.
    monkeypatch.setenv("PYDSR_ERASURE_KEY", "k" * 32)
    registry = tmp / "erasure.db"
    pydsr.ErasureRegistry(str(registry), key="k" * 32).add(
        {"email": "gone@example.com"}, "dsr_1"
    )
    data = load_state(state)
    data["activations"]["act"]["erasure_policy"] = {
        "registry": str(registry),
        "identifiers": {"email": "email"},
    }
    save_state(state, data)
    with sqlite3.connect(dlq) as c:
        c.execute("DELETE FROM dead_letters")

    restored = ops.restore(
        state, str(tmp / "b" / report["file"]), dlq_store=dlq, key=KEY
    )
    # The backup predates the policy; the live config's policy is used for the purge.
    assert restored["dlq_erased_purged"] == {"status": "done", "rows": 1}
    with sqlite3.connect(dlq) as c:
        assert [r[0] for r in c.execute("SELECT record_id FROM dead_letters")] == ["2"]


def test_prune_keeps_newest(env):
    state, _dlq, tmp = env
    for days in (30, 20, 1):
        ops.backup(state, str(tmp / "b"), key=KEY, now=NOW - timedelta(days=days))
    assert (
        ops.backup(state, str(tmp / "b"), key=KEY, keep_days=14, now=NOW)["pruned"] == 2
    )


def test_config_export_redacts_and_import_resolves(env, monkeypatch):
    yaml = pytest.importorskip("yaml")
    state, _, _ = env
    text = yaml.safe_dump(ops.config_export(state))
    assert "pw-src" not in text and "tok-1" not in text and ops.REDACTED in text
    doc = yaml.safe_load(text)
    doc["workflows"][0]["name"] = "Renamed"
    new = dict(
        doc["activations"][0],
        id="act2",
        destination_config={"url": "https://h2", "auth": {"token": ops.REDACTED}},
    )
    doc["activations"].append(new)
    with pytest.raises(ValueError, match="token_env"):
        ops.config_import(state, doc)
    doc["activations"][1]["destination_config"]["auth"] = {"token_env": "HOOK2_TOKEN"}
    with pytest.raises(ValueError, match="HOOK2_TOKEN"):
        ops.config_import(state, doc)
    monkeypatch.setenv("HOOK2_TOKEN", "tok-2")
    assert ops.config_import(state, doc, dry_run=True)["tables"]["activations"] == {
        "created": 1,
        "updated": 1,
    }
    assert load_state(state)["workflows"]["wf"]["name"] == "W"
    ops.config_import(state, doc)
    data = load_state(state)
    assert data["workflows"]["wf"]["name"] == "Renamed"
    assert data["workflows"]["wf"]["source_config"]["password"] == "pw-src"  # kept
    assert data["activations"]["act2"]["destination_config"]["auth"] == {
        "token": "tok-2"
    }


def test_privacy_check_counts(env, monkeypatch):
    state, dlq, tmp = env
    ops.backup(state, str(tmp / "b"), key=None, now=NOW - timedelta(hours=50))
    report = ops.privacy_check(state, dlq_store=dlq, backup_dir=str(tmp / "b"), now=NOW)
    by_id = {c["id"]: c for c in report["checks"]}
    assert by_id["activations_check_erasures"]["count"] == 1
    assert by_id["backup_recent"] == {
        "id": "backup_recent",
        "status": "fail",
        "count": 50,
        "detail": "hours since the newest backup",
    }
    assert by_id["backup_encrypted"]["status"] == "fail"
    assert report["status"] == "fail" and "example.com" not in json.dumps(report)


class _Cli:
    def __init__(self, state):
        self.state_path, self.calls = state, []

    def execute_activation(self, activation, **kw):
        self.calls.append(activation)
        return {"status": "success", "rows_synced": 3, "rows_read": 3}


def test_scheduler_runs_activations_and_jobs(env):
    state, _, tmp = env
    jobs = ops.load_schedule(
        {
            "schema": ops.SCHEDULE_SCHEMA,
            "jobs": [
                {
                    "name": "sync",
                    "run": "execute",
                    "every": "15m",
                    "with": {"activation": "act"},
                },
                {
                    "name": "snap",
                    "run": "config-export",
                    "every": "1h",
                    "with": {"out": str(tmp / "c.yaml")},
                },
                {
                    "name": "bad",
                    "run": "command",
                    "every": "1h",
                    "with": {"argv": ["false"]},
                },
            ],
        }
    )
    cli = _Cli(state)
    first = ops.run_due(cli, jobs)
    assert [(r["job"], r["outcome"]) for r in first] == [
        ("sync", "done"),
        ("snap", "done"),
        ("bad", "failed"),
    ]
    assert first[0]["result"] == {"rows_read": 3, "rows_synced": 3, "status": "done"}
    assert ops.run_due(cli, jobs) == []
    later = datetime.now(timezone.utc) + timedelta(minutes=20)
    assert [r["job"] for r in ops.run_due(cli, jobs, now=later)] == ["sync"]
    with pytest.raises(ValueError):
        ops.load_schedule(
            {"schema": ops.SCHEDULE_SCHEMA, "jobs": [{"name": "x", "run": "nope"}]}
        )
