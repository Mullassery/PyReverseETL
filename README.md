# PyReverseETL

**The open operational data activation runtime: move data from a source system into the tools your team actually works in, with a real lineage graph and real compliance enforcement.**

<!-- badges:start -->
[![PyPI Version](https://img.shields.io/pypi/v/PyReverseETL?logo=pypi&logoColor=white)](https://pypi.org/project/PyReverseETL/)
[![PyPI Downloads](https://img.shields.io/pypi/dm/PyReverseETL?label=downloads%2Fmonth&logo=pypi&logoColor=white)](https://pypistats.org/packages/pyreverseetl)
[![Python Versions](https://img.shields.io/pypi/pyversions/PyReverseETL?logo=python&logoColor=white)](https://pypi.org/project/PyReverseETL/)
[![License](https://img.shields.io/github/license/Mullassery/PyReverseETL)](https://github.com/Mullassery/PyReverseETL/blob/main/LICENSE)

[![CI](https://github.com/Mullassery/PyReverseETL/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Mullassery/PyReverseETL/actions/workflows/ci.yml)

[![GitHub Stars](https://img.shields.io/github/stars/Mullassery/PyReverseETL?style=social)](https://github.com/Mullassery/PyReverseETL/stargazers)
[![GitHub Forks](https://img.shields.io/github/forks/Mullassery/PyReverseETL?style=social)](https://github.com/Mullassery/PyReverseETL/forks)
[![Last Commit](https://img.shields.io/github/last-commit/Mullassery/PyReverseETL)](https://github.com/Mullassery/PyReverseETL/commits/main)
[![Open Issues](https://img.shields.io/github/issues/Mullassery/PyReverseETL)](https://github.com/Mullassery/PyReverseETL/issues)
<!-- badges:end -->

## What it is

PyReverseETL is a Rust sync engine with Python bindings and a CLI. `pyreverseetl execute`
opens a real connection to a real source, reads real records, runs them through a real
compliance/PII-masking engine, writes them to a real destination, and records a real
lineage edge (source, destination, record count, timestamps) that you can query afterward.
There is no simulated mode: if a connector isn't wired to a real backend yet, it's not
offered as an option and not silently faked.

## Features

- **Real connectors, real I/O.** PostgreSQL, MySQL, S3/S3-compatible object storage
  (MinIO) as source and destination; generic-schema read/write, incremental reads, upsert.
- **Real HTTP destinations.** Webhook destination with real auth (Bearer / API key /
  Basic) and JSON payload construction; CRM/marketing-automation REST adapters for
  Salesforce, HubSpot, Marketo, and Squid-CRM.
- **Connector plugin SDK (Python path).** A documented `pyreverseetl.connectors`
  entry-point group plus real local SQLite and optional DuckDB source/destination
  connectors, and an optional Postgres `psycopg` skeleton (`run_with_connector`).
  Third-party plugins are Python-level; the Rust `run_sync` engine still owns
  the built-in Postgres/MySQL/S3/webhook/CRM path.
- **Compliance/PII handling before data leaves the process.** Mask, remove, or truncate
  fields per-record; `Encrypt` is honestly reported as unresolved rather than faked.
- **Lineage tracking.** Every sync registers real source/destination nodes and appends a
  real edge (record count + timestamps) to an in-process lineage graph, queryable and
  exportable to JSON or Graphviz DOT.
- **Reliability in the real sync path.** Retry with backoff on transient HTTP failures,
  dry-run preview, schema-drift detection, and an idempotency ledger for crash-mid-batch
  recovery.
- **CLI + Python API + optional Flask REST server**, all backed by the same engine.

## Who it's for

- **Data and platform engineers** syncing operational data (Postgres/MySQL) into a CRM or
  marketing tool, with compliance/PII masking applied before it leaves the source.
- **Teams pushing to a webhook destination** with real auth for integrations that don't
  have a dedicated connector yet.
- **Anyone who needs to audit what moved where** — every sync records a real lineage edge
  you can query afterward, not just a log line.

## What it is not

- **Not a streaming/CDC platform.** Kafka, CDC streaming, and HDFS are not wired into the
  real sync path and are out of scope for this pass.
- **Not a Spark/PySpark transform engine.** The transformer is present from earlier work
  but not wired into `execute`/`run_sync`; several such modules return fixed, non-real
  numbers if called directly (documented inline, e.g. `SparkTransformer::submit`).
- **Python connector plugins are not loaded by the Rust core.** `run_sync` accepts
  only its fixed built-in connector set. Plugins registered under
  `pyreverseetl.connectors` run through the Python-level `run_with_connector`
  path, which does not write the Rust lineage graph. See
  [Connector plugins](#connector-plugins-python-path).
- **StatGuardian gates are CLI-level, not core-level.** `execute-activation`
  supports a live `--statguardian-url` sample gate and a file-based
  `--validation-report` gate. The Rust `run_sync` core itself does not call
  StatGuardian. A real cross-repo test lives in
  `tests/test_statguardian_live.py` (skipped when StatGuardian is not installed).
- **Not verified against live CRM accounts.** The Salesforce/HubSpot/Marketo/Squid
  adapters are real REST clients, but they were verified against local mock HTTP servers
  that assert the exact request shape (no live account was available). Please report
  request-shape mismatches against a real account as issues. The Squid-CRM standard-object
  path is create-only; it does not update an existing person/company record.
- **Not encryption.** `Encrypt` compliance actions are reported as unresolved rather than
  silently claimed to succeed.

## Connector status

| Connector | Direction | Status |
|---|---|---|
| PostgreSQL | source + destination | Real, via [`sqlx`](https://github.com/launchbadge/sqlx). Generic-schema read/write, incremental reads, upsert. Verified with a real Postgres container. |
| MySQL | source + destination | Real, via `sqlx`. Same capabilities as Postgres. Verified with a real MySQL container. |
| S3 / S3-compatible object storage (MinIO, etc.) | source + destination | Real, via [`aws-sdk-s3`](https://github.com/awslabs/aws-sdk-rust), with a custom-endpoint / path-style option for MinIO. JSON-lines and CSV implemented; Parquet/Avro/ORC/Iceberg/Delta return an explicit "not implemented" error rather than silently no-op'ing. Verified with a real MinIO container. |
| Webhook | destination | Real HTTP POST/PATCH/DELETE via `reqwest`, with real auth headers (Bearer/API key/Basic), or none: omit `auth` or send `{"type": "none"}` for an internal or signature-verified endpoint. |
| Another product's API (`api`) | source | Real, via `reqwest`. Reads a feed page by page, and goes on where the last run stopped. For PyCustomerHub, PyOutreach, or any feed in [the shared format](schemas/shared/README.md). |
| SQLite (`python/pyreverseetl/connectors.py`) | source + destination | Real local reads/writes via stdlib `sqlite3`, exposed through the Python connector-plugin path (`run_with_connector`), **not** the Rust `run_sync` engine. |
| DuckDB (`python/pyreverseetl/connectors.py`) | source + destination | Optional real local reads/writes via `duckdb`, including append/replace/upsert, tested against temporary database files. Python plugin path only; install with `PyReverseETL[duckdb]`. |
| Postgres (`python/pyreverseetl/connectors.py`) | source + destination | Optional `psycopg` skeleton for a local server, including read/append/replace/upsert. Python plugin path only; not live-warehouse support. Install with `PyReverseETL[postgres]`. |
| CRM (`core/src/adapters/salesforce.rs`) | destination | Real REST API client: OAuth2 token exchange, object-based create/upsert-by-external-ID/delete/describe. Verified against a local mock HTTP server. |
| CRM (`core/src/adapters/hubspot.rs`) | destination | Real v3-style REST API client (create, upsert-by-ID-property, delete, properties/schema). Verified against a mock server. |
| Marketing automation (`core/src/adapters/marketo.rs`) | destination | Real REST API client (identity token endpoint, bulk lead create/update, delete, describe). Verified against a mock server. |
| CRM (`core/src/adapters/squid_crm.rs`) | destination | Real Squid-CRM REST create for people/companies with a stable per-record `Idempotency-Key` and `X-Correlation-Id`; response replay, body-hash conflict handling, Bearer auth, and allowlisted payloads. Opt-in `update_existing` finds a person by email or a company by domain and PATCHes it. Verified against a mock server and a live Squid-CRM. |
| Other cloud object storage backends | source + destination | **Not implemented.** Returns an explicit error instead of a fake success. |
| StatGuardian gate | pre-sync gate | Wired in the CLI `execute-activation` path (`--statguardian-url` live `/validate`, or `--validation-report`); not in the Rust `run_sync` core. |
| Kafka, HDFS, Spark/PySpark transforms, CLI dashboard | — | Present from earlier work, out of scope for this pass, not wired into `execute`/`run_sync`. Treat as experimental. |

If you need a connector marked "not implemented" above, that's an honest gap, not a
documentation oversight — open an issue rather than assuming it works. The exact
third-party API each CRM/marketing adapter targets is named in the source file, not
repeated here to avoid implying vendor endorsement.

## Project status

**Beta.** Version 3.6.1. The Postgres/MySQL/S3/webhook paths are real and verified against
real services; the `web` source connector (MudFish-backed site crawling) is implemented
and unit-tested but not yet exercised end-to-end against a live site; the CRM/marketing
adapters are real but mock-verified only; several
modules from earlier work remain unwired and are called out as such above. For a blunt,
file-and-line-referenced list of what's tested vs. untested vs. broken vs. not built, see
[`docs/internal/ROADMAP_HONEST.md`](docs/internal/ROADMAP_HONEST.md). Changes are tracked in [CHANGELOG.md](CHANGELOG.md).

## What is tested

**Well**: automated tests run the real code, including failures, against the real database or service it needs. **Partly**: only some paths are tested, or a local stand-in replaces the outside service. **No**: no automated test runs it. Try anything not marked **Well** with your own setup before you rely on it.

| Area | Tested | How | Not tested |
|---|---|---|---|
| PostgreSQL to webhook | **Well** | A real database, also as part of the route from PyCustomerHub to PyOutreach | About 400 rows a second, one request per row; larger loads |
| Skipping rows already sent, retries, dead letters | **Well** | Repeated runs, outages and a lost record of what was sent | A run where nothing arrived still says success and exits 0; do not rely on the exit code yet |
| Consent, erasure and restriction checks | **Well** | Against files written by PyDSR and PyConsent records | No known gap |
| Another product's API as a source, and replay of dead letters | **Well** | Several pages, an outage in between, a refused token, and a full run through the command and API against a local server | A feed of more than a few pages |
| The API under `/api/v1/transport/` | **Well** | Every route against the agreed answer format, with a wrong token, repeats and mistakes | Several server processes: repeats and limits are counted in each |
| Errors, logs and traces over OpenTelemetry | **Partly** | A local collector; what is sent holds no email address, number or key | Datadog itself |
| Boundaries between the four products | **Well** | `schemas/shared/check.py`, in every test run | It finds names of tables, packages and events, not intent |
| PostgreSQL column types | **Partly** | Text, numbers and dates of common kinds | UUID, NUMERIC and arrays are read as empty |
| MySQL and S3 | **Partly** | Tests that need Docker, and are skipped without it | Real Amazon S3 |
| Salesforce, HubSpot, Marketo, Squid-CRM | **Partly** | Local stand-ins that check each request | Real accounts |
| Python connectors (SQLite, DuckDB) | **Partly** | Temporary local databases | The psycopg one, unless a server is set up |
| Reading only what changed | **Partly** | From an API | PostgreSQL, MySQL and S3: every run reads the whole table |
| Kafka, HDFS, Spark | **No** | No test | Not connected to a sync |

Last checked: 2026-12-30.

## Installation

```bash
pip install pyreverseetl
# or
uv pip install pyreverseetl

pyreverseetl --version   # prints the installed version, read straight from the compiled Rust core
```

This installs a compiled Rust extension (built with [maturin](https://github.com/PyO3/maturin)/PyO3)
plus the `pyreverseetl` console command. Requires Python 3.9+.

## Quick start

This spins up a real Postgres container, seeds a table, and syncs it to a webhook using
the real engine end to end.

```bash
docker run --rm -d -p 5432:5432 \
  -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=demo \
  --name pyreverseetl-demo-pg postgres:16

docker exec -i pyreverseetl-demo-pg psql -U postgres -d demo -c "
  CREATE TABLE customers (id INT PRIMARY KEY, name TEXT, email TEXT, ltv NUMERIC);
  INSERT INTO customers VALUES
    (1, 'Alice', 'alice@example.com', 4200.50),
    (2, 'Bob',   'bob@example.com',   1800.00);
"

# In another terminal: a throwaway HTTP endpoint to receive the synced rows
python3 -m http.server 8000 &   # or use https://webhook.site for a real inspectable URL

pyreverseetl create-workflow ltv_sync "LTV to webhook" postgres customers \
  --source-config '{"host":"localhost","port":5432,"database":"demo","username":"postgres","password":"postgres"}'

pyreverseetl create-activation ltv_to_hook ltv_sync webhook \
  --dest-config '{"url":"http://localhost:8000/hook","auth":{"type":"bearer","token":"demo"}}'

pyreverseetl execute ltv_to_hook
# {"status": "success", "run_id": "...", "rows_synced": 2, "rows_read": 2,
#  "rows_failed": 0, "compliance_violations": [], "duration_ms": 12,
#  "message": "Activation executed: 2 rows written to webhook"}

pyreverseetl lineage
# {"status": "success", "format": "json",
#  "lineage": {"nodes": {...}, "edges": [{"run_id": "...", "record_count": 2, ...}]}}
```

Mask PII before it ever leaves the process:

```bash
pyreverseetl execute ltv_to_hook --compliance-rules \
  '[{"id":"mask_email","rule_type":"pii_masking","target_fields":["email"],"action":{"type":"mask","pattern":"****"}}]'
```

## Singer target protocol

Consume Singer NDJSON and forward RECORD batches to a sink:

```bash
cat singer-output.ndjson | pyreverseetl-singer-target --output records.jsonl
```

```python
from pyreverseetl.singer import run_target, jsonl_sink
run_target(lines, jsonl_sink("records.jsonl"))
```

Supported messages: SCHEMA, RECORD (batched) and STATE (flushes the batch).
This is a protocol adapter; native Rust connectors remain the execution path.

## Connector plugins (Python path)

The Rust engine's connector set is fixed, so third-party connectors use a
separate Python-level interface. A plugin subclasses `BaseConnector` and
implements `read(config, limit)` and `write(config, rows)`:

```python
from pyreverseetl.connectors import (
    BaseConnector, get_connector, register_connector, run_with_connector,
)

class MyConnector(BaseConnector):
    name = "my_connector"

    def read(self, config, limit=None):
        return [{"id": 1, "name": "Alice"}]  # real I/O here

    def write(self, config, rows):
        return len(rows)  # real I/O here; raise instead of faking a count

register_connector("my_connector", MyConnector)
result = run_with_connector(
    "sqlite",
    {"path": "source.db", "table": "customers"},
    "sqlite",
    {"path": "destination.db", "table": "customers"},
    compliance_rules=[
        {
            "id": "mask_email",
            "rule_type": "pii_masking",
            "target_fields": ["email"],
            "action": {"type": "mask", "pattern": "****"},
        }
    ],
)
print(result.rows_read, result.rows_written, result.compliance_violations)
```

`run_with_connector` applies the same mask/remove/truncate actions as the core
compliance engine; `encrypt` is reported as an unresolved violation, never
faked. Set `dry_run=True` to read and apply compliance rules without calling
the destination's `write`.

Package a plugin by declaring an entry point (no core changes needed):

```toml
[project.entry-points."pyreverseetl.connectors"]
my_connector = "my_package.connectors:MyConnector"
```

The bundled `sqlite` connector is a real source/destination backed by stdlib
`sqlite3` (append, replace, and upsert with `upsert_key`). The optional
`duckdb` connector mirrors that behavior and is tested against temporary DuckDB
databases:

```bash
pip install "PyReverseETL[duckdb]"
```

```python
from pyreverseetl.connectors import run_with_connector

result = run_with_connector(
    "duckdb",
    {"path": "source.duckdb", "table": "customers"},
    "duckdb",
    {"path": "destination.duckdb", "table": "customers", "upsert_key": "id"},
)
print(result.rows_read, result.rows_written)
```

The optional `postgres` connector is a `psycopg` skeleton for a local server;
configure it with a `dsn`/`database_url` or host/database/user/password fields:

```bash
pip install "PyReverseETL[postgres]"
```

```python
result = run_with_connector(
    "postgres",
    {"dsn": "postgresql://user:pass@localhost:5432/demo", "table": "customers"},
    "postgres",
    {"dsn": "postgresql://user:pass@localhost:5432/demo", "table": "customers_copy"},
)
```

Neither Python driver is bundled. Missing drivers raise a clear install hint,
and Postgres tests skip unless `PYREVERSEETL_TEST_POSTGRES_DSN` points at a
reachable local server. Kafka, HDFS, Spark/PySpark transforms, and the CLI
dashboard remain experimental/unwired; no Python plugin path changes that.

## Changelog

### 3.5.0
- Optional `DuckDBConnector` (real local reads/writes) and
  `PostgresConnector` (local server via `psycopg`) for the Python connector
  plugin path, registered in the built-in registry and exported from
  `pyreverseetl`.

### 3.4.0
- `pyreverseetl.connectors` plugin interface with the `pyreverseetl.connectors`
  entry-point group.
- Real local SQLite source/destination connector (stdlib `sqlite3`) wired into
  the Python-level `run_with_connector` path, including compliance actions and
  dry-run previews.
- Tests use temporary SQLite databases for real reads/writes; the Rust
  `run_sync` path is unchanged.

### 3.3.1
- Encrypted CLI state (Fernet/keyring) with legacy plaintext migration.
- Key export/import for backup and recovery.
- Singer SCHEMA/RECORD/STATE target adapter.

## Encrypted local state

Workflow/activation credentials are no longer stored as plaintext JSON. The CLI
state file is encrypted with Fernet; the key lives in the OS keyring, or in
`PYREVERSEETL_STATE_KEY` for headless CI:

```bash
export PYREVERSEETL_STATE_KEY="$(python -c 'from cryptography.fernet import Fernet;print(Fernet.generate_key().decode())')"
```

Existing plaintext state is read and transparently re-encrypted on the next
save. Losing the key means losing the local state file (re-enter credentials);
the error is explicit rather than silently falling back to plaintext.

## Usage

### Python API

```python
import json
import pyreverseetl

result = pyreverseetl.run_sync(
    source_type="postgres",
    source_config=json.dumps({
        "host": "localhost", "port": 5432, "database": "demo",
        "username": "postgres", "password": "postgres", "table": "customers",
    }),
    destination_type="webhook",
    destination_config=json.dumps({
        "url": "http://localhost:8000/hook",
        "auth": {"type": "bearer", "token": "demo"},
    }),
    limit=None,
    compliance_rules=None,
)
print(result.rows_written, result.duration_ms)

# Real lineage graph accumulated across every run_sync call in this process
print(pyreverseetl.lineage_json())
print(pyreverseetl.lineage_dot())  # Graphviz DOT export
```

### PyCustomerHub → PyReverseETL → PyOutreach

PyReverseETL is the link that carries audiences from
[PyCustomerHub](https://github.com/Mullassery/PyCustomerHub), the CDP, to
[PyOutreach](https://github.com/Mullassery/PyOutreach), the journey engine:

```
PyCustomerHub ──audience changes──▶ PyReverseETL ──signed webhook, retries, DLQ, replay──▶ PyOutreach
      ▲                                                                                       │
      └──────────────── profile and consent lookups (read on demand, never copied) ──────────┘
```

PyCustomerHub decides who is in an audience; PyReverseETL moves each entry and
exit, incrementally, with retries, a dead-letter queue and replay; PyOutreach
decides what happens next. PyReverseETL keeps no profiles and runs no journeys.

```bash
pyreverseetl create-workflow audiences "Audience changes" api changes \
  --source-config '{"url": "https://hub.example/audiences/changes?tenant_id=<uuid>", "id_field": "event_id", "auth": {"type": "bearer", "token": "<PyCustomerHub key>"}}'
pyreverseetl create-activation to_pyoutreach audiences webhook \
  --dest-config '{"url": "https://outreach.example/v1/sources/pyreverseetl/audience-changes", "auth": {"type": "bearer", "token": "<ingest key>"}}'
pyreverseetl execute to_pyoutreach --idempotency-store sent.db --dlq-store dlq.db
pyreverseetl replay to_pyoutreach --idempotency-store sent.db --dlq-store dlq.db
```

Run both on a schedule. `execute` reads PyCustomerHub's API from where it last stopped (kept in
the idempotency store), and `replay` sends what PyOutreach refused or missed once more. The place
moves on only when every change arrived or is in the dead-letter queue. PyOutreach's own
`/v1/message-outcomes` goes back to PyCustomerHub and Squid-CRM the same way.

No product reads another's database: see [the boundaries](docs/adr/0002-boundaries-between-the-four-products.md)
and [the contracts](schemas/shared/README.md).

Add `?seed=true` to the URL for the first load of
an existing audience. PyOutreach's
[`docs/INTEGRATIONS.md`](https://github.com/Mullassery/PyOutreach/blob/main/docs/INTEGRATIONS.md#pyreverseetl)
has the row format.

### Squid-CRM activation

The `squid-crm` destination (`squid` still works) posts a real create to `/rest/people` or
`/rest/companies` with a stable per-record `Idempotency-Key`. Reusing the
same source record and payload after a transient failure replays Squid's
stored response instead of creating a duplicate; reusing the key with a
different body returns a non-retried conflict.

```python
import json
import pyreverseetl

result = pyreverseetl.run_sync(
    source_type="postgres",
    source_config=json.dumps({
        "host": "localhost", "port": 5432, "database": "warehouse",
        "username": "postgres", "password": "postgres", "table": "customers",
    }),
    destination_type="squid-crm",
    destination_config=json.dumps({
        "base_url": "http://localhost:3000",
        "object": "people",
        "idempotency_key_prefix": "warehouse-people",
        "update_existing": True,
        "auth": {"type": "bearer", "token": "squid-api-key"},
    }),
)
print(result.rows_written, result.rows_failed)
```

The field allowlist is intentionally small: people forward `first_name`,
`last_name`, `email`, `phone`, `job_title`, and `company_id`; companies
forward `name` and `domain`. Other source columns are not sent.

`update_existing` (default `false`) chooses between two modes:

| Mode | Unchanged record re-sent | Changed record re-sent |
| --- | --- | --- |
| `false` (create-only) | Replay of Squid's stored response; counts in `rows_written` | `409` idempotency conflict; counts in `rows_failed` |
| `true` | Lookup, then a replayed write; counts in `rows_written` | Lookup by natural key, then `PATCH /rest/{object}/{id}`; counts in `rows_written` |

With `update_existing`, the adapter looks a person up by primary email
(`emails.primaryEmail`) and a company by domain (`domainName.primaryLinkUrl`,
Squid-CRM 4983b92 or later) and updates the oldest live match. No match is
created. Each write's `Idempotency-Key` is the record key plus a hash of the
payload, so a retry replays and a change is a distinct write. A company with no
domain has no natural key and is always created. A changed email is a new
natural key, so it creates a new person rather than renaming the old one.
A change only to columns outside the allowlist is not sent at all.

### Reliability features

- **Retry with backoff**: every HubSpot/Salesforce/Marketo/Squid/webhook HTTP call
  retries transient failures (connection errors, timeouts, 429 rate limits) with
  exponential backoff. Squid-CRM retries reuse the same `Idempotency-Key`.
- **Dry run** (`--dry-run` / `dry_run=True`): reads from the real source and runs the real
  compliance engine, but never writes to the destination. `dry_run_preview` shows the exact
  payload each record would have sent.
  ```bash
  pyreverseetl execute my_activation --dry-run
  ```
- **Schema-drift detection** (`--schema-store <path>`): persists the last-seen
  field-name/type shape for a source→destination pair to a real SQLite file and reports any
  field added/removed/type-changed since the last run (`schema_changes`).
  ```bash
  pyreverseetl execute my_activation --schema-store .pyreverseetl/schema.db
  ```
- **Idempotency ledger** (`--idempotency-store <path>`): persists which exact record content
  was already sent to which destination to a real SQLite file. Re-running the same sync
  (e.g. after a crash mid-batch) skips records already synced (`rows_skipped_idempotent`)
  while still sending records whose content genuinely changed.
  ```bash
  pyreverseetl execute my_activation --idempotency-store .pyreverseetl/idempotency.db
  ```

### Consent re-check before export

An activation can carry a destination consent policy. Every execution then
re-evaluates each record's `consent.v1` record (the stack's shared consent
contract, from pyconsent) immediately before it is written, using the same
rules as PyTagShield and PyCustomerHub:

```bash
pyreverseetl create-activation ads_sync audience_wf webhook \
  --dest-config @dest.json \
  --consent-policy '{"purpose": "advertising", "vendor": "meta", "column": "consent"}'
pyreverseetl execute ads_sync --idempotency-store .pyreverseetl/ledger.db --dlq-store .pyreverseetl/dlq.db
```

| Policy field | Default | Meaning |
| --- | --- | --- |
| `purpose` | required | pyconsent purpose the export serves (`advertising`, `marketing_email`, `sale_sharing`, ...) |
| `vendor` | none | Destination vendor; must be granted in the record |
| `column` | `consent` | Source column holding the record (JSON object or JSON string) |
| `current_policy_version` | none | Records collected under another policy version need revalidation |
| `require_vendor_consent` | `true` | A vendor the record does not mention blocks the record |

- Only `ALLOW` and `RESTRICT` pass. A missing or invalid record, a denied
  purpose or vendor, a withdrawal, or an expired record suppresses the row:
  it is never sent, counted in `rows_suppressed_consent` and
  `consent_suppressions` (by reason, e.g. `consent:DENY:withdrawn`), and
  quarantined in the DLQ when one is configured.
- The consent column is removed before export; destinations never receive it.
- The check runs before the idempotency ledger on every execution, so a replay
  or re-drive is re-evaluated against current consent, never skipped or resent
  on the strength of an earlier run.
- `run_sync(..., consent_policy=json.dumps({...}))` does the same from Python.

PyCustomerHub's `activate-via-reverse-etl` already filters members by consent
before it fills the staging table; the policy here is the per-record check at
the moment of export.

### Erasure suppression (PyDSR)

An erased person must not reappear through a warehouse refresh, a replay or an old dead-letter queue. Give an activation an erasure policy pointing at the [PyDSR](https://github.com/Mullassery/PyDSR) erasure registry:

```bash
export PYDSR_ERASURE_KEY=...        # the same key PyDSR uses
pyreverseetl create-activation act wf webhook \
  --erasure-policy '{"registry": "/var/lib/pydsr/erasure.db", "identifiers": {"email": "email", "subject_id": "id"}}'
```

| Policy field | Meaning |
|---|---|
| `registry` | PyDSR's SQLite registry, read-only, or a JSON export: a list of fingerprints or `{"fingerprint": ...}` objects. |
| `identifiers` | Identifier kind → source column. |
| `key_env` | Environment variable that holds the HMAC key. Defaults to `PYDSR_ERASURE_KEY`. |

On every run, before the consent check:

- **Matching records are dropped.** A record whose identifiers match a tombstone is dropped: no preview, no export, and no copy in the dead-letter queue. The fingerprint is `HMAC-SHA256(key, "<kind>:<normalised value>")`; it is computed the same way as in PyDSR and is cross-checked in tests.
- **Old dead-letter rows are purged.** Existing dead-letter rows for erased people are deleted, so a later re-drive cannot send them.
- **Both are counted.** Results report `rows_suppressed_erasure` and `rows_purged_dlq_erasure`.

The Python binding takes the same policy as `run_sync(erasure_policy=json.dumps({...}))`.

### Restrictions and objections (PyDSR)

PyDSR 0.3 also records Art. 18 restrictions and Art. 21 objections. A
restriction policy reads that list from the same registry:

```bash
pyreverseetl create-activation act wf squid-crm \
  --restriction-policy '{"registry": "/var/lib/pydsr/erasure.db", "identifiers": {"email": "email"}, "scope": "direct_marketing"}'
```

- **Which entries apply.** Active entries (not lifted) whose scope is `all` or the policy's `scope`.
  Without `scope`, every active entry applies. A JSON export works too: objects with `fingerprint` and `scope`.
- **What happens to matching records.** They are left out of the export and are not dead-lettered.
  Unlike erasure, their existing dead-letter rows are kept: the data may still be stored, only not used.
- **Counting.** Results report `rows_suppressed_restriction`.
- **Python.** `run_sync(restriction_policy=...)`.

### Retention

`pyreverseetl retention` applies a [PyPrivacyCore](https://github.com/Mullassery/PyPrivacyCore)
retention plan to the two local stores, as listed in
[`privacy/retention-targets.yaml`](privacy/retention-targets.yaml):

- the dead-letter queue (`dead_letters.failed_at`);
- the idempotency store (`synced_records.synced_at`).

```bash
pyprivacycore retention-plan privacy/retention-targets.yaml --retention retention.yaml \
  | pyreverseetl retention --dlq-store dlq.db --idempotency-store idem.db   # --dry-run to count only
```

- **Which rows.** Rows at or before the cutoff are deleted.
- **Gaps.** A `REVIEW` item changes nothing.
- **Missing stores.** A store not given is reported as `skipped`.
- **Report.** Counts only.
- **Re-sending.** A record whose idempotency row is deleted is sent again on the
  next run if it is still in the audience.
- **Scheduling.** Run it from cron or from `pyreverseetl schedule` (below).

### Operations: backups, config, checks and the scheduler

| Command | What it does |
|---|---|
| `backup --dir D [--keep-days N] [--dlq-store F] [--idempotency-store F]` | Bundles the encrypted state file and the two SQLite stores (online backup) into one file, mode `0600`, encrypted with AES-256-GCM using `PYREVERSEETL_BACKUP_KEY` (32 bytes, base64; `--unencrypted` writes a plain tar). Deletes backups older than `--keep-days`; the newest always stays |
| `restore FILE --yes [...]` | Puts the files back, then deletes dead letters of people erased since, using the erasure policies of both the restored and the replaced config |
| `config-export [--out F]` | Workflows and activations as YAML (`pyreverseetl-config.v1`). Passwords, tokens, keys and secrets are written as `<redacted>` |
| `config-import F [--dry-run]` | Upserts by id. A `<redacted>` value keeps the stored one; `token_env: NAME` (any secret field plus `_env`) reads it from the environment |
| `privacy-check [--backup-dir D] [--plan P] [--dlq-store F]` | GDPR data checks with counts only; exits `1` if any fails |
| `schedule FILE [--once \| --run NAME]` | Runs jobs from a `pyreverseetl-schedule.v1` file: forever, once for what is due (for cron), or one job now |

**Privacy check.** It measures this deployment's data; it does not make or
certify anything compliant.

| Check | Fails or warns when |
|---|---|
| `erased_people_absent` | A dead letter holds the record of someone in an activation's PyDSR erasure registry (fail) |
| `activations_check_erasures`, `activations_check_consent` | An activation to an external destination has no erasure or consent policy (warn) |
| `retention_applied` | Rows are past their retention cutoff (warn; needs `--plan`) |
| `backup_recent`, `backup_encrypted`, `backup_retention` | No backup in 36 hours, any unencrypted backup (fail), or backups older than the keep period (warn) |

**Scheduler.** Jobs are `execute` (one activation), `backup`, `retention`,
`config-export`, `privacy-check` and `command` (another tool, e.g.
`pyprivacycore breach check`; its exit code is the outcome).
[`deploy/pyreverseetl-schedule.example.yaml`](deploy/pyreverseetl-schedule.example.yaml)
runs a sync every 15 minutes plus the nightly jobs. `every` takes `s`, `m`,
`h` or `d`; `at: "HH:MM"` (UTC) pins daily jobs. Runs are logged in
`<state>.ops.json` with outcomes and counts only. A failing job does not stop
the others.

### Compliance & PII handling

`DefaultComplianceEngine` (`pyreverseetl_core::governance::compliance_rules`) applies real
per-record rules before a write: mask a field, remove it, truncate it, or (for `Encrypt`)
honestly report it as unresolved — there is no real encryption implementation, and the
engine says so in `check_compliance` rather than silently claiming success.

### Architecture

```
Python CLI / API  →  pyreverseetl._core (PyO3 bindings)  →  pyreverseetl_core::execute_sync
                                                                  │
                                            ┌─────────────────────┼─────────────────────┐
                                       source read          compliance apply        destination write
                                  (postgres/mysql/s3)      (DefaultComplianceEngine)  (postgres/mysql/s3/
                                                                                       webhook/CRM/marketing-
                                                                                       automation adapters)
                                                                  │
                                                          lineage edge recorded
```

- **`core/`** — the Rust engine: connectors, the compliance engine, lineage tracking, the
  sync executor.
- **`python/src/`** — PyO3 bindings (`run_sync`, `lineage_json`, `lineage_dot`, plus the
  lower-level data-model classes `PyWorkflow`/`PyDestination`/etc.).
- **`python/pyreverseetl/`** — the installed Python package: `cli.py` (the `pyreverseetl`
  command) and `server.py` (an optional Flask REST wrapper around the same engine).

## Part of the Data Pipeline Reliability & Quality family

PyReverseETL is the last hop of a pipeline, and part of the Data Pipeline
Reliability & Quality family as well as the MarTech stack. The family shares
one finding format, PAIF 1.0, so a sync's problems land in the same report as
the warehouse checks on the table it reads.

`execute` takes `--paif PATH` to also write the run as PAIF:

```bash
pyreverseetl execute ltv_to_hubspot --dlq-store dlq.db --paif reports/ltv_to_hubspot.paif.json
```

* The resource is `reverse_etl.activation:<id>`, linked `upstream` to
  `dataset:<source table>` and `downstream` to
  `reverse_etl.destination:<type>`.
* Counts: rows read (`input`), written (`output`), refused by the destination
  (`rejected`) and skipped as already sent (`deduplicated`).
* Findings: `REVERSE_ETL.ACTIVATION.BLOCKED` (a validation report or
  StatGuardian stopped the run), `.ACTIVATION.FAILED`, `.ROWS.FAILED` (refused
  and not kept anywhere; high), `.ROWS.DEAD_LETTERED` (refused and kept for
  replay; medium), `.COMPLIANCE.VIOLATION`, `.SCHEMA.CHANGED`,
  `.CONSENT.NOT_ENFORCED`, and `.ROWS.SUPPRESSED` (held back by consent,
  erasure or restriction policy; info). The report has counts and reasons,
  never row values.
* With `PAIF_OUTPUT_DIR` set, a copy goes to the family's inbox, and
  `TRACEPARENT` / `PAIF_CORRELATION_ID` tie the run to the others.
* Exit codes: 0 ok; 1 the run failed or was blocked, or with `--paif` a
  finding at `--fail-on` or worse (default `high`); 2 an unknown activation or
  bad flag. Before this, a blocked or failed run printed an error and exited 0.

## Validation gate

```bash
# File-based report
pyreverseetl execute-activation my-activation --validation-report statguardian-report.json

# Live StatGuardian service: validate a sample before the real sync
pyreverseetl execute-activation my-activation --statguardian-url http://127.0.0.1:8000
```

A file report must have `"passed": true`; anything else blocks the sync. The
live `--statguardian-url` gate dry-runs a sample and calls the service's
`/validate`; a failure or network error blocks the real sync. It is a sample
gate, not a full-table scan.

## Documentation

- [docs/internal/ROADMAP_HONEST.md](docs/internal/ROADMAP_HONEST.md) — what's tested vs. untested vs. broken vs. not
  built, plus known technical debt.
- [docs/ROADMAP.md](docs/ROADMAP.md) — narrative roadmap.
- [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) — errors, logs and traces in Datadog or another tool.
- [CHANGELOG.md](CHANGELOG.md) — release history.
- [COMPLIANCE_CHECKLIST.md](COMPLIANCE_CHECKLIST.md) — compliance posture.
- [SECURITY.md](SECURITY.md) — how to report a vulnerability.

## Known issues and deferred work

**Blocked / failed:**
- Live Salesforce/HubSpot/Marketo/Squid verification (no accounts).
- Scheduler/run-history observability.
- CDC/streaming.

**Rejected / deferred:**
- Spark transforms and streaming CDC now — outside the proven sync path.

Full shipped/blocked/rejected detail: [`docs/internal/QUEUE_STATUS.md`](docs/internal/QUEUE_STATUS.md).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines and
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) for community standards.

```bash
# Rust: build, test, lint
cargo build -p pyreverseetl-core
cargo test -p pyreverseetl-core --lib          # unit tests (hermetic, no external services)
cargo clippy -p pyreverseetl-core --lib
cargo fmt

# Python bindings
maturin develop --release
pytest tests/ -v
```

The Docker-backed connector round-trip tests are `#[ignore]`d by default; run them
explicitly against real containers:

```bash
docker run --rm -d -p 5439:5432 -e POSTGRES_PASSWORD=postgres \
    -e POSTGRES_DB=pyreverseetl_test --name pyreverseetl-pg-test postgres:16
docker run --rm -d -p 3307:3306 -e MYSQL_ROOT_PASSWORD=mysql \
    -e MYSQL_DATABASE=pyreverseetl_test --name pyreverseetl-mysql-test mysql:8
docker run --rm -d -p 9000:9000 -e MINIO_ROOT_USER=minioadmin \
    -e MINIO_ROOT_PASSWORD=minioadmin --name pyreverseetl-minio-test minio/minio server /data

PYREVERSEETL_TEST_PG_PORT=5439 PYREVERSEETL_TEST_MYSQL_PORT=3307 \
PYREVERSEETL_TEST_MINIO_ENDPOINT=http://localhost:9000 \
    cargo test -p pyreverseetl-core --lib -- --ignored
```

## Related projects

Other tools from the same family, for adjacent parts of the data platform:

- [PyCustomerHub](https://github.com/Mullassery/PyCustomerHub) — the CDP: identity, profiles, audiences and consent. Its audience changes are a PyReverseETL source.
- [PyOutreach](https://github.com/Mullassery/PyOutreach) — the journey engine. PyReverseETL delivers PyCustomerHub's audience changes to it.

- [StatGuardian](../StatGuardian) — fast, declarative data quality framework (Rust): schema validation, drift detection, anomaly detection.
- [PyDBTGuard](../PyDBTGuard) — analyzes a dbt project's `manifest.json` to flag risky tests, map blast radius, and estimate test cost from static metadata.
- [PyAirflowTester](../PyAirflowTester) — dependency intelligence and quality assurance for Airflow and dbt pipelines.
- [PyBeamGuard](../PyBeamGuard) — Apache Beam and Dataflow pipeline analysis for pre-deployment validation, cost forecasting, hot-key detection, and reliability.
- [ClusterAudienceKit](../ClusterAudienceKit) — Rust-powered customer segmentation: RFM, clustering, churn, CLV, and lookalike audiences.
- [PyWeatherEnriched](../PyWeatherEnriched) — real historical weather and geocoding enrichment for ML pipelines.

[Browse all projects →](../Mullassery-profile)

## Privacy declaration

[`privacy/processing.yaml`](privacy/processing.yaml) declares what this software
does with personal data, in [PyPrivacyCore](https://github.com/Mullassery/PyPrivacyCore)
format: data categories, purposes, sources, destinations and the legal basis
the code enforces. Decisions that belong to whoever deploys it (controller,
assessments, processors, transfer mechanisms) are left as `TODO`. CI runs
`pyprivacycore validate privacy/` on every push. A deployment fills the
`TODO`s and runs `pyprivacycore validate --deployment`.
[PyDSR](https://github.com/Mullassery/PyDSR) reads the same file
(`pydsr new --registry`) to decide which systems a data-subject request must
reach.

## Which family tools are here: `pyreverseetl family`

PyReverseETL is one of the 16 tools of the Data Pipeline Reliability & Quality family, which hand
findings to each other as PAIF 1.0 files ([who owns what](https://github.com/Mullassery/PyTaskWireCheck/blob/main/docs/family/ownership.md)).
`pyreverseetl family` shows, from what is on this machine:

- which of the other tools are installed (in this Python environment, or on `PATH`), their
  versions and what each one covers; a tool found on `PATH` that cannot run is reported as
  broken, with the reason;
- which pipeline phases none of the installed tools covers, and which tool would;
- each tool's newest report in the findings inbox (`PAIF_OUTPUT_DIR`, or `--inbox DIR`):
  when it ran, which command, and how many findings of each severity.

```bash
pyreverseetl family              # readable report
pyreverseetl family --json       # family-report/1 JSON
pyreverseetl family --no-probe   # do not run '<tool> --version' on the tools found
```

It exits 0, or 2 when `--inbox` names a directory that does not exist. Every PAIF report PyReverseETL writes carries the
same view, without running anything, under `provenance.family`; `PAIF_FAMILY=0` leaves it
out.

## License

This project is licensed under the [Apache License 2.0](LICENSE).
