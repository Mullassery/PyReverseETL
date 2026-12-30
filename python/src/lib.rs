use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyreverseetl_core::adapters::AuthMethod as AdapterAuth;
use pyreverseetl_core::connectors::{
    ApiConfig, MySQLConfig, ObjectStorageConfig, PostgreSQLConfig, TableFormat, WebConfig,
};
use pyreverseetl_core::destination::DestinationType;
use pyreverseetl_core::entity::EntityType;
use pyreverseetl_core::governance::{ComplianceRule, RuleAction, RuleType};
use pyreverseetl_core::workflow::SourceType;
use pyreverseetl_core::{
    execute_sync, replay_dead_letters, Activation, Destination, DestinationSpec, Entity,
    ExecuteOptions, LineageStore, SourceSpec, SyncRun, Workflow,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

#[pyclass]
pub struct PyWorkflow {
    inner: Workflow,
}

#[pymethods]
impl PyWorkflow {
    #[staticmethod]
    #[pyo3(signature = (name, owner, source_type, table_name=None))]
    pub fn new(name: &str, owner: &str, source_type: &str, table_name: Option<&str>) -> Self {
        let source = match source_type {
            "table" => SourceType::Table {
                table_name: table_name.unwrap_or("default").to_string(),
            },
            _ => SourceType::Table {
                table_name: table_name.unwrap_or("default").to_string(),
            },
        };
        PyWorkflow {
            inner: Workflow::new(name, owner, source),
        }
    }

    #[getter]
    pub fn id(&self) -> String {
        self.inner.id.clone()
    }

    #[getter]
    pub fn name(&self) -> String {
        self.inner.name.clone()
    }

    pub fn with_description(&mut self, desc: &str) -> PyResult<()> {
        self.inner = self.inner.clone().with_description(desc);
        Ok(())
    }

    pub fn add_mapping(&mut self, source: &str, dest: &str) -> PyResult<()> {
        self.inner = self.inner.clone().add_mapping(source, dest);
        Ok(())
    }

    pub fn set_enabled(&mut self, enabled: bool) -> PyResult<()> {
        self.inner = self.inner.clone().set_enabled(enabled);
        Ok(())
    }
}

#[pyclass]
pub struct PyDestination {
    inner: Destination,
}

#[pymethods]
impl PyDestination {
    #[staticmethod]
    pub fn new(name: &str, dest_type: &str) -> Self {
        let dtype = match dest_type {
            "salesforce" => DestinationType::Salesforce,
            "hubspot" => DestinationType::HubSpot,
            "kafka" => DestinationType::Kafka,
            "squid-crm" | "squid_crm" | "squid" => DestinationType::SquidCrm,
            "webhook" => DestinationType::Webhook,
            _ => DestinationType::Webhook,
        };
        PyDestination {
            inner: Destination::new(name, dtype),
        }
    }

    #[getter]
    pub fn id(&self) -> String {
        self.inner.id.clone()
    }

    #[getter]
    pub fn name(&self) -> String {
        self.inner.name.clone()
    }

    pub fn set_enabled(&mut self, enabled: bool) -> PyResult<()> {
        self.inner = self.inner.clone().set_enabled(enabled);
        Ok(())
    }
}

#[pyclass]
pub struct PyActivation {
    inner: Activation,
}

#[pymethods]
impl PyActivation {
    #[staticmethod]
    pub fn new(name: &str, workflow_id: &str, owner: &str) -> Self {
        PyActivation {
            inner: Activation::new(name, workflow_id, owner),
        }
    }

    #[getter]
    pub fn id(&self) -> String {
        self.inner.id.clone()
    }

    #[getter]
    pub fn name(&self) -> String {
        self.inner.name.clone()
    }

    pub fn add_destination(&mut self, dest_id: &str) -> PyResult<()> {
        self.inner = self.inner.clone().add_destination(dest_id);
        Ok(())
    }

    pub fn set_enabled(&mut self, enabled: bool) -> PyResult<()> {
        self.inner = self.inner.clone().set_enabled(enabled);
        Ok(())
    }
}

#[pyclass]
pub struct PyEntity {
    inner: Entity,
}

#[pymethods]
impl PyEntity {
    #[staticmethod]
    pub fn new(entity_type: &str, key_field: &str, id: &str) -> Self {
        let etype = match entity_type {
            "customer" => EntityType::Customer,
            "account" => EntityType::Account,
            "company" => EntityType::Company,
            _ => EntityType::Customer,
        };
        PyEntity {
            inner: Entity::new(etype, key_field, id),
        }
    }

    #[getter]
    pub fn id(&self) -> String {
        self.inner.id.clone()
    }

    pub fn add_trait(&mut self, name: &str, value: &str) -> PyResult<()> {
        self.inner = self.inner.clone().add_trait(name, serde_json::json!(value));
        Ok(())
    }

    pub fn add_attribute(&mut self, key: &str, value: &str) -> PyResult<()> {
        self.inner = self
            .inner
            .clone()
            .add_attribute(key, serde_json::json!(value));
        Ok(())
    }
}

#[pyclass]
pub struct PySyncRun {
    inner: SyncRun,
}

#[pymethods]
impl PySyncRun {
    #[staticmethod]
    pub fn new(workflow_id: &str, activation_id: &str) -> Self {
        PySyncRun {
            inner: SyncRun::new(workflow_id, activation_id),
        }
    }

    #[getter]
    pub fn id(&self) -> String {
        self.inner.id.clone()
    }

    #[getter]
    pub fn status(&self) -> String {
        self.inner.status.to_string()
    }

    pub fn mark_running(&mut self) -> PyResult<()> {
        self.inner.mark_running();
        Ok(())
    }

    pub fn mark_success(&mut self) -> PyResult<()> {
        self.inner.mark_success();
        Ok(())
    }

    pub fn record_processed(&mut self, count: u64) -> PyResult<()> {
        self.inner.record_processed(count);
        Ok(())
    }
}

// -- Real sync engine bindings --------------------------------------------
//
// Everything below wires the Python layer to `pyreverseetl_core::execute_sync`
// -- the real engine that reads from a live source connector, applies real
// compliance rules, writes through a real destination connector/adapter, and
// records real lineage. `python/pyreverseetl/cli.py`'s `execute_activation()`
// used to be a standalone in-memory dict simulator that never reached this
// crate at all; `run_sync` is what it calls now.

fn py_err(e: impl std::fmt::Display) -> PyErr {
    PyValueError::new_err(e.to_string())
}

fn parse_json(s: &str) -> PyResult<Value> {
    serde_json::from_str(s).map_err(py_err)
}

fn get_str<'a>(v: &'a Value, key: &str) -> PyResult<&'a str> {
    v.get(key)
        .and_then(|x| x.as_str())
        .ok_or_else(|| py_err(format!("missing required string field '{key}'")))
}

