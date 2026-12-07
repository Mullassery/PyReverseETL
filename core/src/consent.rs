//! Per-record consent re-check immediately before export.
//!
//! A [`ConsentPolicy`] names the source column that carries each record's
//! `consent.v1` record (as a JSON object or a JSON string), the purpose the
//! export serves, and optionally the destination's vendor. Every record is
//! evaluated with pyconsent's rules right before it is written. Only `ALLOW`
//! and `RESTRICT` pass; anything else (no record, invalid record, denied,
//! withdrawn, not collected, expired, ...) suppresses the record. The consent
//! column is removed from the payload, so the destination never receives the
//! consent record itself.
//!
//! Because the check runs on every execution, after the source read and
//! before the idempotency ledger is consulted, a replay or re-drive is
//! re-evaluated against the consent the source holds *now*.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical::{self, Context, Outcome, Target};
use crate::connectors::Record;

fn default_column() -> String {
    "consent".into()
}

/// Destination consent policy: which purpose (and vendor) an export needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentPolicy {
    /// pyconsent purpose this export serves, e.g. `advertising`.
    pub purpose: String,
    /// Vendor of the destination, checked against the record's vendors.
    #[serde(default)]
    pub vendor: Option<String>,
    /// Source field holding the `consent.v1` record. Default `consent`.
    #[serde(default = "default_column")]
    pub column: String,
    /// Records collected under another policy version need revalidation.
    #[serde(default)]
    pub current_policy_version: Option<String>,
    /// When true (default), a vendor the record does not mention is UNKNOWN
    /// and suppresses the record; when false only an explicit denial does.
    #[serde(default = "default_true")]
    pub require_vendor_consent: bool,
}

fn default_true() -> bool {
    true
}

impl ConsentPolicy {
    /// Parse and validate a policy from JSON.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let policy: ConsentPolicy = serde_json::from_value(value.clone())
            .map_err(|e| format!("invalid consent policy: {e}"))?;
        if canonical::legal_basis(&policy.purpose).is_none() {
            return Err(format!("unknown consent purpose '{}'", policy.purpose));
        }
        if policy.column.is_empty() {
            return Err("consent policy column must not be empty".into());
        }
        Ok(policy)
    }
}

/// What the gate did to one batch.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ConsentOutcome {
    /// Records that may be exported, with the consent column removed.
    #[serde(skip)]
    pub permitted: Vec<Record>,
    /// Suppressed records with the reason (`consent:<OUTCOME>:<reason>`),
    /// consent column removed.
    #[serde(skip)]
    pub suppressed: Vec<(Record, String)>,
    /// Suppression counts by reason.
    pub by_reason: BTreeMap<String, u64>,
}

fn consent_value(data: &Value, column: &str) -> Option<Value> {
    match data.get(column)? {
        Value::Null => None,
        Value::String(s) => serde_json::from_str(s)
            .ok()
            .or(Some(Value::String(s.clone()))),
        other => Some(other.clone()),
    }
}

fn strip(mut record: Record, column: &str) -> Record {
    if let Value::Object(map) = &mut record.data {
        map.remove(column);
    }
    record
}

