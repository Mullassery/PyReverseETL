"""Errors, logs and traces for an observability tool, as OpenTelemetry (OTLP over HTTP).

Off unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set. Needs `pip install
"pyreverseetl[otel]"`. See docs/OBSERVABILITY.md.

A sync never fails because of this: what cannot be sent is lost, no more.
"""

from __future__ import annotations

import functools
import logging
import os
import re
import sys
import traceback
import warnings

log = logging.getLogger("pyreverseetl")
# What went wrong is in every answer already; the screen stays as it was.
log.addHandler(logging.NullHandler())

COUNTS = ("rows_read", "rows_synced", "rows_failed", "rows_dead_lettered", "rows_skipped_idempotent", "sent", "failed")
# These speak HTTP to a sister product or somebody's webhook.
CARRIERS = ("api", "webhook", "squid_crm")
_started = False

_HIDE = (
    # What stands before the host in an address, and what follows its "?".
    (re.compile(r"(\w://)[^/\s@]+@"), r"\1"),
    (re.compile(r"(\w://[^\s?#\"')]+)[?#][^\s\"')]*"), r"\1?..."),
    (re.compile(r"[\w.+%-]+@[\w-]+(\.[\w-]+)+"), "[email]"),
    (re.compile(r"\+(?:[ \-.()/]*\d){7,}"), "[number]"),
    (re.compile(r"(?<![\w.-])\d{7,}(?![\w-])"), "[number]"),
    (re.compile(r"(?<![\w.-])(?=[\w.-]*\d[\w.-]*\d[\w.-]*\d)(?:[\w.-]{40,}|[\w-]{20,})"), "[secret]"),
)
_UUID = re.compile(r"\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b", re.IGNORECASE)


def scrub(text: str) -> str:
    """Takes out what could name a person or open a door. UUIDs stay, to find things by."""
    parts, last = [], 0
    for found in _UUID.finditer(text):
        parts += [_hide(text[last : found.start()]), found.group()]
        last = found.end()
    return "".join([*parts, _hide(text[last:])])


def _hide(text: str) -> str:
    for pattern, instead in _HIDE:
        text = pattern.sub(instead, text)
    return text


def _wanted(signal: str) -> bool:
    env = os.environ
    address = env.get("OTEL_EXPORTER_OTLP_ENDPOINT") or env.get(f"OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")
    on = env.get("OTEL_SDK_DISABLED", "").lower() != "true" and env.get(f"OTEL_{signal}_EXPORTER") != "none"
    return bool(address) and on


def start() -> bool:
    """Starts sending, once. False if nobody asked for it or it is not installed."""
    global _started
    traces, logs = _wanted("TRACES"), _wanted("LOGS")
    if _started or not (traces or logs):
        return _started
    try:
        from opentelemetry.sdk.resources import Resource
    except ImportError:
        print('OTEL_EXPORTER_OTLP_ENDPOINT needs: pip install "pyreverseetl[otel]"', file=sys.stderr)
        return False
    from importlib.metadata import PackageNotFoundError, version

    about = {}
    if not os.environ.get("OTEL_SERVICE_NAME") and "service.name=" not in os.environ.get(
        "OTEL_RESOURCE_ATTRIBUTES", ""
    ):
        about["service.name"] = "pyreverseetl"
    try:
        about["service.version"] = version("pyreverseetl")
    except PackageNotFoundError:
        pass
    resource = Resource.create(about)
    if traces:
        from opentelemetry import trace
        from opentelemetry.exporter.otlp.proto.http.trace_exporter import (
            OTLPSpanExporter,
        )
        from opentelemetry.sdk.trace import TracerProvider
        from opentelemetry.sdk.trace.export import BatchSpanProcessor

        provider = TracerProvider(resource=resource)
        provider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
        trace.set_tracer_provider(provider)
    if logs:
        log.addHandler(_handler(resource))
        log.setLevel(logging.INFO)
    _started = True
    return True


