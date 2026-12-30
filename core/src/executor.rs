//! The real sync engine.
//!
//! This is what was missing end-to-end: previously `python/pyreverseetl/cli.py`
//! never called into this crate at all -- `execute_activation()` was a
//! standalone in-memory dict simulator that fabricated `rows_synced = limit or
//! 1000` regardless of what (if anything) actually happened. `execute_sync`
//! below is the real thing the Python bindings now call (see
//! `python/src/lib.rs::run_sync`): it reads real records from a real source
//! connector, applies the real compliance engine (PII masking / violation
//! detection), writes them through a real destination connector or adapter,
//! and records a real lineage edge with the actual record count and
//! wall-clock timestamps.

use crate::adapters::{AdapterFactory, AuthMethod as AdapterAuth};
use crate::connectors::{
    ApiConfig, DestinationConnector, MySQLConfig, MySQLConnector, ObjectStorageConfig,
    ObjectStorageDestination, ObjectStorageSource, PostgreSQLConfig, PostgreSQLConnector,
    Record as ConnRecord, SourceConnector, WebConfig, WebSource,
};
use crate::dlq::DeadLetterQueue;
use crate::entity::{Entity, EntityType};
use crate::governance::{
    ComplianceEngine, ComplianceRule, DefaultComplianceEngine, DefaultSchemaEvolution,
    SchemaChange, SchemaChangeType, SchemaEvolution,
};
use crate::idempotency::{self, IdempotencyLedger};
use crate::lineage::{LineageNode, LineageNodeKind, LineageStore};
use chrono::Utc;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Where `execute_sync` reads real records from.
#[derive(Debug, Clone)]
pub enum SourceSpec {
    Api(ApiConfig),
    Postgres(PostgreSQLConfig),
    MySQL(MySQLConfig),
    S3(ObjectStorageConfig),
    Web(WebConfig),
}

