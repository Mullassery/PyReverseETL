"""Operations: encrypted backups, YAML config export/import, privacy check
runs and a scheduler that runs activations and these jobs.

    pyreverseetl backup --dir /backups [--keep-days 14] [--dlq-store F] [--idempotency-store F]
    pyreverseetl restore FILE --yes [--dlq-store F] [--idempotency-store F]
    pyreverseetl config-export [--out config.yaml]
    pyreverseetl config-import config.yaml [--dry-run]
    pyreverseetl privacy-check [--backup-dir D] [--plan plan.json] [--dlq-store F]
    pyreverseetl schedule schedule.yaml [--once | --run NAME]

A backup bundles the encrypted CLI state file and the SQLite dead-letter and
idempotency stores into one ``MBK1`` file (AES-256-GCM, key in
``PYREVERSEETL_BACKUP_KEY``). The dead-letter queue holds record payloads, so
a restore purges the records of people erased since, using each
activation's PyDSR erasure policy. Reports carry counts only.

A check run reports what it measured. It does not make or certify anything
compliant.
"""

from __future__ import annotations

import base64
import io
import json
import os
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import IO, Any, Callable

MAGIC = b"MBK1"
CHUNK = 1 << 20
CONFIG_SCHEMA = "pyreverseetl-config.v1"
SCHEDULE_SCHEMA = "pyreverseetl-schedule.v1"
REDACTED = "<redacted>"
SECRET_KEY = re.compile(
    r"(pass(word)?|secret|token|api_?key|access_?key|private_?key|credentials?)$",
    re.IGNORECASE,
)
EXTERNAL = {
    "webhook",
    "salesforce",
    "hubspot",
    "marketo",
    "squid-crm",
    "squid_crm",
    "squid",  # accepted alias
    "s3",
    "postgres",
    "mysql",
}

# ---------------------------------------------------------------- encryption


def load_backup_key(value: str | None = None) -> bytes:
    raw = (
        value if value is not None else os.getenv("PYREVERSEETL_BACKUP_KEY", "")
    ).strip()
    if not raw:
        raise ValueError(
            "PYREVERSEETL_BACKUP_KEY is not set (32 bytes, base64); or pass --unencrypted"
        )
    try:
        key = base64.urlsafe_b64decode(
            raw.replace("+", "-").replace("/", "_") + "=" * (-len(raw) % 4)
        )
    except ValueError as exc:
        raise ValueError("PYREVERSEETL_BACKUP_KEY is not valid base64") from exc
    if len(key) != 32:
        raise ValueError("PYREVERSEETL_BACKUP_KEY must decode to 32 bytes")
    return key


def _aad(index: int, final: bool) -> bytes:
    return MAGIC + struct.pack(">QB", index, 1 if final else 0)


def encrypt_stream(src: IO[bytes], dst: IO[bytes], key: bytes) -> None:
    """Chunked AES-256-GCM; chunks are bound to their position and the last
    is marked final, so reordering or truncation fails to decrypt."""
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM

    aead = AESGCM(key)
    dst.write(MAGIC)
    index, chunk = 0, src.read(CHUNK)
    while True:
        following = src.read(CHUNK)
        final = not following
        nonce = os.urandom(12)
        sealed = aead.encrypt(nonce, chunk, _aad(index, final))
        dst.write(struct.pack(">I", len(sealed)) + nonce + sealed)
        if final:
            return
        chunk, index = following, index + 1


def decrypt_stream(src: IO[bytes], dst: IO[bytes], key: bytes) -> None:
    from cryptography.exceptions import InvalidTag
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM

    if src.read(4) != MAGIC:
        raise ValueError("not an MBK1 backup")
    aead, index, head = AESGCM(key), 0, src.read(4)
    while True:
        if len(head) < 4:
            raise ValueError("backup is truncated")
        (size,) = struct.unpack(">I", head)
        nonce, sealed = src.read(12), src.read(size)
        if len(nonce) < 12 or len(sealed) < size:
            raise ValueError("backup is truncated")
        head = src.read(4)
        final = not head
        try:
            dst.write(aead.decrypt(nonce, sealed, _aad(index, final)))
        except InvalidTag as exc:
            raise ValueError(
                "backup does not decrypt: wrong key, damaged or truncated file"
            ) from exc
        if final:
            return
        index += 1


