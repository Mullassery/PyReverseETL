//! Canonical `consent.v1` records and the shared `evaluate` rules.
//!
//! The Rust port of pyconsent's validator and evaluator (shared with
//! PyTagShield and PyCustomerHub). PyReverseETL uses it to re-check each
//! record's consent immediately before export. A test runs
//! pyconsent's conformance vectors (`tests/fixtures/consent-vectors.v1.json`).

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset, Utc};
use serde::Serialize;
use serde_json::{Map, Value};

const SCHEMA: &str = "consent.v1";
const FIELDS: &[&str] = &[
    "schema",
    "consent_id",
    "subject_id",
    "source",
    "policy_version",
    "consent_revision",
    "jurisdiction",
    "jurisdiction_policy",
    "status",
    "purposes",
    "vendors",
    "collected_at",
    "effective_at",
    "withdrawn_at",
    "expires_at",
    "proof_reference",
    "collection_context",
];
const REQUIRED: &[&str] = &[
    "schema",
    "consent_id",
    "subject_id",
    "source",
    "policy_version",
    "consent_revision",
    "status",
    "purposes",
    "collected_at",
    "effective_at",
];
/// pyconsent's default taxonomy: purpose and legal basis.
pub const TAXONOMY: &[(&str, &str)] = &[
    ("essential", "necessary"),
    ("analytics", "consent"),
    ("personalization", "consent"),
    ("advertising", "consent"),
    ("sale_sharing", "consent"),
    ("marketing_email", "consent"),
    ("marketing_calls", "consent"),
    ("transactional", "contract"),
];
const STATUSES: &[&str] = &["active", "withdrawn", "expired", "invalidated"];
const CONTEXTS: &[&str] = &[
    "web",
    "app",
    "form",
    "call_centre",
    "in_store",
    "email",
    "api",
    "other",
];

pub fn legal_basis(purpose: &str) -> Option<&'static str> {
    TAXONOMY
        .iter()
        .find(|(name, _)| *name == purpose)
        .map(|(_, basis)| *basis)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Granted,
    Denied,
    NotCollected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConsentRecord {
    pub consent_id: String,
    pub subject_id: String,
    pub source: String,
    pub policy_version: String,
    pub consent_revision: i64,
    pub status: String,
    pub purposes: BTreeMap<String, Choice>,
    pub vendors: BTreeMap<String, Choice>,
    pub effective_at: DateTime<Utc>,
    pub withdrawn_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub proof_reference: Option<String>,
}

impl ConsentRecord {
    pub fn purpose(&self, name: &str) -> Choice {
        self.purposes
            .get(name)
            .copied()
            .unwrap_or(Choice::NotCollected)
    }

    pub fn vendor(&self, name: &str) -> Choice {
        self.vendors
            .get(name)
            .copied()
            .unwrap_or(Choice::NotCollected)
    }
}

fn time(value: Option<&Value>, name: &str) -> Result<DateTime<Utc>, String> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{name} must be an RFC 3339 timestamp"))?;
    DateTime::<FixedOffset>::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| format!("{name} must be an RFC 3339 timestamp with a timezone"))
}

fn optional_time(object: &Map<String, Value>, name: &str) -> Result<Option<DateTime<Utc>>, String> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(None),
        value => time(value, name).map(Some),
    }
}

fn choice(value: &Value, name: &str) -> Result<Choice, String> {
    match value {
        Value::Bool(true) => Ok(Choice::Granted),
        Value::Bool(false) => Ok(Choice::Denied),
        Value::String(s) if s == "granted" => Ok(Choice::Granted),
        Value::String(s) if s == "denied" => Ok(Choice::Denied),
        Value::String(s) if s == "not_collected" => Ok(Choice::NotCollected),
        _ => Err(format!(
            "{name} must be granted, denied, not_collected or a boolean"
        )),
    }
}