fn get_str_opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn get_u16(v: &Value, key: &str, default: u16) -> u16 {
    v.get(key)
        .and_then(|x| x.as_u64())
        .map(|n| n as u16)
        .unwrap_or(default)
}

fn build_object_storage_config(config: &Value) -> PyResult<ObjectStorageConfig> {
    let bucket = get_str(config, "bucket")?;
    let path = get_str(config, "path")?;
    let mut cfg = ObjectStorageConfig::s3(bucket, path);
    if get_str_opt(config, "format") == Some("csv") {
        cfg = cfg.with_format(TableFormat::csv());
    }
    if let (Some(endpoint), Some(access_key), Some(secret_key)) = (
        get_str_opt(config, "endpoint"),
        get_str_opt(config, "access_key"),
        get_str_opt(config, "secret_key"),
    ) {
        cfg = cfg.with_minio(endpoint, access_key, secret_key);
    }
    if let Some(region) = get_str_opt(config, "region") {
        cfg.region = region.to_string();
    }
    Ok(cfg)
}

fn build_source_spec(source_type: &str, config: &Value) -> PyResult<SourceSpec> {
    match source_type {
        "postgres" => {
            let mut cfg = PostgreSQLConfig::new(
                get_str(config, "host")?,
                get_u16(config, "port", 5432),
                get_str(config, "database")?,
                get_str(config, "username")?,
                get_str(config, "password")?,
                get_str(config, "table")?,
            );
            if let Some(c) = get_str_opt(config, "incremental_column") {
                cfg = cfg.with_incremental_column(c);
            }
            Ok(SourceSpec::Postgres(cfg))
        }
        "mysql" => {
            let mut cfg = MySQLConfig::new(
                get_str(config, "host")?,
                get_u16(config, "port", 3306),
                get_str(config, "database")?,
                get_str(config, "username")?,
                get_str(config, "password")?,
                get_str(config, "table")?,
            );
            if let Some(c) = get_str_opt(config, "incremental_column") {
                cfg = cfg.with_incremental_column(c);
            }
            Ok(SourceSpec::MySQL(cfg))
        }
        "s3" => Ok(SourceSpec::S3(build_object_storage_config(config)?)),
        "api" => {
            let token = match config.get("auth") {
                None => None,
                Some(auth) => match get_str(auth, "type")? {
                    "bearer" => Some(get_str(auth, "token")?.to_string()),
                    "none" => None,
                    other => {
                        return Err(py_err(format!(
                            "an api source takes auth type bearer or none, not '{other}'"
                        )))
                    }
                },
            };
            let mut cfg = ApiConfig::new(get_str(config, "url")?, token).map_err(py_err)?;
            if let Some(field) = get_str_opt(config, "id_field") {
                cfg.id_field = field.to_string();
            }
            for (name, value) in config
                .get("extra_headers")
                .and_then(|v| v.as_object())
                .into_iter()
                .flatten()
            {
                let value = value.as_str().ok_or_else(|| {
                    py_err(format!("extra_headers value for '{name}' must be a string"))
                })?;
                cfg.extra_headers.push((name.clone(), value.to_string()));
            }
            Ok(SourceSpec::Api(cfg))
        }
        "web" => {
            let mut cfg = WebConfig {
                seed_url: get_str(config, "seed_url")?.to_string(),
                ..Default::default()
            };
            if let Some(v) = config.get("max_depth").and_then(|v| v.as_u64()) {
                cfg.max_depth = v as usize;
            }
            if let Some(v) = config.get("max_urls").and_then(|v| v.as_u64()) {
                cfg.max_urls = v as usize;
            }
            if let Some(v) = config.get("same_domain").and_then(|v| v.as_bool()) {
                cfg.same_domain = v;
            }
            if let Some(v) = config.get("render_js").and_then(|v| v.as_bool()) {
                cfg.render_js = v;
            }
            Ok(SourceSpec::Web(cfg))
        }
        other => Err(py_err(format!(
            "unsupported source_type '{other}' (supported: postgres, mysql, s3, web, api)"
        ))),
    }
}