# ------------------------------------------------------------------- backups


def _ops_log(state_path: str) -> Path:
    return Path(state_path + ".ops.json")


def record(state_path: str, job: str, outcome: str, detail: str = "") -> None:
    """Append to ``<state>.ops.json`` (last 1000 runs; counts and codes only)."""
    path = _ops_log(state_path)
    runs = json.loads(path.read_text()) if path.exists() else []
    runs.append(
        {
            "job": job,
            "outcome": outcome,
            "detail": detail[:300],
            "at": datetime.now(timezone.utc).isoformat(),
        }
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(runs[-1000:]))
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def runs(state_path: str) -> list[dict]:
    path = _ops_log(state_path)
    return json.loads(path.read_text()) if path.exists() else []


def _members(
    state_path: str, dlq_store: str | None, idempotency_store: str | None
) -> dict[str, str | None]:
    return {
        "state.json": state_path,
        "dlq.db": dlq_store,
        "idempotency.db": idempotency_store,
    }


def backups_in(directory: Path) -> list[Path]:
    if not directory.is_dir():
        return []
    return sorted(
        p
        for p in directory.iterdir()
        if p.name.startswith("pyreverseetl-") and p.suffix in (".mbk", ".tar")
    )


def _taken_at(path: Path) -> datetime | None:
    try:
        return datetime.strptime(path.stem.split("-", 1)[1], "%Y%m%dT%H%M%SZ").replace(
            tzinfo=timezone.utc
        )
    except (IndexError, ValueError):
        return None


def backup(
    state_path: str,
    directory: str,
    *,
    dlq_store: str | None = None,
    idempotency_store: str | None = None,
    key: bytes | None = None,
    keep_days: int | None = None,
    now: datetime | None = None,
) -> dict:
    now = now or datetime.now(timezone.utc)
    out_dir = Path(directory)
    out_dir.mkdir(parents=True, exist_ok=True)
    name = f"pyreverseetl-{now.strftime('%Y%m%dT%H%M%SZ')}{'.mbk' if key else '.tar'}"
    included = []
    with tempfile.TemporaryDirectory(dir=out_dir) as work:
        bundle = io.BytesIO()
        with tarfile.open(fileobj=bundle, mode="w") as tar:
            for member, source in _members(
                state_path, dlq_store, idempotency_store
            ).items():
                if not source or not Path(source).exists():
                    continue
                staged = Path(work) / member
                if member.endswith(".db"):
                    src = sqlite3.connect(source)
                    dst = sqlite3.connect(str(staged))
                    with dst:
                        src.backup(dst)
                    src.close()
                    dst.close()
                else:
                    shutil.copyfile(source, staged)
                tar.add(str(staged), arcname=member)
                included.append(member)
        bundle.seek(0)
        target = Path(work) / name
        fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as handle:
            if key:
                encrypt_stream(bundle, handle, key)
            else:
                handle.write(bundle.getvalue())
        os.replace(target, out_dir / name)
    pruned = prune_backups(out_dir, keep_days, now=now) if keep_days is not None else 0
    record(state_path, "backup", "done", f"files:{len(included)} pruned:{pruned}")
    return {
        "schema": "backup-run.v1",
        "system": "pyreverseetl",
        "file": name,
        "bytes": (out_dir / name).stat().st_size,
        "included": included,
        "encrypted": bool(key),
        "pruned": pruned,
        "at": now.isoformat(),
    }