fn identifier(object: &Map<String, Value>, name: &str) -> Result<String, String> {
    let ok = |s: &str| {
        let mut chars = s.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
            && s.len() <= 256
            && chars.all(|c| c.is_ascii_alphanumeric() || "._:@/-".contains(c))
    };
    match object.get(name).and_then(Value::as_str) {
        Some(s) if ok(s) => Ok(s.to_string()),
        _ => Err(format!("{name} must be a non-empty identifier")),
    }
}

fn lower_snake(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && s.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn jurisdiction_ok(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || !b[..2].iter().all(u8::is_ascii_uppercase) {
        return false;
    }
    let rest = &s[2..];
    rest.is_empty()
        || (rest.starts_with('-')
            && (2..=4).contains(&rest.len())
            && rest[1..]
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
}

/// Strictly validate one `consent.v1` record.
pub fn parse_record(value: &Value) -> Result<ConsentRecord, String> {
    let object = value
        .as_object()
        .ok_or("consent record must be a JSON object")?;
    if object.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(format!("unsupported consent schema; expected {SCHEMA}"));
    }
    if let Some(unknown) = object.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(format!("unknown field in consent record: {unknown}"));
    }
    if let Some(missing) = REQUIRED.iter().find(|k| match object.get(**k) {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    }) {
        return Err(format!("missing required field: {missing}"));
    }
    let consent_revision = object["consent_revision"]
        .as_i64()
        .filter(|r| *r >= 1 && !object["consent_revision"].is_boolean())
        .ok_or("consent_revision must be an integer >= 1")?;
    let status = object["status"].as_str().unwrap_or_default().to_string();
    if !STATUSES.contains(&status.as_str()) {
        return Err(format!("status must be one of {STATUSES:?}"));
    }
    let raw_purposes = object["purposes"]
        .as_object()
        .filter(|m| !m.is_empty())
        .ok_or("purposes must be a non-empty object")?;
    let mut purposes = BTreeMap::new();
    for (name, value) in raw_purposes {
        if legal_basis(name).is_none() {
            return Err(format!("unknown purpose '{name}'"));
        }
        purposes.insert(name.clone(), choice(value, &format!("purposes.{name}"))?);
    }
    let mut vendors = BTreeMap::new();
    match object.get("vendors") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (name, value) in map {
                if !lower_snake(name) {
                    return Err(format!("vendor id '{name}' must be lower_snake_case"));
                }
                vendors.insert(name.clone(), choice(value, &format!("vendors.{name}"))?);
            }
        }
        Some(_) => return Err("vendors must be an object".into()),
    }
    let collected_at = time(object.get("collected_at"), "collected_at")?;
    let effective_at = time(object.get("effective_at"), "effective_at")?;
    if effective_at < collected_at {
        return Err("effective_at cannot be earlier than collected_at".into());
    }
    let withdrawn_at = optional_time(object, "withdrawn_at")?;
    let expires_at = optional_time(object, "expires_at")?;
    if status == "withdrawn" && withdrawn_at.is_none() {
        return Err("a withdrawn record requires withdrawn_at".into());
    }
    if status == "active" && withdrawn_at.is_some() {
        return Err("an active record cannot carry withdrawn_at".into());
    }
    if expires_at.is_some_and(|e| e <= effective_at) {
        return Err("expires_at must be later than effective_at".into());
    }
    if let Some(j) = object.get("jurisdiction").filter(|v| !v.is_null()) {
        if !j.as_str().is_some_and(jurisdiction_ok) {
            return Err("jurisdiction must be ISO 3166 (e.g. IN, US-CA)".into());
        }
    }
    if let Some(c) = object.get("collection_context").filter(|v| !v.is_null()) {
        if !c.as_str().is_some_and(|c| CONTEXTS.contains(&c)) {
            return Err(format!("collection_context must be one of {CONTEXTS:?}"));
        }
    }
    for name in ["jurisdiction_policy", "proof_reference"] {
        if let Some(v) = object.get(name).filter(|v| !v.is_null()) {
            if !v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 512) {
                return Err(format!("{name} must be a non-empty string (max 512 chars)"));
            }
        }
    }
    let policy_version = object["policy_version"]
        .as_str()
        .filter(|s| s.len() <= 64)
        .ok_or("policy_version must be a string (max 64 chars)")?
        .to_string();
    Ok(ConsentRecord {
        consent_id: identifier(object, "consent_id")?,
        subject_id: identifier(object, "subject_id")?,
        source: identifier(object, "source")?,
        policy_version,
        consent_revision,
        status,
        purposes,
        vendors,
        effective_at,
        withdrawn_at,
        expires_at,
        proof_reference: object
            .get("proof_reference")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Outcome {
    Allow,
    Restrict,
    Deny,
    Unknown,
    RequireRevalidation,
}

impl Outcome {
    pub fn permits(self) -> bool {
        matches!(self, Outcome::Allow | Outcome::Restrict)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Allow => "ALLOW",
            Outcome::Restrict => "RESTRICT",
            Outcome::Deny => "DENY",
            Outcome::Unknown => "UNKNOWN",
            Outcome::RequireRevalidation => "REQUIRE_REVALIDATION",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub outcome: Outcome,
    pub reason: &'static str,
}

impl Decision {
    fn new(outcome: Outcome, reason: &'static str) -> Self {
        Self { outcome, reason }
    }
}

/// What a destination needs, as seen by `evaluate`.
#[derive(Clone, Debug, Default)]
pub struct Target<'a> {
    pub vendor: Option<&'a str>,
    /// Purposes the destination serves; empty means any.
    pub purposes: &'a [String],
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub require_vendor_consent: bool,
    pub minimize_for: Vec<String>,
    pub current_policy_version: Option<String>,
    pub max_record_age_secs: Option<i64>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            require_vendor_consent: true,
            minimize_for: Vec::new(),
            current_policy_version: None,
            max_record_age_secs: None,
        }
    }
}