fn build_auth(config: &Value) -> PyResult<AdapterAuth> {
    let auth = config
        .get("auth")
        .ok_or_else(|| py_err("missing 'auth' object in destination config"))?;
    match get_str(auth, "type")? {
        "bearer" => Ok(AdapterAuth::Bearer {
            token: get_str(auth, "token")?.to_string(),
        }),
        "api_key" => Ok(AdapterAuth::ApiKey {
            key: get_str(auth, "key")?.to_string(),
        }),
        "basic" => Ok(AdapterAuth::Basic {
            username: get_str(auth, "username")?.to_string(),
            password: get_str(auth, "password")?.to_string(),
        }),
        "oauth" => Ok(AdapterAuth::OAuth {
            client_id: get_str(auth, "client_id")?.to_string(),
            client_secret: get_str(auth, "client_secret")?.to_string(),
            refresh_token: get_str_opt(auth, "refresh_token").map(|s| s.to_string()),
        }),
        "none" => Ok(AdapterAuth::None),
        other => Err(py_err(format!("unsupported auth type '{other}'"))),
    }
}

fn json_object_to_map(v: &Value) -> HashMap<String, Value> {
    v.as_object()
        .map(|o| o.clone().into_iter().collect())
        .unwrap_or_default()
}

fn build_destination_spec(destination_type: &str, config: &Value) -> PyResult<DestinationSpec> {
    match destination_type {
        "postgres" => {
            let mut cfg = PostgreSQLConfig::new(
                get_str(config, "host")?,
                get_u16(config, "port", 5432),
                get_str(config, "database")?,
                get_str(config, "username")?,
                get_str(config, "password")?,
                get_str(config, "table")?,
            );
            if let Some(k) = get_str_opt(config, "upsert_key") {
                cfg = cfg.with_upsert_key(k);
            }
            Ok(DestinationSpec::Postgres(cfg))
        }
        "mysql" => {
            let mut cfg = MySQLConfig::new(
                get_str(config, "host")?,
                get_u16(config, "port", 3306),
                get_str(config, "database")?,
                get_str(config, "username")?,
                get_str(config, "password")?,
                get_str(config, "table")?,
            );
            if let Some(k) = get_str_opt(config, "upsert_key") {
                cfg = cfg.with_upsert_key(k);
            }
            Ok(DestinationSpec::MySQL(cfg))
        }
        "s3" => Ok(DestinationSpec::S3(build_object_storage_config(config)?)),
        "webhook" => Ok(DestinationSpec::Webhook {
            config: json_object_to_map(config),
            // A webhook may need no credentials (internal endpoint, or one
            // that verifies a payload signature instead): `auth` is optional
            // here and `{"type": "none"}` is accepted explicitly.
            auth: if config.get("auth").is_some() {
                build_auth(config)?
            } else {
                AdapterAuth::None
            },
        }),
        "salesforce" => Ok(DestinationSpec::Salesforce {
            config: json_object_to_map(config),
            auth: build_auth(config)?,
        }),
        "hubspot" => Ok(DestinationSpec::HubSpot {
            config: json_object_to_map(config),
            auth: build_auth(config)?,
        }),
        "marketo" => Ok(DestinationSpec::Marketo {
            config: json_object_to_map(config),
            auth: build_auth(config)?,
        }),
        "squid-crm" | "squid_crm" | "squid" => Ok(DestinationSpec::SquidCrm {
            config: json_object_to_map(config),
            auth: build_auth(config)?,
        }),
        other => Err(py_err(format!(
            "unsupported destination_type '{other}' (supported: postgres, mysql, s3, webhook, salesforce, hubspot, marketo, squid)"
        ))),
    }
}

