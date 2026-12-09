"""Apply a PyPrivacyCore retention plan to PyReverseETL's local stores.

PyReverseETL keeps two SQLite files when they are configured:

- the dead-letter queue (``--dlq-store``): failed records with their payload;
- the idempotency store (``--idempotency-store``): destination, record id and
  content hash of each record already synced.

``privacy/retention-targets.yaml`` lists them. A scheduler runs::

    pyprivacycore retention-plan privacy/retention-targets.yaml \\
        --retention retention.yaml \\
      | pyreverseetl retention --dlq-store dlq.db --idempotency-store idem.db

Rows whose clock is at or before an item's cutoff are deleted. ``REVIEW``
items change nothing. The report holds counts only, never a record id or
payload. Deleting an idempotency row means that record is sent again on the
next run if it is still in the audience.
"""

from __future__ import annotations

import os
import sqlite3
from datetime import datetime, timezone
from typing import Any

PLAN_SCHEMA = "retention-plan.v1"

# target id -> (store option, table, clock column). Must match
# privacy/retention-targets.yaml (tests/test_retention.py checks it).
TARGETS: dict[str, tuple[str, str, str]] = {
    "dead_letters": ("dlq_store", "dead_letters", "failed_at"),
    "synced_records": ("idempotency_store", "synced_records", "synced_at"),
}


def _cutoff(value: Any, target: str) -> str:
    try:
        parsed = datetime.fromisoformat(str(value).replace("Z", "+00:00"))
    except ValueError as exc:
        raise ValueError(f"target {target}: DELETE needs a cutoff") from exc
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc).isoformat()


def apply_plan(
    plan: dict[str, Any],
    *,
    dlq_store: str | None = None,
    idempotency_store: str | None = None,
    dry_run: bool = False,
) -> dict[str, Any]:
    """Apply a ``retention-plan.v1`` document; returns counts per target.

    A target whose store is not given is reported as ``skipped``, not an
    error: a deployment that runs without a DLQ has nothing to clean."""
    if plan.get("schema") != PLAN_SCHEMA:
        raise ValueError(f"expected a {PLAN_SCHEMA} document")
    if plan.get("repository") not in (None, "PyReverseETL"):
        raise ValueError(f"plan is for {plan.get('repository')!r}, not PyReverseETL")
    stores = {"dlq_store": dlq_store, "idempotency_store": idempotency_store}
    results: list[dict[str, Any]] = []
    for item in plan.get("items") or []:
        target, action = item.get("target"), item.get("action")
        if target not in TARGETS:
            raise ValueError(f"unknown retention target {target!r}")
        store_key, table, clock = TARGETS[target]
        if action == "REVIEW":
            results.append({"target": target, "action": action, "rows": 0, "reason": item.get("reason")})
            continue
        if action != "DELETE":
            raise ValueError(f"target {target} does not support {action}")
        cutoff = _cutoff(item.get("cutoff"), target)
        path = stores[store_key]
        if not path:
            results.append({"target": target, "action": action, "rows": 0, "skipped": f"no --{store_key.replace('_', '-')}"})
            continue
        if not os.path.exists(path):
            results.append({"target": target, "action": action, "rows": 0, "skipped": "store file does not exist"})
            continue
        conn = sqlite3.connect(path)
        try:
            # julianday compares as times, whatever the offset notation.
            where = f"julianday({clock}) <= julianday(?)"
            if dry_run:
                rows = conn.execute(f"SELECT COUNT(*) FROM {table} WHERE {where}", (cutoff,)).fetchone()[0]
            else:
                with conn:
                    rows = conn.execute(f"DELETE FROM {table} WHERE {where}", (cutoff,)).rowcount
        except sqlite3.OperationalError as exc:
            raise ValueError(f"target {target}: {path} is not a PyReverseETL store ({exc})") from exc
        finally:
            conn.close()
        results.append(
            {"target": target, "action": action, "rule_id": item.get("rule_id"), "cutoff": cutoff, "rows": rows}
        )
    return {
        "schema": "retention-run.v1",
        "repository": "PyReverseETL",
        "dry_run": dry_run,
        "at": datetime.now(timezone.utc).isoformat(),
        "results": results,
    }
