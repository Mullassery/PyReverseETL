"""PyDSR erasure suppression, end to end through the Python binding.

Uses the same local Postgres database and hook server as
test_consent_policy.py. The erasure registry is a real PyDSR registry when
pydsr is installed, otherwise a JSON export with the same fingerprints.
"""

import hashlib
import hmac
import json

import pytest
from test_consent_policy import USER, _core, _upsert, database, hook, record  # noqa: F401

KEY = "0123456789abcdef-test-key"


def _fingerprint(kind, value):
    return hmac.new(KEY.encode(), f"{kind}:{value}".encode(), hashlib.sha256).hexdigest()


def test_erased_people_are_not_exported(database, hook, tmp_path, monkeypatch):  # noqa: F811
    url, received = hook
    monkeypatch.setenv("PYDSR_ERASURE_KEY", KEY)
    try:
        from pydsr import ErasureRegistry

        registry = tmp_path / "erasure.db"
        ErasureRegistry(str(registry), key=KEY).add({"subject_id": "e1"}, "dsr_1")
    except ImportError:
        registry = tmp_path / "erasure.json"
        registry.write_text(json.dumps([_fingerprint("subject_id", "e1")]))

    _upsert(database, [("e1", record("e1")), ("e2", record("e2"))], table="audience_erasure")
    result = _core.run_sync(
        source_type="postgres",
        source_config=json.dumps(
            {
                "host": "127.0.0.1",
                "port": 5432,
                "database": database,
                "username": USER,
                "password": "",
                "table": "audience_erasure",
            }
        ),
        destination_type="webhook",
        destination_config=json.dumps({"url": url, "auth": {"type": "none"}}),
        dlq_store_path=str(tmp_path / "dlq.db"),
        consent_policy=json.dumps({"purpose": "advertising", "vendor": "meta"}),
        erasure_policy=json.dumps(
            {"registry": str(registry), "identifiers": {"subject_id": "id"}}
        ),
    )
    assert result.rows_suppressed_erasure == 1
    sent = json.dumps(received())
    assert '"e2"' in sent and '"e1"' not in sent


def test_erasure_policy_needs_a_key(monkeypatch, tmp_path):
    monkeypatch.delenv("PYDSR_ERASURE_KEY", raising=False)
    (tmp_path / "e.json").write_text("[]")
    with pytest.raises(ValueError, match="PYDSR_ERASURE_KEY"):
        _core.run_sync(
            source_type="postgres",
            source_config="{}",
            destination_type="webhook",
            destination_config="{}",
            erasure_policy=json.dumps(
                {"registry": str(tmp_path / "e.json"), "identifiers": {"email": "email"}}
            ),
        )