def prune_backups(
    directory: Path, keep_days: int, *, now: datetime | None = None
) -> int:
    now = now or datetime.now(timezone.utc)
    cutoff, removed = now - timedelta(days=keep_days), 0
    for path in backups_in(directory)[:-1]:
        taken = _taken_at(path)
        if taken is not None and taken < cutoff:
            path.unlink()
            removed += 1
    return removed


def restore(
    state_path: str,
    file: str,
    *,
    dlq_store: str | None = None,
    idempotency_store: str | None = None,
    key: bytes | None = None,
) -> dict:
    """Put the backed-up files back, then purge erased people from the DLQ."""
    source = Path(file)
    # The live config may name erasure policies the backup predates.
    try:
        before = _load_state(state_path) if Path(state_path).exists() else {}
    except Exception:  # noqa: BLE001 - an unreadable live state only loses its policies
        before = {}
    data = io.BytesIO()
    with source.open("rb") as handle:
        if source.suffix == ".mbk":
            decrypt_stream(handle, data, key or load_backup_key())
        else:
            data.write(handle.read())
    data.seek(0)
    targets = _members(state_path, dlq_store, idempotency_store)
    restored = []
    with tarfile.open(fileobj=data, mode="r") as tar:
        for member in tar.getmembers():
            dest = targets.get(member.name)
            if not dest or not member.isfile():
                continue  # only the known members, never arbitrary paths
            extracted = tar.extractfile(member)
            if extracted is None:
                continue
            Path(dest).parent.mkdir(parents=True, exist_ok=True)
            tmp = Path(dest + ".restore")
            with tmp.open("wb") as out:
                shutil.copyfileobj(extracted, out)
            os.chmod(tmp, 0o600)
            os.replace(tmp, dest)
            restored.append(member.name)
    purged = (
        erased_dead_letters(state_path, dlq_store, delete=True, also=before)
        if dlq_store
        else {"status": "skip", "rows": 0}
    )
    record(
        state_path,
        "restore",
        "done",
        f"files:{len(restored)} dlq_purged:{purged['rows']}",
    )
    return {
        "schema": "restore-run.v1",
        "system": "pyreverseetl",
        "restored": restored,
        "dlq_erased_purged": purged,
    }


# ----------------------------------------------------- erased people in DLQ


def _load_state(state_path: str) -> dict:
    from .secure_state import load_state

    return load_state(state_path)


def _erasure_checks(*states: dict) -> list[tuple[Any, dict]]:
    """(PyDSR registry, identifiers) for each activation's erasure policy."""
    try:
        import pydsr
    except ImportError:
        return []
    checks, seen = [], set()
    activations = [
        a for state in states for a in (state.get("activations") or {}).values()
    ]
    for activation in activations:
        policy = activation.get("erasure_policy")
        if not policy or not str(policy.get("registry", "")).endswith(
            (".db", ".sqlite", ".sqlite3")
        ):
            continue
        key = os.getenv(policy.get("key_env") or "PYDSR_ERASURE_KEY")
        marker = (
            policy["registry"],
            json.dumps(policy.get("identifiers"), sort_keys=True),
        )
        if not key or not Path(policy["registry"]).exists() or marker in seen:
            continue
        seen.add(marker)
        checks.append(
            (
                pydsr.ErasureRegistry(policy["registry"], key=key),
                dict(policy.get("identifiers") or {}),
            )
        )
    return checks


def _payload_erased(payload: str, checks: list[tuple[Any, dict]]) -> bool:
    try:
        data = json.loads(payload)
    except ValueError:
        return False
    if isinstance(data, dict) and isinstance(data.get("data"), dict):
        data = data["data"]
    if not isinstance(data, dict):
        return False
    for registry, identifiers in checks:
        for kind, field in identifiers.items():
            value = data.get(field)
            if (
                isinstance(value, (str, int, float))
                and str(value).strip()
                and registry.is_erased(kind, str(value))
            ):
                return True
    return False


