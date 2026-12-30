"""The versioned API, and a feed that is read, refused and replayed for real."""

from __future__ import annotations

import importlib.util
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

pytest.importorskip("pyreverseetl")
pytest.importorskip("flask")

from cryptography.fernet import Fernet
from pyreverseetl.server import PyReverseETLServer, create_flask_app

SHARED = Path(__file__).parent.parent / "schemas" / "shared"
spec = importlib.util.spec_from_file_location("check", SHARED / "check.py")
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


@pytest.fixture()
def world():
    """A feed with two events, and a receiver that can be switched off."""
    state = {"up": True, "got": []}
    events = [
        dict(json.loads((SHARED / "examples" / "engagement.event.v1.json").read_text()), event_id=f"e{i}")
        for i in range(2)
    ]

    class Handler(BaseHTTPRequestHandler):
        def reply(self, status, body):
            raw = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("content-length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            new = [] if "after=end" in self.path else events
            self.reply(200, {"items": new, "cursor": "end", "more": False})

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["content-length"])))
            if state["up"]:
                state["got"].append(body)
            self.reply(200 if state["up"] else 400, {})

        def log_message(self, *_):
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    state["url"] = f"http://127.0.0.1:{httpd.server_port}"
    yield state
    httpd.shutdown()


@pytest.fixture()
def api(tmp_path, monkeypatch, world):
    for name, value in {
        "STATE_PATH": tmp_path / "state.json", "API_TOKEN": "right", "TENANT_ID": "t1",
        "DLQ_STORE": tmp_path / "dlq.db", "IDEMPOTENCY_STORE": tmp_path / "sent.db",
        # So that the system's keychain is never asked.
        "STATE_KEY": Fernet.generate_key().decode(),
    }.items():
        monkeypatch.setenv(f"PYREVERSEETL_{name}", str(value))
    server = PyReverseETLServer()
    server.create_workflow("outcomes", {"source": "api", "source_config": {
        "url": world["url"] + "/feed", "id_field": "event_id", "auth": {"type": "bearer", "token": "s3cret"}}})
    server.create_activation("to_hub", {"workflow_id": "outcomes", "destination": "webhook",
                                        "destination_config": {"url": world["url"], "auth": {"type": "none"}}})
    client = create_flask_app(server).test_client()

    def call(method, path, body=None, token="right", **headers):
        answer = client.open("/api/v1/transport" + path, method=method, json=body,
                             headers={"authorization": f"Bearer {token}", **headers})
        assert check.validate("response.v1", answer.json) == []
        return answer.status_code, answer.json

    call.client = client
    return call


def test_nothing_is_lost_in_an_outage(api, world):
    world["up"] = False
    status, body = api("POST", "/sync-jobs/to_hub/runs")
    assert (status, body["data"]["rows_failed"], body["data"]["rows_dead_lettered"]) == (200, 2, 2)
    world["up"] = True
    # The feed has moved on, so only the replay brings them.
    assert api("POST", "/sync-jobs/to_hub/runs")[1]["data"]["rows_read"] == 0
    assert api("POST", "/replay", {"sync_job": "to_hub"})[1]["data"]["delivered"] == 2
    assert api("POST", "/replay", {"sync_job": "to_hub"})[1]["data"]["tried"] == 0
    assert [e["event_id"] for e in world["got"]] == ["e0", "e1"]
    for event in world["got"]:
        assert check.validate("engagement.event.v1", event) == []
    status, body = api("GET", "/deliveries?limit=1")
    assert (len(body["data"]), body["meta"]["next_cursor"]) == (1, "1")


def test_a_repeated_request_runs_once(api, world):
    key = {"idempotency-key": "k1"}
    first = api("POST", "/sync-jobs/to_hub/runs", **key)
    assert api("POST", "/sync-jobs/to_hub/runs", **key) == first
    assert len(api("GET", "/deliveries")[1]["data"]) == 1
    status, body = api("POST", "/replay", {"sync_job": "to_hub"}, **key)
    assert (status, body["error"]["code"]) == (409, "IDEMPOTENCY_CONFLICT")


def test_strangers_and_mistakes_get_the_agreed_errors(api, monkeypatch):
    for call, wanted in [
        (lambda: api("GET", "/sync-jobs", token="wrong"), (401, "AUTHENTICATION_REQUIRED")),
        (lambda: api("GET", "/sync-jobs/none"), (404, "RESOURCE_NOT_FOUND")),
        (lambda: api("GET", "/sync-jobs?limit=0"), (400, "VALIDATION_FAILED")),
        (lambda: api("POST", "/replay", {}), (400, "VALIDATION_FAILED")),
    ]:
        status, body = call()
        assert (status, body["error"]["code"]) == wanted
    monkeypatch.delenv("PYREVERSEETL_API_TOKEN")
    assert api("GET", "/sync-jobs", token="")[0] == 503


def test_no_route_shows_a_credential(api):
    for path in ("/api/v1/transport/sync-jobs", "/workflows", "/activations"):
        answer = api.client.get(path, headers={"authorization": "Bearer right"})
        assert answer.status_code == 200
        assert "s3cret" not in answer.text


def test_the_boundaries_hold():
    assert check.main([str(SHARED.parent.parent)]) == 0