def _handler(resource) -> logging.Handler:
    with warnings.catch_warnings():
        # The old names warn in new versions; the new ones are missing in old ones.
        warnings.simplefilter("ignore", DeprecationWarning)
        try:
            from opentelemetry.logs import SeverityNumber
            from opentelemetry.sdk.logs import LoggerProvider
            from opentelemetry.sdk.logs.export import BatchLogRecordProcessor
        except ImportError:
            from opentelemetry._logs import SeverityNumber
            from opentelemetry.sdk._logs import LoggerProvider
            from opentelemetry.sdk._logs.export import BatchLogRecordProcessor
        try:
            from opentelemetry.exporter.otlp.proto.http.log_exporter import (
                OTLPLogExporter,
            )
        except ImportError:
            from opentelemetry.exporter.otlp.proto.http._log_exporter import (
                OTLPLogExporter,
            )
    provider = LoggerProvider(resource=resource)
    provider.add_log_record_processor(BatchLogRecordProcessor(OTLPLogExporter()))
    logger = provider.get_logger("pyreverseetl")
    levels = {
        "DEBUG": SeverityNumber.DEBUG,
        "INFO": SeverityNumber.INFO,
        "WARNING": SeverityNumber.WARN,
        "ERROR": SeverityNumber.ERROR,
        "CRITICAL": SeverityNumber.FATAL,
    }

    class Handler(logging.Handler):
        def emit(self, record):
            try:
                more = {k: scrub(v) if isinstance(v, str) else v for k, v in getattr(record, "about", {}).items()}
                if record.exc_info and record.exc_info[1]:
                    kind, error, trace = record.exc_info
                    more["exception.type"] = kind.__name__
                    more["exception.message"] = scrub(str(error))
                    more["exception.stacktrace"] = "".join(traceback.format_tb(trace))
                logger.emit(
                    timestamp=int(record.created * 1e9),
                    severity_text=record.levelname,
                    severity_number=levels.get(record.levelname, SeverityNumber.INFO),
                    body=scrub(record.getMessage()),
                    attributes=more,
                )
            except Exception:  # noqa: BLE001 - a log line must not stop a sync
                self.handleError(record)

    return Handler()


def _trace():
    """OpenTelemetry's tracing, if this program or the one around it loaded it."""
    if "opentelemetry.trace" not in sys.modules:
        return None
    from opentelemetry import trace

    return trace


def watched(what: str):
    """One span for each run of a sync job, and a log line if it did not go well."""

    def wrap(work):
        @functools.wraps(work)
        def run(self, activation_id, *args, **kwargs):
            trace = _trace()
            if trace is None:
                return _judged(work(self, activation_id, *args, **kwargs), what, activation_id, None)
            tracer = trace.get_tracer("pyreverseetl")
            with tracer.start_as_current_span(
                what, attributes={"sync_job": activation_id}, record_exception=False
            ) as span:
                return _judged(work(self, activation_id, *args, **kwargs), what, activation_id, span)

        return run

    return wrap


def _judged(result: dict, what: str, name: str, span) -> dict:
    counts = {k: result[k] for k in COUNTS if isinstance(result.get(k), int)}
    about = {"sync_job": name, "run_id": str(result.get("run_id", "")), **counts}
    if span is not None:
        span.set_attributes(about)
    if result.get("status") == "error":
        log.error("could not %s: %s", what, result.get("message"), extra={"about": about})
        if span is not None:
            span.set_status(_trace().StatusCode.ERROR)
    elif counts.get("rows_failed") or counts.get("failed"):
        log.warning("%s: some rows were refused", what, extra={"about": about})
    else:
        log.info("%s: done", what, extra={"about": about})
    return result


def carried(kind: str, config: dict) -> dict:
    """The settings of a source or destination, with the header that makes its side part of the same trace."""
    if kind not in CARRIERS or _trace() is None:
        return config
    from opentelemetry.trace.propagation.tracecontext import (
        TraceContextTextMapPropagator,
    )

    headers: dict[str, str] = {}
    TraceContextTextMapPropagator().inject(headers)
    if "traceparent" not in headers:
        return config
    given = config.get("extra_headers") or {}
    return {**config, "extra_headers": {"traceparent": headers["traceparent"], **given}}


def watch_requests(app) -> None:
    """One span for each request to the Flask app, which carries on the caller's trace."""
    if not start():
        return
    from flask import g, request
    from opentelemetry import context, trace
    from opentelemetry.trace.propagation.tracecontext import (
        TraceContextTextMapPropagator,
    )

    tracer = trace.get_tracer("pyreverseetl")

    @app.before_request
    def enter():
        # The route, never the path: a path can hold anything.
        route = request.url_rule.rule if request.url_rule else "(none)"
        if route in ("/health", "/metrics"):
            return
        span = tracer.start_span(
            f"{request.method} {route}",
            context=TraceContextTextMapPropagator().extract(_lower(request)),
            kind=trace.SpanKind.SERVER,
            attributes={"http.request.method": request.method, "http.route": route},
        )
        g.telemetry = (span, context.attach(trace.set_span_in_context(span)))

    @app.after_request
    def answered(response):
        if "telemetry" in g:
            span = g.telemetry[0]
            span.set_attribute("http.response.status_code", response.status_code)
            if response.status_code >= 500:
                span.set_status(trace.StatusCode.ERROR)
        return response

    @app.teardown_request
    def leave(_error):
        if "telemetry" in g:
            span, token = g.pop("telemetry")
            context.detach(token)
            span.end()


def _lower(request) -> dict:
    return {k.lower(): v for k, v in request.headers.items()}