def erased_dead_letters(
    state_path: str, dlq_store: str, *, delete: bool = False, also: dict | None = None
) -> dict:
    checks = _erasure_checks(_load_state(state_path), also or {})
    if not checks:
        return {
            "status": "skip",
            "rows": 0,
            "reason": "no erasure policy with a readable PyDSR registry and key",
        }
    if not Path(dlq_store).exists():
        return {"status": "skip", "rows": 0, "reason": "no dlq store"}
    connection = sqlite3.connect(dlq_store)
    try:
        ids = [
            row[0]
            for row in connection.execute("SELECT id, payload FROM dead_letters")
            if _payload_erased(row[1], checks)
        ]
        if delete and ids:
            with connection:
                connection.executemany(
                    "DELETE FROM dead_letters WHERE id=?", [(i,) for i in ids]
                )
    finally:
        connection.close()
    return {"status": "done", "rows": len(ids)}


def purge_erased_dead_letters(state_path: str, dlq_store: str) -> dict:
    return erased_dead_letters(state_path, dlq_store, delete=True)


# ------------------------------------------------------------ configuration


def _redact(value: Any) -> Any:
    if isinstance(value, dict):
        return {
            k: (
                REDACTED
                if SECRET_KEY.search(k) and isinstance(v, (str, int)) and v != ""
                else _redact(v)
            )
            for k, v in value.items()
        }
    if isinstance(value, list):
        return [_redact(v) for v in value]
    return value


def config_export(state_path: str) -> dict:
    state = _load_state(state_path)
    return {
        "schema": CONFIG_SCHEMA,
        "exported_at": datetime.now(timezone.utc).isoformat(),
        "note": "Workflows and activations only; credentials are <redacted>. On import a redacted value keeps the "
        "stored one, and FIELD_env: NAME reads FIELD from the environment.",
        "workflows": [_redact(w) for w in (state.get("workflows") or {}).values()],
        "activations": [_redact(a) for a in (state.get("activations") or {}).values()],
    }


def _merge(new: Any, old: Any, where: str) -> Any:
    """Resolve <redacted> from the stored value and FIELD_env from the environment."""
    if isinstance(new, dict):
        out = {}
        old = old if isinstance(old, dict) else {}
        for key, value in new.items():
            if (
                key.endswith("_env")
                and isinstance(value, str)
                and SECRET_KEY.search(key[:-4])
            ):
                if value not in os.environ:
                    raise ValueError(
                        f"{where}.{key}: environment variable {value} is not set"
                    )
                out[key[:-4]] = os.environ[value]
                continue
            if value == REDACTED:
                if key not in old or old[key] in (None, REDACTED):
                    raise ValueError(
                        f"{where}.{key}: redacted and not stored; set {key}_env"
                    )
                out[key] = old[key]
                continue
            out[key] = _merge(value, old.get(key), f"{where}.{key}")
        return out
    if isinstance(new, list):
        return [_merge(v, None, where) for v in new]
    return new


def config_import(state_path: str, doc: dict, *, dry_run: bool = False) -> dict:
    if doc.get("schema") != CONFIG_SCHEMA:
        raise ValueError(f"expected schema {CONFIG_SCHEMA}")
    from .secure_state import save_state

    state = _load_state(state_path)
    counts = {
        "workflows": {"created": 0, "updated": 0},
        "activations": {"created": 0, "updated": 0},
    }
    for section in ("workflows", "activations"):
        store = state.setdefault(section, {})
        for item in doc.get(section) or []:
            if "id" not in item:
                raise ValueError(f"{section}: every entry needs an id")
            old = store.get(item["id"])
            merged = _merge(item, old, f"{section}.{item['id']}")
            if (
                section == "activations"
                and merged.get("workflow_id") not in state["workflows"]
            ):
                raise ValueError(
                    f"activations.{item['id']}: workflow {merged.get('workflow_id')!r} not found"
                )
            counts[section]["updated" if old else "created"] += 1
            store[item["id"]] = merged
    if not dry_run:
        save_state(
            state_path,
            {k: state.get(k, {}) for k in ("workflows", "activations", "runs")},
        )
        record(state_path, "config-import", "done", json.dumps(counts))
    return {"schema": "config-import.v1", "dry_run": dry_run, "tables": counts}


