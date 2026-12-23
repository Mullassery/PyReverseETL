"""An activation run as PAIF: what was sent, what was held back, and why.

PAIF is the finding format of the Data Pipeline Reliability & Quality family.
Reverse ETL is the last hop of a pipeline: rows a destination rejects, rows
quarantined in the dead-letter queue, and a run a quality gate blocked are
all invisible to the warehouse checks upstream. This module reports them so
they meet the other tools' findings on the same table.

Personal data never goes into the report: findings carry counts, reasons and
column names from compliance rules, never row values.

* Resource ``reverse_etl.activation:<id>``, related ``upstream`` to the
  source table (``dataset:<table>``) and ``downstream`` to the destination
  (``reverse_etl.destination:<type>``).
* Counts: ``input`` (rows read), ``output`` (rows written, or that a dry
  run would write), ``rejected`` (rows the destination refused; the
  dead-letter queue keeps some or all of them) and
  ``deduplicated`` (skipped by the idempotency store).
* Checks: ``counts`` (no row failed or was dead-lettered), ``consent`` (a
  consent policy was applied), ``datatypes`` (no schema change detected).
* Findings: ``REVERSE_ETL.ACTIVATION.BLOCKED``, ``REVERSE_ETL.ACTIVATION.FAILED``,
  ``REVERSE_ETL.ROWS.FAILED``, ``REVERSE_ETL.ROWS.DEAD_LETTERED``,
  ``REVERSE_ETL.COMPLIANCE.VIOLATION``, ``REVERSE_ETL.SCHEMA.CHANGED``,
  ``REVERSE_ETL.CONSENT.NOT_ENFORCED`` and ``REVERSE_ETL.ROWS.SUPPRESSED``.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from . import _paif

TOOL = "PyReverseETL"


def _version() -> str:
    try:
        from importlib.metadata import version

        return version("pyreverseetl")
    except Exception:  # noqa: BLE001  # pragma: no cover - uninstalled checkout
        return "0.0.0+unknown"


def resource_id(activation_id: str) -> str:
    return f"reverse_etl.activation:{activation_id}"


def new_document(command: Sequence[str], activation_id: str) -> _paif.PaifDocument:
    return _paif.PaifDocument(
        TOOL,
        _version(),
        command=command,
        scope=_paif.scope_from(mode="incremental", key=resource_id(activation_id)),
    )


def _related(activation: Mapping[str, Any] | None, workflow: Mapping[str, Any] | None) -> list[dict]:
    related = []
    table = (workflow or {}).get("table") or ((workflow or {}).get("source_config") or {}).get("table")
    if table:
        related.append({"id": f"dataset:{table}", "relation": "upstream", "distance": 1})
    destination = (activation or {}).get("destination")
    if destination:
        related.append(
            {"id": f"reverse_etl.destination:{destination}", "relation": "downstream", "distance": 1}
        )
    return related


def add_run(
    doc: _paif.PaifDocument,
    activation_id: str,
    result: Mapping[str, Any],
    *,
    activation: Mapping[str, Any] | None = None,
    workflow: Mapping[str, Any] | None = None,
) -> None:
    """Record one ``execute-activation`` result (success or error)."""
    rid = resource_id(activation_id)
    related = _related(activation, workflow)
    destination = (activation or {}).get("destination") or "the destination"

    def add(rule: str, severity: str, category: str, message: str, recommendation: str, **evidence: Any) -> None:
        doc.add(rule, severity, category, rid, message, evidence=evidence, recommendation=recommendation, related=related)

    # "partial_failure" and "failed" runs did run: report their rows below.
    if result.get("status") not in ("success", "partial_failure", "failed"):
        message = str(result.get("message") or result.get("error") or "activation failed")
        if message.startswith("Blocked by"):
            validation = result.get("validation") or {}
            add(
                "REVERSE_ETL.ACTIVATION.BLOCKED",
                "high",
                "data_quality",
                f"Activation {activation_id} did not run: {message.lower()} ({validation.get('reason', 'no reason given')}).",
                "Fix the rows the quality gate rejected (see its report), then run the activation again.",
                reason=validation.get("reason"),
                checked=validation.get("checked"),
                issues=(validation.get("issues") or validation.get("violations") or [])[:20],
            )
        else:
            add(
                "REVERSE_ETL.ACTIVATION.FAILED",
                "high",
                "execution",
                f"Activation {activation_id} failed: {message}",
                "Check the source and destination configuration and credentials, then run it again.",
                error=message,
            )
        return

    dry_run = bool(result.get("dry_run"))
    read = int(result.get("rows_read") or 0)
    written = int(result.get("rows_would_write") if dry_run else result.get("rows_synced") or 0)
    failed = int(result.get("rows_failed") or 0)
    dead = int(result.get("rows_dead_lettered") or 0)
    skipped = int(result.get("rows_skipped_idempotent") or 0)
    run = {"run_id": result.get("run_id"), "dry_run": dry_run}

    doc.count(rid, read, "input")
    doc.count(rid, written, "output")
    # Dead-lettered rows are the failed rows the queue kept, not extra rows.
    lost = max(failed - dead, 0)
    doc.count(rid, failed, "rejected")
    if skipped:
        doc.count(rid, skipped, "deduplicated")
    doc.check("counts", rid, failed == 0, f"{failed} of {read} row(s) refused ({dead} kept for replay)")

    if lost:
        add(
            "REVERSE_ETL.ROWS.FAILED",
            "high",
            "execution",
            f"{lost} of {read} row(s) were refused by {destination} and not kept anywhere for replay.",
            "Run with --dlq-store so refused rows are kept and can be replayed, and check the destination's errors.",
            rows_failed=failed,
            rows_not_kept=lost,
            rows_read=read,
            **run,
        )
    if dead:
        add(
            "REVERSE_ETL.ROWS.DEAD_LETTERED",
            # Nothing reached the destination: that is a failed run, kept or not.
            "high" if result.get("status") == "failed" else "medium",
            "execution",
            f"{dead} row(s) refused by {destination} were kept in the dead-letter queue and were not delivered.",
            "Inspect the dead-letter store, fix the rows or the mapping, and replay them.",
            rows_dead_lettered=dead,
            **run,
        )
    violations = list(result.get("compliance_violations") or [])
    if violations:
        add(
            "REVERSE_ETL.COMPLIANCE.VIOLATION",
            "high",
            "privacy",
            f"{len(violations)} compliance rule violation(s) in rows bound for {destination}.",
            "Fix the source rows or the compliance rules before syncing again.",
            violations=violations[:50],
            **run,
        )
    changes = list(result.get("schema_changes") or [])
    doc.check("datatypes", rid, not changes, f"{len(changes)} schema change(s)")
    if changes:
        add(
            "REVERSE_ETL.SCHEMA.CHANGED",
            "medium",
            "schema_evolution",
            f"The source schema changed since the last run ({len(changes)} change(s)); the destination mapping may be stale.",
            "Review the field mapping for the changed columns.",
            schema_changes=changes[:50],
            **run,
        )

    policy = (activation or {}).get("consent_policy")
    doc.check("consent", rid, bool(policy), "consent policy applied" if policy else "no consent policy")
    if activation is not None and not policy:
        add(
            "REVERSE_ETL.CONSENT.NOT_ENFORCED",
            "medium",
            "consent",
            f"Activation {activation_id} sends rows to {destination} without a consent policy.",
            "Create the activation with --consent-policy so people who did not consent are left out.",
        )
    suppressed = {
        "consent": int(result.get("rows_suppressed_consent") or 0),
        "erasure": int(result.get("rows_suppressed_erasure") or 0),
        "restriction": int(result.get("rows_suppressed_restriction") or 0),
    }
    if any(suppressed.values()):
        add(
            "REVERSE_ETL.ROWS.SUPPRESSED",
            "info",
            "consent",
            f"{sum(suppressed.values())} row(s) were held back by privacy policies "
            f"({', '.join(f'{k}: {v}' for k, v in suppressed.items() if v)}).",
            "Expected when people opted out or asked to be erased; no action needed.",
            suppressed=suppressed,
            consent_reasons=dict(result.get("consent_suppressions") or {}),
            rows_purged_dlq_erasure=int(result.get("rows_purged_dlq_erasure") or 0),
            **run,
        )


def exit_code(doc: _paif.PaifDocument, fail_on: str) -> int:
    if fail_on == "never" or doc.worst is None:
        return 0
    return int(_paif.SEVERITIES.index(doc.worst) <= _paif.SEVERITIES.index(fail_on))