/// Evaluate every record against `policy` at `now`.
pub fn gate(records: Vec<Record>, policy: &ConsentPolicy, now: DateTime<Utc>) -> ConsentOutcome {
    let canonical_policy = canonical::Policy {
        require_vendor_consent: policy.require_vendor_consent,
        minimize_for: Vec::new(),
        current_policy_version: policy.current_policy_version.clone(),
        max_record_age_secs: None,
    };
    let ctx = Context {
        now,
        fetched_at: Some(now),
        latest_known_revision: None,
    };
    let target = Target {
        vendor: policy.vendor.as_deref(),
        purposes: &[],
    };
    let mut outcome = ConsentOutcome::default();
    for record in records {
        let decision = match consent_value(&record.data, &policy.column) {
            None => {
                canonical::evaluate(None, &policy.purpose, Some(&target), &canonical_policy, ctx)
            }
            Some(raw) => match canonical::parse_record(&raw) {
                Ok(parsed) => canonical::evaluate(
                    Some(&parsed),
                    &policy.purpose,
                    Some(&target),
                    &canonical_policy,
                    ctx,
                ),
                Err(_) => canonical::Decision {
                    outcome: Outcome::Unknown,
                    reason: "invalid_record",
                },
            },
        };
        let record = strip(record, &policy.column);
        if decision.outcome.permits() {
            outcome.permitted.push(record);
        } else {
            let reason = format!("consent:{}:{}", decision.outcome.as_str(), decision.reason);
            *outcome.by_reason.entry(reason.clone()).or_default() += 1;
            outcome.suppressed.push((record, reason));
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::RecordMetadata;
    use serde_json::json;

    fn rec(id: &str, consent: Value) -> Record {
        Record {
            id: id.into(),
            data: json!({"email_hash": "h", "consent": consent}),
            metadata: RecordMetadata {
                source: "test".into(),
                source_timestamp: None,
                received_at: "2026-06-01T00:00:00Z".into(),
                operation: crate::connectors::RecordOperation::Insert,
            },
        }
    }

    fn consent(status: &str, advertising: &str, meta: &str) -> Value {
        let mut v = json!({
            "schema": "consent.v1", "consent_id": "c1", "subject_id": "s1", "source": "cmp",
            "policy_version": "2026.1", "consent_revision": 2, "status": status,
            "purposes": {"advertising": advertising}, "vendors": {"meta": meta},
            "collected_at": "2026-01-01T00:00:00Z", "effective_at": "2026-01-01T00:00:00Z"
        });
        if status == "withdrawn" {
            v["withdrawn_at"] = json!("2026-02-01T00:00:00Z");
        }
        v
    }

    fn policy() -> ConsentPolicy {
        ConsentPolicy::from_json(&json!({"purpose": "advertising", "vendor": "meta"})).unwrap()
    }

    fn now() -> DateTime<Utc> {
        "2026-06-01T00:00:00Z".parse().unwrap()
    }

    #[test]
    fn permits_only_granted_and_strips_the_consent_column() {
        let records = vec![
            rec("ok", consent("active", "granted", "granted")),
            rec(
                "as_string",
                Value::String(consent("active", "granted", "granted").to_string()),
            ),
            rec("denied", consent("active", "denied", "granted")),
            rec("vendor", consent("active", "granted", "denied")),
            rec("withdrawn", consent("withdrawn", "granted", "granted")),
            rec("missing", Value::Null),
            rec("garbage", json!({"schema": "consent.v2"})),
        ];
        let out = gate(records, &policy(), now());
        let ids: Vec<_> = out.permitted.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["ok", "as_string"]);
        assert!(out
            .permitted
            .iter()
            .all(|r| r.data.get("consent").is_none()));
        assert!(out
            .suppressed
            .iter()
            .all(|(r, _)| r.data.get("consent").is_none()));
        let reasons: BTreeMap<_, _> = out.by_reason.into_iter().collect();
        assert_eq!(reasons["consent:DENY:purpose_denied"], 1);
        assert_eq!(reasons["consent:DENY:vendor_denied"], 1);
        assert_eq!(reasons["consent:DENY:withdrawn"], 1);
        assert_eq!(reasons["consent:UNKNOWN:no_record"], 1);
        assert_eq!(reasons["consent:UNKNOWN:invalid_record"], 1);
    }

    #[test]
    fn policy_validation() {
        assert!(ConsentPolicy::from_json(&json!({"purpose": "fun"})).is_err());
        assert!(ConsentPolicy::from_json(&json!({"purpose": "analytics", "extra": 1})).is_err());
        let p = ConsentPolicy::from_json(&json!({"purpose": "analytics"})).unwrap();
        assert_eq!(p.column, "consent");
        assert!(p.require_vendor_consent);
    }

    #[test]
    fn non_consent_purposes_pass_on_their_legal_basis() {
        let p = ConsentPolicy::from_json(&json!({"purpose": "transactional"})).unwrap();
        let out = gate(vec![rec("r", Value::Null)], &p, now());
        assert_eq!(out.permitted.len(), 1);
    }
}