fn build_compliance_rules(json: Option<&str>) -> PyResult<Vec<ComplianceRule>> {
    let Some(json) = json else {
        return Ok(Vec::new());
    };
    let value = parse_json(json)?;
    let arr = value
        .as_array()
        .ok_or_else(|| py_err("compliance_rules must be a JSON array"))?;
    arr.iter()
        .map(|rule| {
            let id = get_str(rule, "id")?.to_string();
            let rule_type = match get_str(rule, "rule_type")? {
                "pii_masking" => RuleType::PiiMasking,
                "retention" => RuleType::Retention,
                "compliance" => RuleType::Compliance,
                "custom" => RuleType::Custom,
                other => return Err(py_err(format!("unknown rule_type '{other}'"))),
            };
            let target_fields = rule
                .get("target_fields")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let action_obj = rule
                .get("action")
                .ok_or_else(|| py_err("compliance rule missing 'action'"))?;
            let action = match get_str(action_obj, "type")? {
                "mask" => RuleAction::Mask(
                    get_str_opt(action_obj, "pattern")
                        .unwrap_or("****")
                        .to_string(),
                ),
                "remove" => RuleAction::Remove,
                "truncate" => RuleAction::Truncate(
                    action_obj
                        .get("length")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(10) as usize,
                ),
                "encrypt" => RuleAction::Encrypt,
                other => return Err(py_err(format!("unknown action type '{other}'"))),
            };
            Ok(ComplianceRule::new(id, rule_type, target_fields, action))
        })
        .collect()
}

