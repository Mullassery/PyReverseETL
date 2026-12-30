"""The versioned API: `/api/v1/transport/`, answering as schemas/shared/response.v1.json.

It needs a token (`PYREVERSEETL_API_TOKEN`), unlike the older routes, and is
off without one. One server moves the data of one tenant; name it in
`PYREVERSEETL_TENANT_ID`. `PYREVERSEETL_DLQ_STORE` and
`PYREVERSEETL_IDEMPOTENCY_STORE` are the files its runs use.
"""

from __future__ import annotations

import hmac
import os
import threading
import time
import uuid

SECRET = ("password", "secret", "token", "key", "auth", "credential")
STATUS = {
    "VALIDATION_FAILED": 400,
    "AUTHENTICATION_REQUIRED": 401,
    "RESOURCE_NOT_FOUND": 404,
    "IDEMPOTENCY_CONFLICT": 409,
    "RATE_LIMIT_EXCEEDED": 429,
    "DEPENDENCY_UNAVAILABLE": 503,
}
PER_MINUTE = 120
KEPT = 1000


def without_secrets(value, name=""):
    """The same settings with every credential hidden."""
    if isinstance(value, dict):
        return {k: without_secrets(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [without_secrets(v, name) for v in value]
    if value is not None and any(s in name.lower() for s in SECRET) and name not in ("upsert_key", "id_field"):
        return "***"
    if name == "url" and isinstance(value, str) and "@" in value:
        scheme, _, rest = value.partition("://")
        return f"{scheme}://{rest.rpartition('@')[2]}"
    return value


class Problem(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def blueprint(cli):
    from flask import Blueprint, g, jsonify, request

    api = Blueprint("transport", __name__, url_prefix="/api/v1/transport")
    lock, calls, answered = threading.Lock(), [], {}

    def answer(data=None, problem=None, more=None):
        meta = {
            "request_id": g.request_id,
            "tenant_id": os.environ.get("PYREVERSEETL_TENANT_ID"),
            "api_version": "v1",
            **(more or {}),
        }
        error = {"code": problem.code, "message": str(problem)} if problem else None
        body = jsonify({"success": problem is None, "data": data, "meta": meta, "error": error})
        return body, STATUS[problem.code] if problem else 200

    @api.before_request
    def enter():
        given = request.headers.get("x-request-id", "")
        g.request_id = given if 0 < len(given) <= 100 and given.isprintable() else str(uuid.uuid4())
        token = os.environ.get("PYREVERSEETL_API_TOKEN")
        if not token:
            raise Problem("DEPENDENCY_UNAVAILABLE", "set PYREVERSEETL_API_TOKEN to use this API")
        scheme, _, sent = request.headers.get("authorization", "").partition(" ")
        if scheme.lower() != "bearer" or not hmac.compare_digest(sent.encode(), token.encode()):
            raise Problem("AUTHENTICATION_REQUIRED", "the bearer token is missing or wrong")
        with lock:
            now = time.monotonic()
            calls[:] = [t for t in calls if t > now - 60]
            if len(calls) >= PER_MINUTE:
                raise Problem("RATE_LIMIT_EXCEEDED", f"at most {PER_MINUTE} requests a minute")
            calls.append(now)

    @api.errorhandler(Problem)
    def refused(problem):
        return answer(problem=problem)

    def page(rows):
        try:
            limit, start = int(request.args.get("limit", 50)), int(request.args.get("cursor") or 0)
        except ValueError:
            raise Problem("VALIDATION_FAILED", "limit and cursor are numbers") from None
        if not 1 <= limit <= 200 or start < 0:
            raise Problem("VALIDATION_FAILED", "limit is 1 to 200")
        following = str(start + limit) if len(rows) > start + limit else None
        return answer(rows[start : start + limit], more={"next_cursor": following})

    def once(work):
        """The same Idempotency-Key again gives the same answer."""
        key = request.headers.get("idempotency-key")
        if not key:
            return work()
        asked = (request.path, request.get_data())
        with lock:
            before = answered.get(key)
            if before is None:
                answered[key] = (asked, None)
                while len(answered) > KEPT:
                    answered.pop(next(iter(answered)))
        if before is not None:
            if before[0] != asked:
                raise Problem("IDEMPOTENCY_CONFLICT", "this Idempotency-Key was used for another request")
            if before[1] is None:
                raise Problem("IDEMPOTENCY_CONFLICT", "the first request with this Idempotency-Key is still running")
            return before[1]
        try:
            result = work()
        except BaseException:
            with lock:
                answered.pop(key, None)
            raise
        with lock:
            answered[key] = (asked, result)
        return result

    def job(name):
        found = cli.activations.get(name)
        if found is None:
            raise Problem("RESOURCE_NOT_FOUND", f"no sync job '{name}'")
        return found

    def worked(result):
        if result.get("status") == "error":
            raise Problem("DEPENDENCY_UNAVAILABLE", result.get("message", "it did not work"))
        return answer({k: v for k, v in result.items() if k != "status"} | {"outcome": result["status"]})

    @api.get("/sync-jobs")
    def jobs():
        return page([without_secrets(a) for a in cli.activations.values()])

    @api.get("/sync-jobs/<name>")
    def one_job(name):
        return answer(without_secrets(job(name)))

    @api.post("/sync-jobs/<name>/runs")
    def run(name):
        job(name)
        stores = {
            "idempotency_store_path": os.environ.get("PYREVERSEETL_IDEMPOTENCY_STORE"),
            "dlq_store_path": os.environ.get("PYREVERSEETL_DLQ_STORE"),
        }
        return once(lambda: worked(cli.execute_activation(name, **stores)))

    @api.post("/replay")
    def replay():
        body = request.get_json(silent=True) or {}
        name, limit = body.get("sync_job"), body.get("limit")
        if not isinstance(name, str) or not (limit is None or (type(limit) is int and limit > 0)):
            raise Problem("VALIDATION_FAILED", "send sync_job, and limit as a number if any")
        job(name)
        store = os.environ.get("PYREVERSEETL_DLQ_STORE")
        if not store:
            raise Problem("DEPENDENCY_UNAVAILABLE", "set PYREVERSEETL_DLQ_STORE to the dead-letter queue")
        ledger = os.environ.get("PYREVERSEETL_IDEMPOTENCY_STORE")
        return once(lambda: worked(cli.replay(name, store, ledger, limit)))

    @api.get("/deliveries")
    def deliveries():
        name = request.args.get("sync_job")
        runs = [r for r in cli.runs.values() if name in (None, r["activation_id"])]
        return page(sorted(runs, key=lambda r: r["started_at"], reverse=True))

    @api.get("/deliveries/<run_id>")
    def delivery(run_id):
        if run_id not in cli.runs:
            raise Problem("RESOURCE_NOT_FOUND", f"no delivery '{run_id}'")
        return answer(cli.runs[run_id])

    return api