/// Where `execute_sync` writes real records to.
#[derive(Debug, Clone)]
pub enum DestinationSpec {
    Postgres(PostgreSQLConfig),
    MySQL(MySQLConfig),
    S3(ObjectStorageConfig),
    Webhook {
        config: HashMap<String, serde_json::Value>,
        auth: AdapterAuth,
    },
    Salesforce {
        config: HashMap<String, serde_json::Value>,
        auth: AdapterAuth,
    },
    HubSpot {
        config: HashMap<String, serde_json::Value>,
        auth: AdapterAuth,
    },
    Marketo {
        config: HashMap<String, serde_json::Value>,
        auth: AdapterAuth,
    },
    SquidCrm {
        config: HashMap<String, serde_json::Value>,
        auth: AdapterAuth,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ExecuteOptions {
    /// Cap on records read from the source. `None` reads everything.
    pub limit: Option<u64>,
    /// Compliance rules (PII masking / removal / truncation / encryption-flagging)
    /// applied to every record before it's written to the destination.
    pub compliance_rules: Vec<ComplianceRule>,
    /// When true, records are read from the real source and run through the
    /// real compliance engine exactly as normal, but `write_to_destination`
    /// is never called -- no HTTP request, database write, or object-storage
    /// put reaches the destination. `ExecutionResult::dry_run_preview` holds
    /// the exact post-compliance payloads that *would* have been sent, so a
    /// caller can audit them before committing to a real run.
    pub dry_run: bool,
    /// When set, enables real schema-drift detection: the last-seen
    /// field-name/type shape for this source->destination pair is persisted
    /// to a SQLite file at this path and diffed against every run's records.
    /// `None` disables schema-drift checking (matches prior behavior, and
    /// avoids creating a file a caller didn't ask for).
    pub schema_store_path: Option<PathBuf>,
    /// When set, enables real record-level idempotency: a SQLite ledger at
    /// this path records which exact record content was already
    /// successfully sent to which destination, so a re-run (e.g. after a
    /// mid-batch crash) skips records that are already synced instead of
    /// re-sending them, and still sends a record whose content genuinely
    /// changed even if its id was seen before. Only applies to the
    /// adapter-based destinations (webhook/Salesforce/HubSpot/Marketo) --
    /// `None` disables idempotency checking (matches prior behavior).
    pub idempotency_store_path: Option<PathBuf>,
    /// When set, enables a real dead-letter queue (quarantine): every record
    /// the destination rejected is persisted to a SQLite file at this path
    /// with its run id, reason, and exact payload, so a partial batch failure
    /// can be inspected and re-driven deliberately instead of re-running the
    /// whole sync. Only applies to the adapter-based destinations
    /// (webhook/Salesforce/HubSpot/Marketo), where per-record success/failure
    /// is observable. `None` disables quarantine (matches prior behavior).
    pub dlq_store_path: Option<PathBuf>,
    /// When set, every record's `consent.v1` record (from the policy's
    /// source column) is re-evaluated immediately before export; records
    /// that are not permitted are suppressed, never sent, and quarantined in
    /// the DLQ (when configured) with a `consent:...` reason. The consent
    /// column is never sent to the destination. Runs on every execution, so a
    /// replay re-checks consent. `None` disables the check.
    pub consent: Option<crate::consent::ConsentPolicy>,
    /// When set, records whose identifiers match a PyDSR erasure tombstone
    /// are dropped before anything else happens, and are never written to
    /// the DLQ. Rows already in the DLQ for erased people are purged.
    /// `None` disables the check.
    pub erasure: Option<crate::erasure::ErasurePolicy>,
    /// When set, records of people with an active PyDSR restriction
    /// (Art. 18) or objection (Art. 21) covering this export are left out.
    /// Unlike erasure, their dead-letter rows are kept. `None` disables it.
    pub restriction: Option<crate::erasure::ErasurePolicy>,
}

/// The real result of a sync: actual counts, actual timestamps -- never
/// fabricated. `compliance_violations` lists any rule violations found *after*
/// `apply_rules` ran (e.g. an `Encrypt` rule, which this engine doesn't
/// implement, so it is honestly reported as unresolved rather than silently
/// treated as compliant).
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionResult {
    pub run_id: String,
    pub rows_read: u64,
    pub rows_written: u64,
    pub rows_failed: u64,
    /// Set (from `ExecuteOptions::dry_run`) whenever this run skipped the
    /// real destination write. `rows_written`/`rows_failed` are always 0 for
    /// a dry run -- nothing was actually attempted -- so this flag is how a
    /// caller tells "0 written because dry run" apart from "0 written
    /// because everything failed".
    pub dry_run: bool,
    /// Only populated when `dry_run` is true: the exact post-compliance
    /// payload for every record that *would* have been sent to the
    /// destination, as compact JSON. Empty otherwise.
    pub dry_run_preview: Vec<String>,
    /// Records skipped because a real `IdempotencyLedger` (see
    /// `ExecuteOptions::idempotency_store_path`) already had this exact
    /// content marked as synced to this destination. Always 0 when
    /// idempotency checking is disabled.
    pub rows_skipped_idempotent: u64,
    /// Records quarantined into the dead-letter queue (see
    /// `ExecuteOptions::dlq_store_path`) because the destination rejected
    /// them. Always 0 when no DLQ path is configured. Equals `rows_failed`
    /// for the adapter-based destinations when a DLQ path is set (every
    /// observed failure is persisted); stays 0 for batch connectors, which
    /// report only an aggregate count and cannot identify individual rows.
    pub rows_dead_lettered: u64,
    /// Only populated when `ExecuteOptions::schema_store_path` is set: a
    /// human-readable description of every field-name/type change detected
    /// against the last-known shape for this source->destination pair.
    /// Empty when no store is configured, or when the shape hasn't changed.
    pub schema_changes: Vec<String>,
    /// Records suppressed by the consent re-check (see
    /// `ExecuteOptions::consent`). Always 0 when no policy is set.
    pub rows_suppressed_consent: u64,
    /// Suppression counts by reason, e.g. `consent:DENY:withdrawn`.
    pub consent_suppressions: std::collections::BTreeMap<String, u64>,
    /// Records dropped because the person was erased (see
    /// `ExecuteOptions::erasure`). Never dead-lettered.
    pub rows_suppressed_erasure: u64,
    /// Dead-letter rows purged this run because their person was erased.
    pub rows_purged_dlq_erasure: u64,
    /// Records left out because the person's processing is restricted
    /// (see `ExecuteOptions::restriction`). Never dead-lettered.
    pub rows_suppressed_restriction: u64,
    pub compliance_violations: Vec<String>,
    pub started_at: chrono::DateTime<Utc>,
    pub completed_at: chrono::DateTime<Utc>,
    pub duration_ms: i64,
}

/// Run one real sync: source read -> compliance -> destination write -> lineage.
pub async fn execute_sync(
    source: SourceSpec,
    destination: DestinationSpec,
    options: ExecuteOptions,
    lineage: &LineageStore,
) -> crate::Result<ExecutionResult> {
    if let SourceSpec::Api(config) = &source {
        return sync_feed(config, destination, options, lineage).await;
    }
    let (records, source_node) = read_from_source(&source, options.limit).await?;
    execute_with_records(records, source_node, destination, options, lineage).await
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReplayResult {
    pub tried: u64,
    pub delivered: u64,
    /// Arrived earlier after all, so not sent again.
    pub had_arrived: u64,
    /// Refused again, and still in the queue.
    pub failed: u64,
    /// Not sent: the person was erased (their rows are gone) or is restricted.
    pub held_back: u64,
}

/// Sends what a destination refused once more, oldest first. What arrives
/// leaves the queue. Rows are kept as they were to be sent, so compliance
/// rules are not applied twice; erasure and restriction are checked again.
pub async fn replay_dead_letters(
    destination: DestinationSpec,
    options: ExecuteOptions,
) -> crate::Result<ReplayResult> {
    let path = options
        .dlq_store_path
        .as_deref()
        .ok_or_else(|| crate::Error::ConfigError("replay needs a dead-letter queue".into()))?;
    let dlq = DeadLetterQueue::open(path)?;
    let mut result = ReplayResult::default();
    if let Some(policy) = &options.erasure {
        result.held_back += dlq.purge_matching(|payload| {
            serde_json::from_str::<serde_json::Value>(payload).is_ok_and(|v| policy.is_erased(&v))
        })?;
    }
    let key = destination_schema_key(&destination);
    for (id, letter) in dlq.to_replay(&key, options.limit.unwrap_or(10_000))? {
        let record = ConnRecord {
            id: letter.record_id,
            data: serde_json::from_str(&letter.payload)?,
            metadata: crate::connectors::RecordMetadata {
                source: "replay".to_string(),
                source_timestamp: None,
                received_at: Utc::now().to_rfc3339(),
                operation: crate::connectors::RecordOperation::Upsert,
            },
        };
        let mut one = vec![record];
        if let Some(policy) = &options.restriction {
            one = policy.gate(one).0;
        }
        if one.is_empty() {
            result.held_back += 1;
            continue;
        }
        result.tried += 1;
        let (written, _, skipped, failed, _) = write_to_destination(
            &destination,
            &one,
            options.idempotency_store_path.as_deref(),
        )
        .await?;
        if let Some((_, reason)) = failed.first() {
            dlq.refused_again(id, reason)?;
            result.failed += 1;
        } else if written + skipped > 0 {
            dlq.remove(id)?;
            result.delivered += written;
            result.had_arrived += skipped;
        } else {
            result.failed += 1;
        }
    }
    Ok(result)
}

/// Reads a feed from where the last run stopped. The place is kept beside the
/// record of what was sent, and moves on only when every row arrived or is in
/// the dead-letter queue, so an outage loses nothing.
async fn sync_feed(
    config: &ApiConfig,
    destination: DestinationSpec,
    options: ExecuteOptions,
    lineage: &LineageStore,
) -> crate::Result<ExecutionResult> {
    let (source_key, destination_key) = (config.name(), destination_schema_key(&destination));
    let store = options.idempotency_store_path.clone();
    let after = match &store {
        Some(path) => IdempotencyLedger::open(path)?.cursor(&source_key, &destination_key)?,
        None => None,
    };
    let (records, cursor) = crate::connectors::api::read_feed(config, after, options.limit).await?;
    let node = LineageNode::new(
        format!("api:{source_key}"),
        LineageNodeKind::Source,
        "api",
        source_key.clone(),
    );
    let dry_run = options.dry_run;
    let result = execute_with_records(records, node, destination, options, lineage).await?;
    let nothing_lost = result.rows_failed <= result.rows_dead_lettered;
    if let (Some(path), Some(cursor), true, false) = (&store, &cursor, nothing_lost, dry_run) {
        IdempotencyLedger::open(path)?.set_cursor(&source_key, &destination_key, cursor)?;
    }
    Ok(result)
}

async fn execute_with_records(
    records: Vec<ConnRecord>,
    source_node: LineageNode,
    destination: DestinationSpec,
    options: ExecuteOptions,
    lineage: &LineageStore,
) -> crate::Result<ExecutionResult> {
    let run_id = uuid::Uuid::new_v4().to_string();
    let started_at = Utc::now();
    let rows_read = records.len() as u64;

    // Erasure first: an erased person is dropped outright -- not consent
    // checked, not previewed, not quarantined -- and any old quarantine rows
    // for them are purged.
    let (records, rows_suppressed_erasure) = match &options.erasure {
        Some(policy) => policy.gate(records),
        None => (records, 0),
    };
    // Restriction next: left out of this export, never quarantined.
    let (records, rows_suppressed_restriction) = match &options.restriction {
        Some(policy) => policy.gate(records),
        None => (records, 0),
    };
    let mut rows_purged_dlq_erasure = 0;
    if let (Some(policy), Some(dlq_path), false) =
        (&options.erasure, &options.dlq_store_path, options.dry_run)
    {
        let dlq = DeadLetterQueue::open(dlq_path)?;
        rows_purged_dlq_erasure = dlq.purge_matching(|payload| {
            serde_json::from_str::<serde_json::Value>(payload)
                .map(|v| policy.is_erased(&v))
                .unwrap_or(false)
        })?;
    }

    // Then consent: a record that may not be exported never reaches the
    // compliance engine, the dry-run preview, or the destination.
    let (records, consent_suppressed) = match &options.consent {
        Some(policy) => {
            let outcome = crate::consent::gate(records, policy, started_at);
            (
                outcome.permitted,
                Some((outcome.suppressed, outcome.by_reason)),
            )
        }
        None => (records, None),
    };
    let rows_suppressed_consent = consent_suppressed
        .as_ref()
        .map(|(s, _)| s.len() as u64)
        .unwrap_or(0);
    if !options.dry_run {
        if let (Some(dlq_path), Some((suppressed, _))) =
            (&options.dlq_store_path, &consent_suppressed)
        {
            if !suppressed.is_empty() {
                let dlq = DeadLetterQueue::open(dlq_path)?;
                let destination_key = destination_schema_key(&destination);
                for (record, reason) in suppressed {
                    dlq.record(
                        &run_id,
                        &destination_key,
                        &record.id,
                        reason,
                        &record.data.to_string(),
                    )?;
                }
            }
        }
    }
    let consent_suppressions = consent_suppressed.map(|(_, by)| by).unwrap_or_default();

    let compliance_engine = DefaultComplianceEngine::new(options.compliance_rules.clone());
    let mut compliant_records = Vec::with_capacity(records.len());
    let mut compliance_violations = Vec::new();
    for record in &records {
        let mut entity = record_to_entity(record);
        compliance_engine.apply_rules(&mut entity).await?;
        let check = compliance_engine.check_compliance(&entity).await?;
        if !check.compliant {
            compliance_violations.extend(check.violations);
        }
        compliant_records.push(entity_to_record(record, &entity));
    }

    // Real schema-drift detection: compares the shape actually being sent
    // this run (post-compliance, so masked/removed fields don't produce
    // spurious "Removed" noise) against the last-known shape for this
    // source->destination pair. Runs before the write (and even in dry-run)
    // so drift surfaces as an explicit finding, not just per-record HTTP
    // errors after the fact.
    //
    // Skipped entirely when this run read zero records (e.g. an incremental
    // query with nothing new): `batch_shape_entity` of an empty record set
    // infers an empty shape, and diffing "empty" against a real previously-
    // stored shape would report *every* known field as `Removed` -- a false
    // schema-drift alarm caused by there simply being no data this run, not
    // by an actual upstream schema change. Skipping also leaves the stored
    // shape untouched, so the next non-empty run still diffs against the
    // real last-known shape.
    let schema_changes = if let Some(store_path) = &options.schema_store_path {
        if compliant_records.is_empty() {
            Vec::new()
        } else {
            let schema_key = format!(
                "{}->{}",
                source_node.id,
                destination_schema_key(&destination)
            );
            let evolution = DefaultSchemaEvolution::with_sqlite_store(
                "auto".to_string(),
                schema_key,
                store_path,
            )?;
            let shape_entity = batch_shape_entity(&compliant_records);
            evolution
                .detect_changes(&shape_entity)
                .await?
                .iter()
                .map(describe_schema_change)
                .collect()
        }
    } else {
        Vec::new()
    };

    let (
        rows_written,
        rows_failed,
        rows_skipped_idempotent,
        rows_dead_lettered,
        dry_run_preview,
        destination_node,
    ) = if options.dry_run {
        let preview = compliant_records
            .iter()
            .map(|r| r.data.to_string())
            .collect();
        (0, 0, 0, 0, preview, None)
    } else {
        let (written, failed_count, skipped, failed, node) = write_to_destination(
            &destination,
            &compliant_records,
            options.idempotency_store_path.as_deref(),
        )
        .await?;

        // Quarantine real per-record failures for deliberate re-drive.
        // Only records whose individual rejection was observed are
        // persisted (the adapter path); batch connectors report an
        // aggregate failure count but not which rows, so they don't
        // contribute here.
        let mut dead_lettered = 0u64;
        if let Some(dlq_path) = &options.dlq_store_path {
            if !failed.is_empty() {
                let dlq = DeadLetterQueue::open(dlq_path)?;
                let destination_key = destination_schema_key(&destination);
                for (record, reason) in &failed {
                    dlq.record(
                        &run_id,
                        &destination_key,
                        &record.id,
                        reason,
                        &record.data.to_string(),
                    )?;
                    dead_lettered += 1;
                }
            }
        }

        (
            written,
            failed_count,
            skipped,
            dead_lettered,
            Vec::new(),
            Some(node),
        )
    };

    let completed_at = Utc::now();
    if let Some(destination_node) = destination_node {
        lineage.record_sync(
            &run_id,
            source_node,
            destination_node,
            rows_written,
            started_at,
            completed_at,
        );
    }

    Ok(ExecutionResult {
        run_id,
        rows_read,
        rows_suppressed_consent,
        consent_suppressions,
        rows_suppressed_erasure,
        rows_purged_dlq_erasure,
        rows_suppressed_restriction,
        rows_written,
        rows_failed,
        dry_run: options.dry_run,
        dry_run_preview,
        rows_skipped_idempotent,
        rows_dead_lettered,
        schema_changes,
        compliance_violations,
        started_at,
        completed_at,
        duration_ms: (completed_at - started_at).num_milliseconds(),
    })
}

/// A stable identifier for a destination target, used to scope the
/// persisted schema shape so two different destinations tracked against the
/// same store file never collide. Built from config only (no live call),
/// mirroring the id-construction already done per-arm in `write_to_destination`.
fn destination_schema_key(destination: &DestinationSpec) -> String {
    match destination {
        DestinationSpec::Postgres(cfg) => {
            format!("postgres:{}:{}/{}", cfg.host, cfg.database, cfg.table)
        }
        DestinationSpec::MySQL(cfg) => format!("mysql:{}:{}/{}", cfg.host, cfg.database, cfg.table),
        DestinationSpec::S3(cfg) => format!("s3:{}/{}", cfg.bucket, cfg.path),
        DestinationSpec::Webhook { config, .. } => format!(
            "webhook:{}",
            config
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
        ),
        DestinationSpec::Salesforce { config, .. } => format!(
            "salesforce:{}:{}",
            config
                .get("instance_url")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            config
                .get("object")
                .and_then(|v| v.as_str())
                .unwrap_or("Contact")
        ),
        DestinationSpec::HubSpot { config, .. } => format!(
            "hubspot:{}",
            config
                .get("object")
                .and_then(|v| v.as_str())
                .unwrap_or("contacts")
        ),
        DestinationSpec::Marketo { config, .. } => format!(
            "marketo:{}",
            config
                .get("api_host")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
        ),
        DestinationSpec::SquidCrm { config, .. } => format!(
            "squid:{}:{}",
            config
                .get("base_url")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            config
                .get("object")
                .and_then(|v| v.as_str())
                .unwrap_or("people")
        ),
    }
}

/// Merges every record's fields into one synthetic entity (each field takes
/// the value from the first record that defines it) so schema-drift
/// detection sees the shape of the whole batch, not just one record --
/// otherwise an optional field absent from record 1 but present on record 2
/// would spuriously look like a removal.
fn batch_shape_entity(records: &[ConnRecord]) -> Entity {
    let mut merged = serde_json::Map::new();
    for record in records {
        if let Some(obj) = record.data.as_object() {
            for (key, value) in obj {
                merged.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    let mut entity = Entity::new(EntityType::Custom("batch_shape".to_string()), "id", "batch");
    entity.attributes = serde_json::Value::Object(merged);
    entity
}

fn describe_schema_change(change: &SchemaChange) -> String {
    match change.change_type {
        SchemaChangeType::Added => format!(
            "Field '{}' added (type: {})",
            change.field_name,
            change.new_type.as_deref().unwrap_or("unknown")
        ),
        SchemaChangeType::Removed => format!(
            "Field '{}' removed (was: {})",
            change.field_name,
            change.old_type.as_deref().unwrap_or("unknown")
        ),
        SchemaChangeType::TypeChanged => format!(
            "Field '{}' changed type: {} -> {}",
            change.field_name,
            change.old_type.as_deref().unwrap_or("unknown"),
            change.new_type.as_deref().unwrap_or("unknown")
        ),
        SchemaChangeType::Renamed => format!("Field '{}' renamed", change.field_name),
    }
}

fn record_to_entity(record: &ConnRecord) -> Entity {
    let mut entity = Entity::new(
        EntityType::Custom("record".to_string()),
        "id",
        record.id.clone(),
    );
    entity.attributes = record.data.clone();
    entity
}

fn entity_to_record(original: &ConnRecord, entity: &Entity) -> ConnRecord {
    let mut rec = original.clone();
    rec.data = entity.attributes.clone();
    rec
}

async fn read_from_source(
    source: &SourceSpec,
    limit: Option<u64>,
) -> crate::Result<(Vec<ConnRecord>, LineageNode)> {
    match source {
        SourceSpec::Postgres(cfg) => {
            let connector = PostgreSQLConnector::new(cfg.clone());
            let records = match limit {
                Some(l) => SourceConnector::read_batch(&connector, 0, l).await?,
                None => SourceConnector::read_all(&connector).await?,
            };
            let node = LineageNode::new(
                format!("postgres:{}:{}/{}", cfg.host, cfg.database, cfg.table),
                LineageNodeKind::Source,
                "postgres",
                format!("{}.{}", cfg.database, cfg.table),
            );
            Ok((records, node))
        }
        SourceSpec::MySQL(cfg) => {
            let connector = MySQLConnector::new(cfg.clone());
            let records = match limit {
                Some(l) => SourceConnector::read_batch(&connector, 0, l).await?,
                None => SourceConnector::read_all(&connector).await?,
            };
            let node = LineageNode::new(
                format!("mysql:{}:{}/{}", cfg.host, cfg.database, cfg.table),
                LineageNodeKind::Source,
                "mysql",
                format!("{}.{}", cfg.database, cfg.table),
            );
            Ok((records, node))
        }
        SourceSpec::S3(cfg) => {
            let connector = ObjectStorageSource {
                config: cfg.clone(),
            };
            let records = match limit {
                Some(l) => SourceConnector::read_batch(&connector, 0, l).await?,
                None => SourceConnector::read_all(&connector).await?,
            };
            let node = LineageNode::new(
                format!("s3:{}/{}", cfg.bucket, cfg.path),
                LineageNodeKind::Source,
                "s3",
                format!("s3://{}/{}", cfg.bucket, cfg.path),
            );
            Ok((records, node))
        }
        SourceSpec::Api(cfg) => {
            let (records, _) = crate::connectors::api::read_feed(cfg, None, limit).await?;
            let node = LineageNode::new(
                format!("api:{}", cfg.name()),
                LineageNodeKind::Source,
                "api",
                cfg.name(),
            );
            Ok((records, node))
        }
        SourceSpec::Web(cfg) => {
            let connector = WebSource::new(cfg.clone());
            let records = match limit {
                Some(l) => SourceConnector::read_batch(&connector, 0, l).await?,
                None => SourceConnector::read_all(&connector).await?,
            };
            let node = LineageNode::new(
                format!("web:{}", cfg.seed_url),
                LineageNodeKind::Source,
                "web",
                cfg.seed_url.clone(),
            );
            Ok((records, node))
        }
    }
}

async fn write_to_destination(
    destination: &DestinationSpec,
    records: &[ConnRecord],
    idempotency_store_path: Option<&Path>,
) -> crate::Result<(u64, u64, u64, Vec<(ConnRecord, String)>, LineageNode)> {
    match destination {
        DestinationSpec::Postgres(cfg) => {
            let connector = PostgreSQLConnector::new(cfg.clone());
            let written = DestinationConnector::write_batch(&connector, records).await? as u64;
            let node = LineageNode::new(
                format!("postgres:{}:{}/{}", cfg.host, cfg.database, cfg.table),
                LineageNodeKind::Destination,
                "postgres",
                format!("{}.{}", cfg.database, cfg.table),
            );
            Ok((
                written,
                (records.len() as u64).saturating_sub(written),
                0,
                Vec::new(),
                node,
            ))
        }
        DestinationSpec::MySQL(cfg) => {
            let connector = MySQLConnector::new(cfg.clone());
            let written = DestinationConnector::write_batch(&connector, records).await? as u64;
            let node = LineageNode::new(
                format!("mysql:{}:{}/{}", cfg.host, cfg.database, cfg.table),
                LineageNodeKind::Destination,
                "mysql",
                format!("{}.{}", cfg.database, cfg.table),
            );
            Ok((
                written,
                (records.len() as u64).saturating_sub(written),
                0,
                Vec::new(),
                node,
            ))
        }
        DestinationSpec::S3(cfg) => {
            let connector = ObjectStorageDestination {
                config: cfg.clone(),
            };
            let written = DestinationConnector::write_batch(&connector, records).await? as u64;
            let node = LineageNode::new(
                format!("s3:{}/{}", cfg.bucket, cfg.path),
                LineageNodeKind::Destination,
                "s3",
                format!("s3://{}/{}", cfg.bucket, cfg.path),
            );
            Ok((
                written,
                (records.len() as u64).saturating_sub(written),
                0,
                Vec::new(),
                node,
            ))
        }
        DestinationSpec::Webhook { config, auth } => {
            let (written, skipped, failed) = write_via_adapter(
                "webhook",
                config.clone(),
                auth.clone(),
                records.to_vec(),
                idempotency_store_path.map(Path::to_path_buf),
                destination_schema_key(destination),
            )
            .await?;
            let node = LineageNode::new(
                format!(
                    "webhook:{}",
                    config
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                ),
                LineageNodeKind::Destination,
                "webhook",
                config
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("webhook")
                    .to_string(),
            );
            Ok((written, failed.len() as u64, skipped, failed, node))
        }
        DestinationSpec::Salesforce { config, auth } => {
            let (written, skipped, failed) = write_via_adapter(
                "salesforce",
                config.clone(),
                auth.clone(),
                records.to_vec(),
                idempotency_store_path.map(Path::to_path_buf),
                destination_schema_key(destination),
            )
            .await?;
            let object = config
                .get("object")
                .and_then(|v| v.as_str())
                .unwrap_or("Contact");
            let node = LineageNode::new(
                format!(
                    "salesforce:{}:{}",
                    config
                        .get("instance_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown"),
                    object
                ),
                LineageNodeKind::Destination,
                "salesforce",
                object.to_string(),
            );
            Ok((written, failed.len() as u64, skipped, failed, node))
        }
        DestinationSpec::HubSpot { config, auth } => {
            let (written, skipped, failed) = write_via_adapter(
                "hubspot",
                config.clone(),
                auth.clone(),
                records.to_vec(),
                idempotency_store_path.map(Path::to_path_buf),
                destination_schema_key(destination),
            )
            .await?;
            let object = config
                .get("object")
                .and_then(|v| v.as_str())
                .unwrap_or("contacts");
            let node = LineageNode::new(
                format!("hubspot:{object}"),
                LineageNodeKind::Destination,
                "hubspot",
                object.to_string(),
            );
            Ok((written, failed.len() as u64, skipped, failed, node))
        }
        DestinationSpec::Marketo { config, auth } => {
            let (written, skipped, failed) = write_via_adapter(
                "marketo",
                config.clone(),
                auth.clone(),
                records.to_vec(),
                idempotency_store_path.map(Path::to_path_buf),
                destination_schema_key(destination),
            )
            .await?;
            let node = LineageNode::new(
                format!(
                    "marketo:{}",
                    config
                        .get("api_host")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                ),
                LineageNodeKind::Destination,
                "marketo",
                "leads".to_string(),
            );
            Ok((written, failed.len() as u64, skipped, failed, node))
        }
        DestinationSpec::SquidCrm { config, auth } => {
            let (written, skipped, failed) = write_via_adapter(
                "squid-crm",
                config.clone(),
                auth.clone(),
                records.to_vec(),
                idempotency_store_path.map(Path::to_path_buf),
                destination_schema_key(destination),
            )
            .await?;
            let object = config
                .get("object")
                .and_then(|v| v.as_str())
                .unwrap_or("people");
            let node = LineageNode::new(
                format!(
                    "squid:{}:{object}",
                    config
                        .get("base_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                ),
                LineageNodeKind::Destination,
                "squid-crm",
                object.to_string(),
            );
            Ok((written, failed.len() as u64, skipped, failed, node))
        }
    }
}

/// Bridge into the synchronous `DestinationAdapter` trait (webhook/Salesforce/
/// HubSpot/Marketo use `reqwest::blocking`) from this async executor via
/// `spawn_blocking`, so a blocking HTTP call never stalls the Tokio runtime's
/// worker threads. When `idempotency_store_path` is set, each record is
/// checked against (and, on success, recorded into) a real
/// `IdempotencyLedger` before being sent -- a record whose exact content was
/// already successfully synced to `destination_key` is skipped rather than
/// re-sent, which is what makes a re-run after a mid-batch crash safe (and
/// gives every adapter, including the webhook adapter which has no upsert
/// semantics of its own, real duplicate protection).
async fn write_via_adapter(
    adapter_type: &'static str,
    config: HashMap<String, serde_json::Value>,
    auth: AdapterAuth,
    records: Vec<ConnRecord>,
    idempotency_store_path: Option<PathBuf>,
    destination_key: String,
) -> crate::Result<(u64, u64, Vec<(ConnRecord, String)>)> {
    tokio::task::spawn_blocking(
        move || -> crate::Result<(u64, u64, Vec<(ConnRecord, String)>)> {
            let adapter = AdapterFactory::create_adapter(adapter_type, &config, &auth)?;
            let ledger = idempotency_store_path
                .as_deref()
                .map(IdempotencyLedger::open)
                .transpose()?;

            let mut written = 0u64;
            let mut skipped = 0u64;
            // Records the destination rejected, with the reason, captured so a
            // caller can quarantine them (DLQ) rather than only seeing a count.
            let mut failed: Vec<(ConnRecord, String)> = Vec::new();
            for record in &records {
                if let Some(ledger) = &ledger {
                    let hash = idempotency::content_hash(&record.data);
                    if ledger.already_sent(&destination_key, &record.id, &record.data)? {
                        skipped += 1;
                        continue;
                    }
                    let entity = record_to_entity(record);
                    match adapter.upsert(&entity, &[]) {
                        Ok(result) if result.success => {
                            ledger.mark_synced(&destination_key, &record.id, &hash)?;
                            written += 1;
                        }
                        Ok(result) => {
                            let reason = result
                                .error_message
                                .unwrap_or_else(|| "destination rejected record".to_string());
                            failed.push((record.clone(), reason));
                        }
                        Err(e) => failed.push((record.clone(), e.to_string())),
                    }
                } else {
                    let entity = record_to_entity(record);
                    match adapter.upsert(&entity, &[]) {
                        Ok(result) if result.success => written += 1,
                        Ok(result) => {
                            let reason = result
                                .error_message
                                .unwrap_or_else(|| "destination rejected record".to_string());
                            failed.push((record.clone(), reason));
                        }
                        Err(e) => failed.push((record.clone(), e.to_string())),
                    }
                }
            }
            Ok((written, skipped, failed))
        },
    )
    .await
    .map_err(|e| crate::Error::Internal(format!("destination adapter task panicked: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governance::{RuleAction, RuleType};
    use crate::testing::MockHttpServer;
    use serde_json::json;

    fn source_node() -> LineageNode {
        LineageNode::new(
            "test:source",
            LineageNodeKind::Source,
            "test",
            "test source",
        )
    }

    fn sample_records() -> Vec<ConnRecord> {
        vec![
            ConnRecord {
                id: "1".to_string(),
                data: json!({"id": 1, "email": "alice@example.com", "name": "Alice"}),
                metadata: crate::connectors::RecordMetadata {
                    source: "test".to_string(),
                    source_timestamp: None,
                    received_at: chrono::Utc::now().to_rfc3339(),
                    operation: crate::connectors::RecordOperation::Insert,
                },
            },
            ConnRecord {
                id: "2".to_string(),
                data: json!({"id": 2, "email": "bob@example.com", "name": "Bob"}),
                metadata: crate::connectors::RecordMetadata {
                    source: "test".to_string(),
                    source_timestamp: None,
                    received_at: chrono::Utc::now().to_rfc3339(),
                    operation: crate::connectors::RecordOperation::Insert,
                },
            },
        ]
    }

    #[tokio::test]
    async fn a_replay_sends_what_was_refused_and_forgets_what_arrived() {
        let webhook = MockHttpServer::start_sequence(vec![
            (200, "{}".into()),
            (400, "{}".into()),
            (200, "{}".into()),
        ]);
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(webhook.base_url.clone()));
        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::None,
        };
        let key = destination_schema_key(&destination);
        let path = std::env::temp_dir().join(format!("replay-{}.db", uuid::Uuid::new_v4()));
        let dlq = DeadLetterQueue::open(&path).unwrap();
        for (id, reason) in [
            ("a", "HTTP 503"),
            ("b", "HTTP 503"),
            ("c", "consent:DENY:withdrawn"),
        ] {
            dlq.record("run", &key, id, reason, &json!({"id": id}).to_string())
                .unwrap();
        }
        dlq.record("run", "webhook:elsewhere", "d", "HTTP 503", "{}")
            .unwrap();
        let again = || {
            let options = ExecuteOptions {
                dlq_store_path: Some(path.clone()),
                ..Default::default()
            };
            replay_dead_letters(destination.clone(), options)
        };
        let first = again().await.unwrap();
        assert_eq!((first.tried, first.delivered, first.failed), (2, 1, 1));
        let second = again().await.unwrap();
        assert_eq!((second.tried, second.delivered, second.failed), (1, 1, 0));
        assert_eq!(again().await.unwrap(), ReplayResult::default());
        assert_eq!(dlq.count().unwrap(), 2, "consent and other destinations");
        let bodies: Vec<String> = webhook.requests().into_iter().map(|r| r.body).collect();
        assert_eq!(bodies.len(), 3);
        assert!(!bodies.iter().any(|b| b.contains("\"c\"")), "{bodies:?}");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_feed_goes_on_where_it_stopped_and_an_outage_loses_nothing() {
        let page = |id: &str, cursor: &str| {
            (
                200,
                json!({"items": [{"id": id}], "cursor": cursor, "more": false}).to_string(),
            )
        };
        let feed =
            MockHttpServer::start_sequence(vec![page("a", "1"), page("b", "2"), page("b", "2")]);
        let webhook = MockHttpServer::start_sequence(vec![
            (200, "{}".into()),
            (400, "{}".into()),
            (200, "{}".into()),
        ]);
        let store = std::env::temp_dir().join(format!("feed-{}.db", uuid::Uuid::new_v4()));
        let mut written = Vec::new();
        for _ in 0..3 {
            let mut config = HashMap::new();
            config.insert("url".to_string(), json!(webhook.base_url.clone()));
            let result = execute_sync(
                SourceSpec::Api(ApiConfig::new(&feed.base_url, None).unwrap()),
                DestinationSpec::Webhook {
                    config,
                    auth: AdapterAuth::None,
                },
                ExecuteOptions {
                    idempotency_store_path: Some(store.clone()),
                    ..Default::default()
                },
                &LineageStore::new(),
            )
            .await
            .unwrap();
            written.push((result.rows_written, result.rows_failed));
        }
        assert_eq!(written, [(1, 0), (0, 1), (1, 0)]);
        let paths: Vec<String> = feed.requests().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            ["/?limit=500", "/?limit=500&after=1", "/?limit=500&after=1"]
        );
        let ledger = IdempotencyLedger::open(&store).unwrap();
        let config = ApiConfig::new(&feed.base_url, None).unwrap();
        let key = format!("webhook:{}", webhook.base_url);
        assert_eq!(
            ledger.cursor(&config.name(), &key).unwrap().as_deref(),
            Some("2")
        );
        let _ = std::fs::remove_file(store);
    }

    #[tokio::test]
    async fn execute_with_records_writes_real_http_requests_and_records_real_lineage() {
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));

        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let result = execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions::default(),
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(result.rows_read, 2);
        assert_eq!(result.rows_written, 2);
        assert_eq!(result.rows_failed, 0);
        assert_eq!(server.requests().len(), 2, "one real HTTP call per record");

        // Real lineage: one edge for this run, with the real record count.
        let edges = lineage.edges_for_run(&result.run_id);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].record_count, 2);
        assert!(edges[0].completed_at >= edges[0].started_at);
    }

    #[tokio::test]
    async fn execute_with_records_masks_pii_before_it_ever_leaves_the_process() {
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));

        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let masking_rule = ComplianceRule::new(
            "email_masking".to_string(),
            RuleType::PiiMasking,
            vec!["email".to_string()],
            RuleAction::Mask("****".to_string()),
        );

        execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![masking_rule],
                dry_run: false,
                schema_store_path: None,
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        for req in server.requests() {
            let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(
                body["email"],
                json!("****"),
                "raw PII must never reach the destination"
            );
        }
    }

    #[tokio::test]
    async fn execute_with_records_honestly_reports_unimplemented_encryption_as_a_violation() {
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let encrypt_rule = ComplianceRule::new(
            "email_encryption".to_string(),
            RuleType::Compliance,
            vec!["email".to_string()],
            RuleAction::Encrypt,
        );

        let result = execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![encrypt_rule],
                dry_run: false,
                schema_store_path: None,
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert!(
            !result.compliance_violations.is_empty(),
            "an Encrypt rule with no real encryption implementation must be reported, not silently passed"
        );
    }

    #[tokio::test]
    async fn dry_run_never_calls_the_destination_and_previews_the_real_payload() {
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));

        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let result = execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: true,
                schema_store_path: None,
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert!(result.dry_run);
        assert_eq!(result.rows_read, 2);
        assert_eq!(
            result.rows_written, 0,
            "dry run must never report a real write"
        );
        assert_eq!(result.rows_failed, 0);
        assert_eq!(
            server.requests().len(),
            0,
            "dry run must make zero real requests to the destination"
        );

        assert_eq!(result.dry_run_preview.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&result.dry_run_preview[0]).unwrap();
        assert_eq!(first["email"], json!("alice@example.com"));

        // No real sync happened, so no lineage edge should be fabricated for it.
        assert!(lineage.edges_for_run(&result.run_id).is_empty());
    }

    #[tokio::test]
    async fn dry_run_preview_reflects_compliance_masking() {
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let masking_rule = ComplianceRule::new(
            "email_masking".to_string(),
            RuleType::PiiMasking,
            vec!["email".to_string()],
            RuleAction::Mask("****".to_string()),
        );

        let result = execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![masking_rule],
                dry_run: true,
                schema_store_path: None,
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(server.requests().len(), 0);
        for preview in &result.dry_run_preview {
            let body: serde_json::Value = serde_json::from_str(preview).unwrap();
            assert_eq!(
                body["email"],
                json!("****"),
                "the preview should show what would actually be sent, including masking"
            );
        }
    }

    #[tokio::test]
    async fn schema_drift_is_detected_and_persisted_across_separate_runs() {
        let dir = std::env::temp_dir().join(format!("pyreverseetl_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("schema.db");

        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = || DestinationSpec::Webhook {
            config: config.clone(),
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        // First run: nothing recorded yet for this source->destination pair,
        // so this is a first observation -- no drift reported.
        let first = execute_with_records(
            sample_records(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: Some(store_path.clone()),
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();
        assert!(first.schema_changes.is_empty());

        // Second run: same shape as before -- still no drift.
        let second = execute_with_records(
            sample_records(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: Some(store_path.clone()),
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();
        assert!(second.schema_changes.is_empty());

        // Third run: a genuinely new field appears -- must be detected as
        // real drift, persisted in the SQLite file at store_path (a fresh
        // process pointed at the same file would see the same history).
        let mut records_with_new_field = sample_records();
        for record in &mut records_with_new_field {
            record.data["signup_source"] = json!("referral");
        }
        let third = execute_with_records(
            records_with_new_field,
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: Some(store_path.clone()),
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(third.schema_changes.len(), 1);
        assert!(third.schema_changes[0].contains("signup_source"));
        assert!(third.schema_changes[0].contains("added"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn empty_batch_does_not_falsely_report_every_field_removed() {
        // Regression test: an empty source read (e.g. an incremental query
        // that legitimately returns zero new rows this run) used to be
        // diffed as "every previously-known field vanished", because
        // batch_shape_entity() of zero records infers an empty shape, and
        // diffing empty against a real stored shape reports every field as
        // Removed. That's a false schema-drift alarm caused by there being
        // no data this run, not a real upstream schema change.
        let dir = std::env::temp_dir().join(format!("pyreverseetl_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("schema.db");

        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = || DestinationSpec::Webhook {
            config: config.clone(),
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        // First run: establish a real shape (id, email, name).
        let first = execute_with_records(
            sample_records(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: Some(store_path.clone()),
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();
        assert!(first.schema_changes.is_empty());

        // Second run: zero records read from the source this time (e.g. an
        // incremental query with nothing new). Nothing about the schema
        // actually changed -- there's simply no data this run.
        let second = execute_with_records(
            Vec::new(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: Some(store_path.clone()),
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert!(
            second.schema_changes.is_empty(),
            "an empty batch must not be reported as every field being removed, got: {:?}",
            second.schema_changes
        );

        // Third run: real records again, with one genuinely new field. The
        // stored shape must have survived the empty run untouched, so this
        // still diffs correctly against the *original* (id, email, name)
        // shape rather than against nothing.
        let mut records_with_new_field = sample_records();
        for record in &mut records_with_new_field {
            record.data["signup_source"] = json!("referral");
        }
        let third = execute_with_records(
            records_with_new_field,
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: Some(store_path.clone()),
                idempotency_store_path: None,
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(
            third.schema_changes.len(),
            1,
            "the empty run must not have clobbered or lost the real stored shape, got: {:?}",
            third.schema_changes
        );
        assert!(third.schema_changes[0].contains("signup_source"));
        assert!(third.schema_changes[0].contains("added"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn idempotent_rerun_skips_already_synced_records_and_makes_no_new_requests() {
        let dir = std::env::temp_dir().join(format!("pyreverseetl_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger_path = dir.join("idempotency.db");

        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = || DestinationSpec::Webhook {
            config: config.clone(),
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let first = execute_with_records(
            sample_records(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: None,
                idempotency_store_path: Some(ledger_path.clone()),
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();
        assert_eq!(first.rows_written, 2);
        assert_eq!(first.rows_skipped_idempotent, 0);
        assert_eq!(
            server.requests().len(),
            2,
            "first run sends both records for real"
        );

        // Simulate a re-run with the exact same records (e.g. after a crash
        // that killed the process before it could tell the caller it
        // finished, so the caller retries the whole batch).
        let second = execute_with_records(
            sample_records(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: None,
                idempotency_store_path: Some(ledger_path.clone()),
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(second.rows_written, 0);
        assert_eq!(
            second.rows_skipped_idempotent, 2,
            "both records were already synced with identical content"
        );
        assert_eq!(
            server.requests().len(),
            2,
            "the re-run must make zero new real HTTP requests"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn idempotency_still_resends_a_record_whose_content_genuinely_changed() {
        let dir = std::env::temp_dir().join(format!("pyreverseetl_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger_path = dir.join("idempotency.db");

        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = || DestinationSpec::Webhook {
            config: config.clone(),
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        execute_with_records(
            sample_records(),
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: None,
                idempotency_store_path: Some(ledger_path.clone()),
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();
        assert_eq!(server.requests().len(), 2);

        // Same record ids, but record 1's content genuinely changed --
        // must be sent again, not skipped as a false-positive duplicate.
        let mut changed = sample_records();
        changed[0].data["email"] = json!("alice-new-email@example.com");

        let result = execute_with_records(
            changed,
            source_node(),
            destination(),
            ExecuteOptions {
                limit: None,
                compliance_rules: vec![],
                dry_run: false,
                schema_store_path: None,
                idempotency_store_path: Some(ledger_path.clone()),
                dlq_store_path: None,
                consent: None,
                erasure: None,
                restriction: None,
            },
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(
            result.rows_written, 1,
            "the genuinely changed record must be sent"
        );
        assert_eq!(
            result.rows_skipped_idempotent, 1,
            "the unchanged record is still skipped"
        );
        assert_eq!(
            server.requests().len(),
            3,
            "one new real request for the changed record"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn idempotency_disabled_by_default_resends_every_record_every_run() {
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = || DestinationSpec::Webhook {
            config: config.clone(),
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        for _ in 0..2 {
            let result = execute_with_records(
                sample_records(),
                source_node(),
                destination(),
                ExecuteOptions::default(),
                &lineage,
            )
            .await
            .unwrap();
            assert_eq!(result.rows_written, 2);
            assert_eq!(result.rows_skipped_idempotent, 0);
        }

        assert_eq!(
            server.requests().len(),
            4,
            "with no idempotency store configured, every run resends every record (prior behavior)"
        );
    }

    fn consented_record(id: &str, status: &str) -> ConnRecord {
        let mut consent = json!({
            "schema": "consent.v1", "consent_id": "c1", "subject_id": id, "source": "cmp",
            "policy_version": "2026.1", "consent_revision": 1, "status": status,
            "purposes": {"advertising": "granted"}, "vendors": {"meta": "granted"},
            "collected_at": "2026-01-01T00:00:00Z", "effective_at": "2026-01-01T00:00:00Z"
        });
        if status == "withdrawn" {
            consent["consent_revision"] = json!(2);
            consent["withdrawn_at"] = json!("2026-02-01T00:00:00Z");
        }
        ConnRecord {
            id: id.to_string(),
            data: json!({"id": id, "segment": "vip", "consent": consent}),
            metadata: crate::connectors::RecordMetadata {
                source: "test".to_string(),
                source_timestamp: None,
                received_at: chrono::Utc::now().to_rfc3339(),
                operation: crate::connectors::RecordOperation::Insert,
            },
        }
    }

    #[tokio::test]
    async fn erased_people_are_dropped_and_purged_from_the_dlq() {
        let dir =
            std::env::temp_dir().join(format!("pyreverseetl_erasure_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = b"0123456789abcdef-test-key".to_vec();
        let policy = crate::erasure::ErasurePolicy::new(
            key.clone(),
            std::collections::HashSet::from([crate::erasure::fingerprint(
                &key,
                "subject_id",
                "u1",
            )]),
            std::collections::BTreeMap::from([("subject_id".to_string(), "id".to_string())]),
        )
        .unwrap();

        // An old quarantine row for u1 (from before the erasure) and one for u2.
        let dlq = DeadLetterQueue::open(&dir.join("dlq.db")).unwrap();
        dlq.record(
            "old",
            "webhook",
            "u1",
            "http_500",
            r#"{"id":"u1","segment":"vip"}"#,
        )
        .unwrap();
        dlq.record(
            "old",
            "webhook",
            "u2",
            "http_500",
            r#"{"id":"u2","segment":"vip"}"#,
        )
        .unwrap();
        drop(dlq);

        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let result = execute_with_records(
            vec![
                consented_record("u1", "active"),
                consented_record("u2", "active"),
            ],
            source_node(),
            DestinationSpec::Webhook {
                config,
                auth: AdapterAuth::Bearer {
                    token: "tok".to_string(),
                },
            },
            ExecuteOptions {
                dlq_store_path: Some(dir.join("dlq.db")),
                consent: Some(
                    crate::consent::ConsentPolicy::from_json(
                        &json!({"purpose": "advertising", "vendor": "meta"}),
                    )
                    .unwrap(),
                ),
                erasure: Some(policy),
                ..Default::default()
            },
            &LineageStore::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.rows_suppressed_erasure, 1);
        assert_eq!(result.rows_purged_dlq_erasure, 1);
        assert_eq!(result.rows_written, 1);
        assert_eq!(result.rows_suppressed_consent, 0);
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].body.contains("u2") && !sent[0].body.contains("\"u1\""));
        let dlq = DeadLetterQueue::open(&dir.join("dlq.db")).unwrap();
        assert_eq!(dlq.count().unwrap(), 1, "only u2's old row remains");
        assert!(
            dlq.list_for_run(&result.run_id).unwrap().is_empty(),
            "erased rows are never quarantined"
        );
    }

    #[tokio::test]
    async fn consent_is_rechecked_per_record_and_on_replay() {
        let dir =
            std::env::temp_dir().join(format!("pyreverseetl_consent_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = MockHttpServer::start(200, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = || DestinationSpec::Webhook {
            config: config.clone(),
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let options = || ExecuteOptions {
            idempotency_store_path: Some(dir.join("ledger.db")),
            dlq_store_path: Some(dir.join("dlq.db")),
            consent: Some(
                crate::consent::ConsentPolicy::from_json(
                    &json!({"purpose": "advertising", "vendor": "meta"}),
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        let lineage = LineageStore::new();

        // Run 1: a granted record is sent; one without consent is suppressed.
        let mut no_consent = consented_record("u2", "active");
        no_consent.data.as_object_mut().unwrap().remove("consent");
        let first = execute_with_records(
            vec![consented_record("u1", "active"), no_consent],
            source_node(),
            destination(),
            options(),
            &lineage,
        )
        .await
        .unwrap();
        assert_eq!(first.rows_written, 1);
        assert_eq!(first.rows_suppressed_consent, 1);
        assert_eq!(first.consent_suppressions["consent:UNKNOWN:no_record"], 1);
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        assert!(
            !sent[0].body.contains("consent.v1"),
            "the consent record is never exported"
        );

        // Run 2 (replay): u1 has since withdrawn. Its exported payload would
        // be identical, but consent is re-checked before the idempotency
        // ledger, so it is suppressed rather than skipped or resent.
        let replay = execute_with_records(
            vec![consented_record("u1", "withdrawn")],
            source_node(),
            destination(),
            options(),
            &lineage,
        )
        .await
        .unwrap();
        assert_eq!(replay.rows_written, 0);
        assert_eq!(replay.rows_skipped_idempotent, 0);
        assert_eq!(replay.consent_suppressions["consent:DENY:withdrawn"], 1);
        assert_eq!(server.requests().len(), 1, "nothing new was sent");

        let dlq = DeadLetterQueue::open(&dir.join("dlq.db")).unwrap();
        let letters = dlq.list_for_run(&replay.run_id).unwrap();
        assert_eq!(letters.len(), 1);
        assert_eq!(letters[0].reason, "consent:DENY:withdrawn");
        assert!(!letters[0].payload.contains("consent.v1"));
    }

    #[tokio::test]
    async fn failed_records_are_quarantined_in_dead_letter_queue() {
        let dir = std::env::temp_dir().join(format!("pyreverseetl_dlq_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dlq_path = dir.join("dlq.db");

        // Destination rejects every record with a 500.
        let server = MockHttpServer::start(500, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let result = execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions {
                dlq_store_path: Some(dlq_path.clone()),
                ..Default::default()
            },
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(result.rows_written, 0);
        assert_eq!(result.rows_failed, 2);
        assert_eq!(
            result.rows_dead_lettered, 2,
            "every observed per-record failure is quarantined"
        );

        let dlq = DeadLetterQueue::open(&dlq_path).unwrap();
        let letters = dlq.list_for_run(&result.run_id).unwrap();
        assert_eq!(letters.len(), 2);
        assert!(
            letters.iter().all(|l| !l.reason.is_empty()),
            "each quarantined record carries a reason"
        );
        assert!(
            letters.iter().all(|l| !l.payload.is_empty()),
            "each quarantined record carries its payload for replay"
        );
    }

    #[tokio::test]
    async fn squid_destination_uses_native_payload_and_stable_idempotency_key() {
        let server = MockHttpServer::start(201, r#"{"data":{"createPerson":{"id":"squid-1"}}}"#);
        let mut config = HashMap::new();
        config.insert("base_url".to_string(), json!(server.base_url.clone()));
        config.insert("object".to_string(), json!("people"));
        let destination = DestinationSpec::SquidCrm {
            config,
            auth: AdapterAuth::Bearer {
                token: "squid-token".to_string(),
            },
        };
        let records = vec![ConnRecord {
            id: "warehouse-row-7".to_string(),
            data: json!({
                "first_name": "Ada",
                "last_name": "Lovelace",
                "email": "ada@example.com",
                "unrelated_column": "must not leave the process"
            }),
            metadata: crate::connectors::RecordMetadata {
                source: "test".to_string(),
                source_timestamp: None,
                received_at: chrono::Utc::now().to_rfc3339(),
                operation: crate::connectors::RecordOperation::Insert,
            },
        }];

        let (written, failed, skipped, failures, node) =
            write_to_destination(&destination, &records, None)
                .await
                .unwrap();
        assert_eq!(written, 1);
        assert_eq!(failed, 0);
        assert_eq!(skipped, 0);
        assert!(failures.is_empty());
        assert_eq!(node.kind, LineageNodeKind::Destination);
        assert_eq!(node.connector, "squid-crm");

        let request = server.last_request().unwrap();
        assert_eq!(request.path, "/rest/people");
        assert_eq!(request.headers["authorization"], "Bearer squid-token");
        assert_eq!(
            request.headers["idempotency-key"],
            "pyreverseetl:people:warehouse-row-7"
        );
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["emails"]["primaryEmail"], "ada@example.com");
        assert!(body.get("unrelated_column").is_none());
    }

    #[tokio::test]
    async fn no_dlq_path_means_no_quarantine() {
        let server = MockHttpServer::start(500, "{}");
        let mut config = HashMap::new();
        config.insert("url".to_string(), json!(server.base_url.clone()));
        let destination = DestinationSpec::Webhook {
            config,
            auth: AdapterAuth::Bearer {
                token: "tok".to_string(),
            },
        };
        let lineage = LineageStore::new();

        let result = execute_with_records(
            sample_records(),
            source_node(),
            destination,
            ExecuteOptions::default(),
            &lineage,
        )
        .await
        .unwrap();

        assert_eq!(result.rows_failed, 2);
        assert_eq!(
            result.rows_dead_lettered, 0,
            "no quarantine store configured -> nothing persisted (prior behavior)"
        );
    }
}