static LINEAGE: OnceLock<LineageStore> = OnceLock::new();

fn lineage_store() -> &'static LineageStore {
    LINEAGE.get_or_init(LineageStore::new)
}

/// The real result of one sync run: real counts, real timestamps.
#[pyclass]
pub struct PySyncResult {
    #[pyo3(get)]
    pub run_id: String,
    #[pyo3(get)]
    pub rows_read: u64,
    #[pyo3(get)]
    pub rows_written: u64,
    #[pyo3(get)]
    pub rows_failed: u64,
    #[pyo3(get)]
    pub compliance_violations: Vec<String>,
    #[pyo3(get)]
    pub started_at: String,
    #[pyo3(get)]
    pub completed_at: String,
    #[pyo3(get)]
    pub duration_ms: i64,
    #[pyo3(get)]
    pub dry_run: bool,
    /// Only non-empty when `dry_run=True`: the exact post-compliance JSON
    /// payload for every record that would have been sent, one string per
    /// record.
    #[pyo3(get)]
    pub dry_run_preview: Vec<String>,
    /// Only non-empty when `schema_store_path` was passed to `run_sync`: a
    /// human-readable description of every field-name/type change detected
    /// against the last-known shape for this source->destination pair.
    #[pyo3(get)]
    pub schema_changes: Vec<String>,
    /// Records skipped because a real idempotency ledger (see
    /// `idempotency_store_path`) already had this exact content marked as
    /// synced to this destination. Always 0 when idempotency checking is
    /// disabled.
    #[pyo3(get)]
    pub rows_skipped_idempotent: u64,
    /// Records quarantined into the dead-letter queue (see `dlq_store_path`)
    /// because the destination rejected them. Always 0 when no DLQ path is
    /// configured; equals `rows_failed` for the adapter-based destinations
    /// (webhook/salesforce/hubspot/marketo) when a DLQ path is set.
    #[pyo3(get)]
    pub rows_dead_lettered: u64,
    /// Records suppressed by the consent re-check (`consent_policy`).
    #[pyo3(get)]
    pub rows_suppressed_consent: u64,
    /// Suppression counts by reason, e.g. `consent:DENY:withdrawn`.
    #[pyo3(get)]
    pub consent_suppressions: std::collections::BTreeMap<String, u64>,
    /// Records dropped because the person was erased (`erasure_policy`).
    #[pyo3(get)]
    pub rows_suppressed_erasure: u64,
    /// Dead-letter rows purged this run because their person was erased.
    #[pyo3(get)]
    pub rows_purged_dlq_erasure: u64,
    /// Records left out because the person's processing is restricted
    /// (`restriction_policy`).
    #[pyo3(get)]
    pub rows_suppressed_restriction: u64,
}