/// Request context beyond the record itself.
#[derive(Clone, Copy, Debug)]
pub struct Context {
    pub now: DateTime<Utc>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub latest_known_revision: Option<i64>,
}

/// The shared evaluation rules (pyconsent `evaluate`). `target` is `None`
/// when no destination is involved; `Some` with an unknown destination is the
/// caller's job to reject before calling.
pub fn evaluate(
    record: Option<&ConsentRecord>,
    purpose: &str,
    target: Option<&Target<'_>>,
    policy: &Policy,
    ctx: Context,
) -> Decision {
    let Some(basis) = legal_basis(purpose) else {
        return Decision::new(Outcome::Unknown, "unknown_purpose");
    };
    if let Some(target) = target {
        if !target.purposes.is_empty() && !target.purposes.iter().any(|p| p == purpose) {
            return Decision::new(Outcome::Deny, "purpose_not_served_by_destination");
        }
    }
    if basis != "consent" {
        return Decision::new(Outcome::Allow, "legal_basis");
    }
    let Some(rec) = record else {
        return Decision::new(Outcome::Unknown, "no_record");
    };
    let now = ctx.now;
    if rec.status == "withdrawn" || rec.withdrawn_at.is_some_and(|w| w <= now) {
        return Decision::new(Outcome::Deny, "withdrawn");
    }
    if ctx
        .latest_known_revision
        .is_some_and(|latest| rec.consent_revision < latest)
    {
        return Decision::new(Outcome::RequireRevalidation, "stale_revision");
    }
    if rec.status == "invalidated" {
        return Decision::new(Outcome::RequireRevalidation, "invalidated");
    }
    if rec.status == "expired" || rec.expires_at.is_some_and(|e| e <= now) {
        return Decision::new(Outcome::RequireRevalidation, "expired");
    }
    if rec.effective_at > now {
        return Decision::new(Outcome::Unknown, "not_yet_effective");
    }
    if policy
        .current_policy_version
        .as_deref()
        .is_some_and(|v| v != rec.policy_version)
    {
        return Decision::new(Outcome::RequireRevalidation, "policy_version_changed");
    }
    if let Some(max) = policy.max_record_age_secs {
        let stale = match ctx.fetched_at {
            None => true,
            Some(at) => (now - at).num_seconds() > max,
        };
        if stale {
            return Decision::new(Outcome::RequireRevalidation, "stale_cache");
        }
    }
    match rec.purpose(purpose) {
        Choice::Denied => return Decision::new(Outcome::Deny, "purpose_denied"),
        Choice::NotCollected => return Decision::new(Outcome::Unknown, "purpose_not_collected"),
        Choice::Granted => {}
    }
    if let Some(vendor) = target.and_then(|t| t.vendor) {
        match rec.vendor(vendor) {
            Choice::Denied => return Decision::new(Outcome::Deny, "vendor_denied"),
            Choice::NotCollected if policy.require_vendor_consent => {
                return Decision::new(Outcome::Unknown, "vendor_not_collected")
            }
            _ => {}
        }
    }
    if policy.minimize_for.iter().any(|p| p == purpose) {
        return Decision::new(Outcome::Restrict, "granted_minimized");
    }
    Decision::new(Outcome::Allow, "granted")
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!("../tests/fixtures/consent-vectors.v1.json");

    #[test]
    fn passes_pyconsent_conformance_vectors() {
        let vectors: Value = serde_json::from_str(VECTORS).unwrap();
        let now: DateTime<Utc> = vectors["now"].as_str().unwrap().parse().unwrap();
        let mut failures = Vec::new();
        let cases = vectors["cases"].as_array().unwrap();
        for case in cases {
            let raw_policy = &case["policy"];
            let policy = Policy {
                require_vendor_consent: raw_policy["require_vendor_consent"].as_bool().unwrap(),
                minimize_for: serde_json::from_value(raw_policy["minimize_for"].clone()).unwrap(),
                current_policy_version: raw_policy["current_policy_version"]
                    .as_str()
                    .map(str::to_string),
                max_record_age_secs: raw_policy["max_record_age_seconds"].as_i64(),
            };
            let purpose = case["purpose"].as_str().unwrap();
            let ctx = Context {
                now,
                fetched_at: case["fetched_at"].as_str().map(|s| s.parse().unwrap()),
                latest_known_revision: case["latest_known_revision"].as_i64(),
            };
            let decision = if case["record"].is_null() {
                Some(None)
            } else {
                match parse_record(&case["record"]) {
                    Ok(rec) => Some(Some(rec)),
                    Err(_) => None,
                }
            };
            let got = match (decision, case["destination"].as_str()) {
                (None, _) => {
                    // Invalid record: evaluate reports UNKNOWN/invalid_record
                    // unless the purpose does not rest on consent.
                    match legal_basis(purpose) {
                        Some("consent") => ("UNKNOWN".to_string(), "invalid_record".to_string()),
                        _ => {
                            let d = evaluate(None, purpose, None, &policy, ctx);
                            (d.outcome.as_str().to_string(), d.reason.to_string())
                        }
                    }
                }
                (Some(rec), destination) => {
                    let dest = destination.map(|name| &raw_policy["destinations"][name]);
                    if dest.is_some_and(|d| d.is_null()) {
                        ("UNKNOWN".to_string(), "unknown_destination".to_string())
                    } else {
                        let purposes: Vec<String> = dest
                            .map(|d| serde_json::from_value(d["purposes"].clone()).unwrap())
                            .unwrap_or_default();
                        let target = dest.map(|d| Target {
                            vendor: d["vendor"].as_str(),
                            purposes: &purposes,
                        });
                        let d = evaluate(rec.as_ref(), purpose, target.as_ref(), &policy, ctx);
                        (d.outcome.as_str().to_string(), d.reason.to_string())
                    }
                }
            };
            let want = (
                case["expect"]["outcome"].as_str().unwrap().to_string(),
                case["expect"]["reason"].as_str().unwrap().to_string(),
            );
            if got != want {
                failures.push(format!("{}: want {want:?}, got {got:?}", case["name"]));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        assert!(cases.len() >= 30);
    }
}
