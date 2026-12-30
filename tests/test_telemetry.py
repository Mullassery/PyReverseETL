"""What leaves for an observability tool, seen by a stand-in for one."""

from __future__ import annotations

import os
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

pytest.importorskip("pyreverseetl")

from cryptography.fernet import Fernet
from pyreverseetl.telemetry import scrub

KEY = Fernet.generate_key().decode()
TRACE = "0af7651916cd43dd8448eb211c80319c"
# In a program of its own: OpenTelemetry can be set up once in each.
PROGRAM = """
import sys
from pyreverseetl.server import PyReverseETLServer, create_flask_app
server = PyReverseETLServer()
cli, url = server._cli, sys.argv[1]
cli.create_workflow("w", "w", "api", "t", {"url": url + "/feed?who=ann"})
cli.create_activation("good", "w", "webhook", destination_config={"url": url + "/hook", "auth": {"type": "bearer", "token": "t"}})
cli.create_workflow("w2", "w2", "api", "t", {"url": url + "/broken?who=ann"})
cli.create_activation("bad", "w2", "webhook", destination_config={"url": url + "/hook", "auth": {"type": "none"}})
app = create_flask_app(server).test_client()
app.get("/health")
for name in ("good", "bad"):
    headers = {"traceparent": "00-TRACE-b7ad6b7169203331-01", "authorization": "Bearer key"}
    print(app.post(f"/api/v1/transport/sync-jobs/{name}/runs", headers=headers).status_code)
""".replace("TRACE", TRACE)


@pytest.fixture()
def world():
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def handle_one(self):
            body = self.rfile.read(int(self.headers.get("content-length") or 0))
            seen.append((self.path, dict(self.headers), body))
            broken = self.path.startswith("/broken")
            item = b'{"items": [{"id": "1", "phone": "491701234567"}], "cursor": "end", "more": false}'
            answer = item if self.path.startswith("/feed") else b"{}"
            self.send_response(400 if broken else 200)
            self.send_header("content-length", str(len(answer)))
            self.end_headers()
            self.wfile.write(answer)

        do_GET = do_POST = handle_one

        def log_message(self, *_):
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{httpd.server_port}", seen
    httpd.shutdown()


def run(program, url, tmp_path, **more):
    env = {k: v for k, v in os.environ.items() if not k.startswith("OTEL_")}
    env |= {"HOME": str(tmp_path), "USERPROFILE": str(tmp_path), "PYTHONPATH": os.pathsep.join(sys.path)}
    # Without it, the system's keychain is asked, and may ask a person.
    env |= {"PYREVERSEETL_STATE_KEY": KEY, "PYREVERSEETL_API_TOKEN": "key"}
    env |= {"PYREVERSEETL_IDEMPOTENCY_STORE": str(tmp_path / "sent"), **more}
    done = subprocess.run(
        [sys.executable, "-c", program, url], env=env, capture_output=True, text=True, timeout=40, check=False
    )
    assert done.returncode == 0, done.stderr
    return done


def test_errors_logs_and_traces_are_sent_without_anybody_in_them(world, tmp_path):
    pytest.importorskip("flask")
    pytest.importorskip("opentelemetry.exporter.otlp.proto.http")
    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
        ExportLogsServiceRequest,
    )
    from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import (
        ExportTraceServiceRequest,
    )

    url, seen = world
    done = run(PROGRAM, url, tmp_path, OTEL_EXPORTER_OTLP_ENDPOINT=url, OTEL_EXPORTER_OTLP_HEADERS="dd-api-key=k1")
    assert done.stdout.split() == ["200", "503"]

    def sent(path, kind):
        for p, headers, body in seen:
            if p == path:
                assert {k.lower(): v for k, v in headers.items()}["dd-api-key"] == "k1"
                yield kind.FromString(body)

    resources = [r for e in sent("/v1/traces", ExportTraceServiceRequest) for r in e.resource_spans]
    assert all("pyreverseetl" in str(r.resource) for r in resources)
    spans = [s for r in resources for part in r.scope_spans for s in part.spans]
    assert [s.name for s in spans] == ["run a sync job", "POST /api/v1/transport/sync-jobs/<name>/runs"] * 2
    assert {s.trace_id.hex() for s in spans} == {TRACE}
    assert spans[0].parent_span_id == spans[1].span_id
    assert [s.status.code for s in spans] == [0, 0, 2, 2]
    # The source and the destination see the same trace.
    for path in ("/feed", "/hook"):
        (headers,) = [h for p, h, _ in seen if p.startswith(path)]
        assert {k.lower(): v for k, v in headers.items()}["traceparent"] == f"00-{TRACE}-{spans[0].span_id.hex()}-01"

    logs = [
        x
        for e in sent("/v1/logs", ExportLogsServiceRequest)
        for r in e.resource_logs
        for part in r.scope_logs
        for x in part.log_records
    ]
    assert [x.severity_text for x in logs] == ["INFO", "ERROR"]
    assert logs[1].span_id == spans[2].span_id
    assert "could not run a sync job" in logs[1].body.string_value
    for private in ("ann", "4917"):
        assert private not in f"{spans}{logs}".replace("channel", "")


def test_a_sync_works_the_same_with_nobody_listening(world, tmp_path):
    pytest.importorskip("flask")
    url, seen = world
    assert run(PROGRAM, url, tmp_path).stdout.split() == ["200", "503"]
    assert not [p for p, _, _ in seen if p.startswith("/v1/")]
    (tmp_path / "sent").unlink()
    before = time.monotonic()
    done = run(PROGRAM, url, tmp_path, OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:9")
    assert done.stdout.split() == ["200", "503"]
    assert time.monotonic() - before < 45


@pytest.mark.parametrize(
    ("before", "after"),
    [
        ("no answer from ann@example.com, again", "no answer from [email], again"),
        ("to +491701234567.", "to [number]."),
        ("call +49 (170) 123-45 67 now", "call [number] now"),
        ("phone=491701234567", "phone=[number]"),
        ("(https://g.example/v23.0/messages?access_token=EAAG1)", "(https://g.example/v23.0/messages?...)"),
        ("postgres://me:secret@db.example:5432/x is away", "postgres://db.example:5432/x is away"),
        ("Bearer EAAtest0test0test0test012", "Bearer [secret]"),
        ("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc", "[secret]"),
        ("run 6f1c2a44-91c1-4d0e-8f6e-0d1f0b1a2c3d at 2026-12-30T01:34:26Z", None),
        ("HTTP 404 from http://127.0.0.1:8080/profiles/lookup", None),
    ],
)
def test_a_log_text_names_nobody_and_opens_nothing(before, after):
    assert scrub(before) == (after or before)