/// Run a real sync: read from `source_type`/`source_config` (JSON string),
/// apply `compliance_rules` (JSON string, optional), write to
/// `destination_type`/`destination_config` (JSON string), and record a real
/// lineage edge. Supported `source_type`: `postgres`, `mysql`, `s3`, `web`
/// (MudFish-backed site crawl; `source_config` takes `seed_url` plus optional
/// `max_depth`, `max_urls`, `same_domain`, `render_js`).
/// Supported `destination_type`: all of those plus `webhook`, `salesforce`,
/// `hubspot`, `marketo`. With `dry_run=True`, records are still read and run
/// through the real compliance engine, but the destination is never
/// actually written to -- see `PySyncResult.dry_run_preview` for what would
/// have been sent. With `schema_store_path` set, the last-seen field shape
/// for this source->destination pair is persisted to a real SQLite file at
/// that path and diffed on every run -- see `PySyncResult.schema_changes`.
/// With `idempotency_store_path` set, a real SQLite ledger at that path
/// records which exact record content was already sent to which
/// destination, so re-running the same sync (e.g. after a crash) skips
/// records already synced instead of re-sending them -- see
/// `PySyncResult.rows_skipped_idempotent`. Only applies to the
/// adapter-based destinations (webhook/salesforce/hubspot/marketo).
/// With `dlq_store_path` set, every record the destination rejects is
/// persisted to a real SQLite dead-letter queue at that path (run id, reason,
/// and exact payload), so a partial batch failure can be inspected and
/// re-driven deliberately instead of re-running the whole sync -- see
/// `PySyncResult.rows_dead_lettered`. Only applies to the adapter-based
/// destinations.
/// With `consent_policy` set (JSON: `{"purpose", "vendor", "column",
/// "current_policy_version", "require_vendor_consent"}`), each record's
/// `consent.v1` record is re-evaluated immediately before export; records
/// not permitted are suppressed (and quarantined in the DLQ when configured)
/// -- see `PySyncResult.rows_suppressed_consent`.
/// With `erasure_policy` set (JSON: `{"registry": <PyDSR erasure.db or JSON
/// export>, "identifiers": {"email": "<field>", ...}, "key_env"}`), records of
/// erased people are dropped before export and never dead-lettered, and DLQ
/// rows for them are purged -- see `PySyncResult.rows_suppressed_erasure`.
/// With `restriction_policy` set (same JSON as `erasure_policy`, plus an
/// optional `"scope"` such as `"direct_marketing"`), people with an active
/// PyDSR restriction or objection are left out of the export and not
/// dead-lettered -- see `PySyncResult.rows_suppressed_restriction`.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (source_type, source_config, destination_type, destination_config, limit=None, compliance_rules=None, dry_run=false, schema_store_path=None, idempotency_store_path=None, dlq_store_path=None, consent_policy=None, erasure_policy=None, restriction_policy=None))]
pub fn run_sync(
    py: Python<'_>,
    source_type: &str,
    source_config: &str,
    destination_type: &str,
    destination_config: &str,
    limit: Option<u64>,
    compliance_rules: Option<&str>,
    dry_run: bool,
    schema_store_path: Option<&str>,
    idempotency_store_path: Option<&str>,
    dlq_store_path: Option<&str>,
    consent_policy: Option<&str>,
    erasure_policy: Option<&str>,
    restriction_policy: Option<&str>,
) -> PyResult<PySyncResult> {
    let restriction = match restriction_policy {
        Some(raw) => Some(
            pyreverseetl_core::erasure::ErasurePolicy::restriction_from_json(&parse_json(raw)?)
                .map_err(pyo3::exceptions::PyValueError::new_err)?,
        ),
        None => None,
    };
    let erasure = match erasure_policy {
        Some(raw) => Some(
            pyreverseetl_core::erasure::ErasurePolicy::from_json(&parse_json(raw)?)
                .map_err(pyo3::exceptions::PyValueError::new_err)?,
        ),
        None => None,
    };
    let consent = match consent_policy {
        Some(raw) => Some(
            pyreverseetl_core::consent::ConsentPolicy::from_json(&parse_json(raw)?)
                .map_err(pyo3::exceptions::PyValueError::new_err)?,
        ),
        None => None,
    };
    let source_cfg_value = parse_json(source_config)?;
    let dest_cfg_value = parse_json(destination_config)?;

    let source = build_source_spec(source_type, &source_cfg_value)?;
    let destination = build_destination_spec(destination_type, &dest_cfg_value)?;
    let rules = build_compliance_rules(compliance_rules)?;

    let options = ExecuteOptions {
        limit,
        compliance_rules: rules,
        dry_run,
        schema_store_path: schema_store_path.map(std::path::PathBuf::from),
        idempotency_store_path: idempotency_store_path.map(std::path::PathBuf::from),
        dlq_store_path: dlq_store_path.map(std::path::PathBuf::from),
        consent,
        erasure,
        restriction,
    };

    let runtime = tokio::runtime::Runtime::new().map_err(py_err)?;
    // Other Python threads go on meanwhile: a slow destination must not stop
    // everything else this process does.
    let result = py
        .detach(|| runtime.block_on(execute_sync(source, destination, options, lineage_store())))
        .map_err(py_err)?;

    Ok(PySyncResult {
        run_id: result.run_id,
        rows_read: result.rows_read,
        rows_written: result.rows_written,
        rows_failed: result.rows_failed,
        compliance_violations: result.compliance_violations,
        started_at: result.started_at.to_rfc3339(),
        completed_at: result.completed_at.to_rfc3339(),
        duration_ms: result.duration_ms,
        schema_changes: result.schema_changes,
        rows_skipped_idempotent: result.rows_skipped_idempotent,
        rows_dead_lettered: result.rows_dead_lettered,
        rows_suppressed_consent: result.rows_suppressed_consent,
        consent_suppressions: result.consent_suppressions,
        rows_suppressed_erasure: result.rows_suppressed_erasure,
        rows_purged_dlq_erasure: result.rows_purged_dlq_erasure,
        rows_suppressed_restriction: result.rows_suppressed_restriction,
        dry_run: result.dry_run,
        dry_run_preview: result.dry_run_preview,
    })
}

