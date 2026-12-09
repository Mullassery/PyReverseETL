"""Retention plans (PyPrivacyCore retention-plan.v1) on the DLQ and idempotency stores."""

from __future__ import annotations

import json
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest
from pyreverseetl.retention import TARGETS, apply_plan

ROOT = Path(__file__).resolve().parents[1]


def _stores(tmp_path):
    dlq, idem = tmp_path / "dlq.db", tmp_path / "idem.db"
    with sqlite3.connect(dlq) as c:
        c.execute("CREATE TABLE dead_letters (id INTEGER PRIMARY KEY, run_id TEXT, destination_key TEXT,"
                  " record_id TEXT, reason TEXT, payload TEXT, failed_at TEXT)")
        c.executemany("INSERT INTO dead_letters (run_id, destination_key, record_id, reason, payload, failed_at)"
                      " VALUES ('r', 'd', ?, 'x', ?, ?)", [
                          ("1", '{"email":"old@example.com"}', "2026-10-01T00:00:00+00:00"),
                          ("2", '{"email":"new@example.com"}', "2026-12-08T09:30:00.5+00:00"),
                      ])
    with sqlite3.connect(idem) as c:
        c.execute("CREATE TABLE synced_records (destination_key TEXT, record_id TEXT, content_hash TEXT,"
                  " synced_at TEXT, PRIMARY KEY (destination_key, record_id))")
        c.execute("INSERT INTO synced_records VALUES ('d', '1', 'h', '2026-10-01T00:00:00+00:00')")
    return str(dlq), str(idem)


def _plan(*items):
    return {"schema": "retention-plan.v1", "repository": "PyReverseETL", "items": list(items)}


PLAN = _plan(
    {"target": "dead_letters", "action": "DELETE", "rule_id": "dlq-30d", "cutoff": "2026-12-08T09:30:00Z"},
    {"target": "synced_records", "action": "REVIEW", "reason": "no_matching_rule"},
)


def test_targets_file_matches_the_implementation():
    yaml = pytest.importorskip("yaml")
    doc = yaml.safe_load((ROOT / "privacy" / "retention-targets.yaml").read_text())
    assert {t["id"] for t in doc["targets"]} == set(TARGETS)
    assert all(t["actions"] == ["DELETE"] for t in doc["targets"])


def test_deletes_due_rows_and_reports_counts_only(tmp_path):
    dlq, idem = _stores(tmp_path)
    assert [r["rows"] for r in apply_plan(PLAN, dlq_store=dlq, dry_run=True)["results"]] == [1, 0]
    report = apply_plan(PLAN, dlq_store=dlq, idempotency_store=idem)
    assert [r["rows"] for r in report["results"]] == [1, 0]
    with sqlite3.connect(dlq) as c:
        assert [r[0] for r in c.execute("SELECT record_id FROM dead_letters")] == ["2"]
    with sqlite3.connect(idem) as c:
        assert c.execute("SELECT COUNT(*) FROM synced_records").fetchone()[0] == 1  # REVIEW: untouched
    assert "example.com" not in json.dumps(report)


def test_missing_store_is_skipped_and_bad_plans_refused(tmp_path):
    plan = _plan({"target": "synced_records", "action": "DELETE", "cutoff": "2026-12-01T00:00:00Z"})
    assert apply_plan(plan)["results"][0]["skipped"] == "no --idempotency-store"
    with pytest.raises(ValueError, match="retention-plan"):
        apply_plan({"items": []})
    with pytest.raises(ValueError, match="not PyReverseETL"):
        apply_plan({"schema": "retention-plan.v1", "repository": "Voxora-Studio", "items": []})
    with pytest.raises(ValueError, match="does not support"):
        apply_plan(_plan({"target": "dead_letters", "action": "ANONYMIZE", "cutoff": "2026-01-01T00:00:00Z"}))
    with pytest.raises(ValueError, match="unknown"):
        apply_plan(_plan({"target": "activations", "action": "DELETE", "cutoff": "2026-01-01T00:00:00Z"}))


def test_cli_reads_the_plan_from_stdin(tmp_path):
    dlq, idem = _stores(tmp_path)
    out = subprocess.run(
        [sys.executable, "-m", "pyreverseetl.cli", "retention", "--dlq-store", dlq, "--idempotency-store", idem],
        input=json.dumps(PLAN), capture_output=True, text=True, check=True,
    )
    assert [r["rows"] for r in json.loads(out.stdout)["results"]] == [1, 0]