# ------------------------------------------------------------ privacy checks


def privacy_check(
    state_path: str,
    *,
    dlq_store: str | None = None,
    idempotency_store: str | None = None,
    backup_dir: str | None = None,
    backup_max_age_hours: int = 36,
    backup_keep_days: int | None = None,
    plan: dict | None = None,
    now: datetime | None = None,
) -> dict:
    now = now or datetime.now(timezone.utc)
    checks: list[dict] = []

    def add(check_id: str, status: str, count: int, detail: str) -> None:
        checks.append(
            {"id": check_id, "status": status, "count": count, "detail": detail}
        )

    state = _load_state(state_path)
    activations = list((state.get("activations") or {}).values())
    unguarded = [
        a
        for a in activations
        if a.get("destination") in EXTERNAL and not a.get("erasure_policy")
    ]
    add(
        "activations_check_erasures",
        "warn" if unguarded else "pass",
        len(unguarded),
        "activations to external destinations without an erasure policy",
    )
    no_consent = [
        a
        for a in activations
        if a.get("destination") in EXTERNAL and not a.get("consent_policy")
    ]
    add(
        "activations_check_consent",
        "warn" if no_consent else "pass",
        len(no_consent),
        "activations to external destinations without a consent policy",
    )

    if dlq_store:
        found = erased_dead_letters(state_path, dlq_store)
        status = (
            "skip" if found["status"] == "skip" else "fail" if found["rows"] else "pass"
        )
        add(
            "erased_people_absent",
            status,
            found["rows"],
            "dead letters holding an erased person's record",
        )
    else:
        add("erased_people_absent", "skip", 0, "no dlq store given")

    if plan is not None:
        from .retention import apply_plan

        report = apply_plan(
            plan, dlq_store=dlq_store, idempotency_store=idempotency_store, dry_run=True
        )
        due = sum(int(r.get("rows", 0) or 0) for r in report.get("results", []))
        add(
            "retention_applied",
            "warn" if due else "pass",
            due,
            "rows past their retention cutoff",
        )
    else:
        add("retention_applied", "skip", 0, "no retention plan given")

    if backup_dir is not None:
        files = backups_in(Path(backup_dir))
        newest = _taken_at(files[-1]) if files else None
        if newest is None:
            add("backup_recent", "fail", 0, "no backups found")
        else:
            age = int((now - newest).total_seconds() // 3600)
            add(
                "backup_recent",
                "pass" if age <= backup_max_age_hours else "fail",
                age,
                "hours since the newest backup",
            )
        plain = sum(1 for f in files if f.suffix == ".tar")
        add(
            "backup_encrypted",
            "fail" if plain else "pass",
            plain,
            "unencrypted backup files",
        )
        if backup_keep_days is not None:
            cutoff = now - timedelta(days=backup_keep_days)
            stale = sum(1 for f in files[:-1] if (_taken_at(f) or now) < cutoff)
            add(
                "backup_retention",
                "warn" if stale else "pass",
                stale,
                f"backups older than {backup_keep_days} days",
            )
    else:
        add("backup_recent", "skip", 0, "no backup directory given")

    status = (
        "fail"
        if any(c["status"] == "fail" for c in checks)
        else "warn"
        if any(c["status"] == "warn" for c in checks)
        else "pass"
    )
    record(
        state_path,
        "privacy-check",
        status,
        " ".join(f"{c['id']}:{c['status']}" for c in checks),
    )
    return {
        "schema": "privacy-check.v1",
        "system": "pyreverseetl",
        "status": status,
        "checks": checks,
        "at": now.isoformat(),
        "note": "Measurements of this deployment's data. Not a statement of GDPR compliance.",
    }


# ---------------------------------------------------------------- scheduler


def parse_every(text: Any) -> timedelta:
    units = {"s": 1, "m": 60, "h": 3600, "d": 86400}
    text = str(text).strip()
    if (
        len(text) < 2
        or text[-1] not in units
        or not text[:-1].isdigit()
        or int(text[:-1]) <= 0
    ):
        raise ValueError(f"every: expected a positive number and s/m/h/d, got {text!r}")
    return timedelta(seconds=int(text[:-1]) * units[text[-1]])


def load_schedule(doc: dict) -> list[dict]:
    if doc.get("schema") != SCHEDULE_SCHEMA:
        raise ValueError(f"expected schema {SCHEDULE_SCHEMA}")
    jobs, names = [], set()
    for job in doc.get("jobs") or []:
        name, kind = str(job.get("name") or ""), str(job.get("run") or "")
        if not name or name in names:
            raise ValueError("every job needs a unique name")
        if kind not in JOBS:
            raise ValueError(f"{name}: run must be one of {sorted(JOBS)}")
        every = parse_every(job.get("every", "24h"))
        at = job.get("at")
        if at is not None:
            hh, mm = (int(x) for x in str(at).split(":"))
            if not (0 <= hh < 24 and 0 <= mm < 60) or every.total_seconds() % 86400:
                raise ValueError(
                    f"{name}: at needs HH:MM (UTC) and every in whole days"
                )
        names.add(name)
        jobs.append(
            {
                "name": name,
                "run": kind,
                "every": every,
                "at": at,
                "with": dict(job.get("with") or {}),
            }
        )
    return jobs


def next_due(job: dict, last: datetime | None, now: datetime) -> datetime:
    if last is None:
        return now
    due = last + job["every"]
    if job["at"]:
        hh, mm = (int(x) for x in str(job["at"]).split(":"))
        due = due.replace(hour=hh, minute=mm, second=0, microsecond=0)
    return due


def _last_run(state_path: str, name: str) -> datetime | None:
    for entry in reversed(runs(state_path)):
        if entry["job"] == f"schedule:{name}":
            return datetime.fromisoformat(entry["at"])
    return None


def _plan_from(opts: dict) -> dict | None:
    if opts.get("plan"):
        with open(str(opts["plan"]), encoding="utf-8") as handle:
            return json.load(handle)
    if opts.get("targets") and opts.get("policy"):
        done = subprocess.run(
            [
                "pyprivacycore",
                "retention-plan",
                str(opts["targets"]),
                "--retention",
                str(opts["policy"]),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if done.returncode not in (0, 3):
            raise RuntimeError(
                f"pyprivacycore retention-plan failed: {done.stderr.strip()[:200]}"
            )
        return json.loads(done.stdout)
    return None


def _job_execute(cli: Any, opts: dict) -> dict:
    activation = opts.get("activation")
    if not activation:
        raise ValueError("execute: with.activation is required")
    result = cli.execute_activation(
        activation,
        limit=opts.get("limit"),
        dry_run=bool(opts.get("dry_run")),
        idempotency_store_path=opts.get("idempotency_store"),
        dlq_store_path=opts.get("dlq_store"),
    )
    if result.get("status") not in ("success", "partial_failure"):
        raise RuntimeError(
            str(result.get("message") or result.get("error") or "execute failed")[:200]
        )
    keep = (
        "rows_read",
        "rows_synced",
        "rows_failed",
        "rows_dead_lettered",
        "rows_skipped_idempotent",
        "rows_suppressed_consent",
        "rows_suppressed_erasure",
        "rows_suppressed_restriction",
        "rows_purged_dlq_erasure",
    )
    out = {k: result[k] for k in keep if k in result}
    out["status"] = "done" if result["status"] == "success" else "partial_failure"
    return out


def _job_backup(cli: Any, opts: dict) -> dict:
    key = None if opts.get("unencrypted") else load_backup_key()
    return backup(
        cli.state_path,
        str(opts.get("dir", "backups")),
        dlq_store=opts.get("dlq_store"),
        idempotency_store=opts.get("idempotency_store"),
        key=key,
        keep_days=opts.get("keep_days"),
    )


def _job_retention(cli: Any, opts: dict) -> dict:
    from .retention import apply_plan

    plan = _plan_from(opts)
    if plan is None:
        raise ValueError("retention: give plan, or targets and policy")
    return apply_plan(
        plan,
        dlq_store=opts.get("dlq_store"),
        idempotency_store=opts.get("idempotency_store"),
        dry_run=bool(opts.get("dry_run")),
    )


def _job_config_export(cli: Any, opts: dict) -> dict:
    import yaml

    doc = config_export(cli.state_path)
    out = Path(str(opts.get("out", "pyreverseetl-config.yaml")))
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(yaml.safe_dump(doc, sort_keys=False), encoding="utf-8")
    return {
        "file": str(out),
        "workflows": len(doc["workflows"]),
        "activations": len(doc["activations"]),
    }


def _job_privacy_check(cli: Any, opts: dict) -> dict:
    return privacy_check(
        cli.state_path,
        dlq_store=opts.get("dlq_store"),
        idempotency_store=opts.get("idempotency_store"),
        backup_dir=opts.get("backup_dir"),
        backup_max_age_hours=int(opts.get("backup_max_age_hours", 36)),
        backup_keep_days=opts.get("backup_keep_days"),
        plan=_plan_from(opts),
    )


def _job_command(cli: Any, opts: dict) -> dict:
    argv = opts.get("argv")
    if not isinstance(argv, list) or not argv:
        raise ValueError("command: with.argv must be a non-empty list")
    done = subprocess.run(
        [str(a) for a in argv],
        capture_output=True,
        text=True,
        timeout=int(opts.get("timeout", 3600)),
        check=False,
    )
    if done.returncode != 0:
        raise RuntimeError(f"exit {done.returncode}")
    return {"exit": 0}


JOBS: dict[str, Callable[[Any, dict], dict]] = {
    "execute": _job_execute,
    "backup": _job_backup,
    "retention": _job_retention,
    "config-export": _job_config_export,
    "privacy-check": _job_privacy_check,
    "command": _job_command,
}


def run_job(cli: Any, job: dict) -> dict:
    started = time.monotonic()
    try:
        result = JOBS[job["run"]](cli, job["with"])
        outcome = (
            str(result.get("status", "done"))
            if job["run"] in ("privacy-check", "execute")
            else "done"
        )
        detail = f"seconds:{time.monotonic() - started:.1f}"
    except Exception as exc:  # noqa: BLE001 - a failing job must not stop the scheduler
        result, outcome, detail = (
            {"error": type(exc).__name__},
            "failed",
            f"{type(exc).__name__}: {str(exc)[:200]}",
        )
    record(cli.state_path, f"schedule:{job['name']}", outcome, detail)
    return {"job": job["name"], "run": job["run"], "outcome": outcome, "result": result}


def run_due(cli: Any, jobs: list[dict], now: datetime | None = None) -> list[dict]:
    now = now or datetime.now(timezone.utc)
    return [
        run_job(cli, job)
        for job in jobs
        if next_due(job, _last_run(cli.state_path, job["name"]), now) <= now
    ]


def schedule_forever(
    cli: Any, jobs: list[dict], tick: float = 30.0
) -> None:  # pragma: no cover
    while True:
        for line in run_due(cli, jobs):
            print(
                json.dumps({"job": line["job"], "outcome": line["outcome"]}),
                file=sys.stderr,
                flush=True,
            )
        time.sleep(tick)


# ---------------------------------------------------------------------- CLI


def main(cli: Any, argv: list[str]) -> int:
    """``pyreverseetl <backup|restore|config-export|config-import|privacy-check|schedule> ...``"""
    import argparse

    parser = argparse.ArgumentParser(prog="pyreverseetl")
    sub = parser.add_subparsers(dest="command", required=True)

    def stores(p: argparse.ArgumentParser) -> None:
        p.add_argument("--dlq-store")
        p.add_argument("--idempotency-store")

    p = sub.add_parser("backup")
    p.add_argument("--dir", default="backups")
    p.add_argument("--keep-days", type=int)
    p.add_argument("--unencrypted", action="store_true")
    stores(p)
    p = sub.add_parser("restore")
    p.add_argument("file")
    p.add_argument("--yes", action="store_true")
    stores(p)
    p = sub.add_parser("config-export")
    p.add_argument("--out")
    p = sub.add_parser("config-import")
    p.add_argument("file")
    p.add_argument("--dry-run", action="store_true")
    p = sub.add_parser("privacy-check")
    p.add_argument("--backup-dir")
    p.add_argument("--backup-max-age-hours", type=int, default=36)
    p.add_argument("--backup-keep-days", type=int)
    p.add_argument("--plan")
    stores(p)
    p = sub.add_parser("schedule")
    p.add_argument("file")
    group = p.add_mutually_exclusive_group()
    group.add_argument("--once", action="store_true")
    group.add_argument("--run", metavar="NAME")
    args = parser.parse_args(argv)

    def emit(obj: Any) -> None:
        print(json.dumps(obj, indent=2, default=str))

    try:
        if args.command == "backup":
            key = None if args.unencrypted else load_backup_key()
            emit(
                backup(
                    cli.state_path,
                    args.dir,
                    dlq_store=args.dlq_store,
                    idempotency_store=args.idempotency_store,
                    key=key,
                    keep_days=args.keep_days,
                )
            )
        elif args.command == "restore":
            if not args.yes:
                print(
                    json.dumps(
                        {
                            "error": "restore replaces the state file and stores; pass --yes"
                        }
                    )
                )
                return 2
            emit(
                restore(
                    cli.state_path,
                    args.file,
                    dlq_store=args.dlq_store,
                    idempotency_store=args.idempotency_store,
                )
            )
        elif args.command in ("config-export", "config-import", "schedule"):
            import yaml

            if args.command == "config-export":
                text = yaml.safe_dump(config_export(cli.state_path), sort_keys=False)
                if args.out:
                    Path(args.out).write_text(text, encoding="utf-8")
                    os.chmod(args.out, 0o600)
                else:
                    sys.stdout.write(text)
            elif args.command == "config-import":
                with open(args.file, encoding="utf-8") as handle:
                    emit(
                        config_import(
                            cli.state_path, yaml.safe_load(handle), dry_run=args.dry_run
                        )
                    )
            else:
                with open(args.file, encoding="utf-8") as handle:
                    jobs = load_schedule(yaml.safe_load(handle))
                if args.run:
                    picked = [j for j in jobs if j["name"] == args.run]
                    if not picked:
                        print(json.dumps({"error": f"no job named {args.run}"}))
                        return 2
                    emit([run_job(cli, picked[0])])
                elif args.once:
                    emit(run_due(cli, jobs))
                else:
                    schedule_forever(cli, jobs)
        elif args.command == "privacy-check":
            plan = _plan_from({"plan": args.plan}) if args.plan else None
            report = privacy_check(
                cli.state_path,
                dlq_store=args.dlq_store,
                idempotency_store=args.idempotency_store,
                backup_dir=args.backup_dir,
                backup_max_age_hours=args.backup_max_age_hours,
                backup_keep_days=args.backup_keep_days,
                plan=plan,
            )
            emit(report)
            return 1 if report["status"] == "fail" else 0
    except (ValueError, RuntimeError, OSError) as exc:
        print(json.dumps({"error": str(exc)}))
        return 2
    return 0