/// Sends a destination's dead letters once more. Returns the counts as JSON.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (destination_type, destination_config, dlq_store_path, idempotency_store_path=None, limit=None, erasure_policy=None, restriction_policy=None))]
pub fn replay(
    py: Python<'_>,
    destination_type: &str,
    destination_config: &str,
    dlq_store_path: &str,
    idempotency_store_path: Option<&str>,
    limit: Option<u64>,
    erasure_policy: Option<&str>,
    restriction_policy: Option<&str>,
) -> PyResult<String> {
    use pyreverseetl_core::erasure::ErasurePolicy;
    let erasure = erasure_policy
        .map(|raw| ErasurePolicy::from_json(&parse_json(raw)?).map_err(PyValueError::new_err))
        .transpose()?;
    let restriction = restriction_policy
        .map(|raw| {
            ErasurePolicy::restriction_from_json(&parse_json(raw)?).map_err(PyValueError::new_err)
        })
        .transpose()?;
    let destination = build_destination_spec(destination_type, &parse_json(destination_config)?)?;
    let options = ExecuteOptions {
        limit,
        dlq_store_path: Some(dlq_store_path.into()),
        idempotency_store_path: idempotency_store_path.map(Into::into),
        erasure,
        restriction,
        ..Default::default()
    };
    let runtime = tokio::runtime::Runtime::new().map_err(py_err)?;
    let result = py
        .detach(|| runtime.block_on(replay_dead_letters(destination, options)))
        .map_err(py_err)?;
    serde_json::to_string(&result).map_err(py_err)
}

/// Export the real lineage graph (accumulated across every `run_sync` call in
/// this process) as JSON: nodes are systems connectors have actually touched,
/// edges are real sync runs with real record counts and timestamps.
#[pyfunction]
pub fn lineage_json() -> String {
    lineage_store().to_json().to_string()
}

/// Export the real lineage graph as Graphviz DOT for visualization.
#[pyfunction]
pub fn lineage_dot() -> String {
    lineage_store().to_dot()
}

#[pymodule]
fn _core(_py: Python, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_class::<PyWorkflow>()?;
    m.add_class::<PyDestination>()?;
    m.add_class::<PyActivation>()?;
    m.add_class::<PyEntity>()?;
    m.add_class::<PySyncRun>()?;
    m.add_class::<PySyncResult>()?;
    m.add_function(wrap_pyfunction!(run_sync, m)?)?;
    m.add_function(wrap_pyfunction!(replay, m)?)?;
    m.add_function(wrap_pyfunction!(lineage_json, m)?)?;
    m.add_function(wrap_pyfunction!(lineage_dot, m)?)?;
    Ok(())
}
