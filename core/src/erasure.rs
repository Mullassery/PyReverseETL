//! Erasure suppression: erased people never leave through an export.
//!
//! PyDSR keeps a registry of tombstones for people whose data was erased.
//! A tombstone is `HMAC-SHA256(key, "<kind>:<normalised value>")` as
//! lowercase hex, so the registry holds no identifiers. An [`ErasurePolicy`]
//! names which record fields carry which identifier kinds; any record whose
//! identifier matches a tombstone is dropped before export.
//!
//! Dropped records are *not* dead-lettered: quarantining them would keep a
//! copy of exactly the data that was erased. When a dead-letter queue is
//! configured, rows already in it for erased people are purged too, so an
//! old quarantine cannot bring them back.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;

use crate::connectors::Record;

const KEY_ENV: &str = "PYDSR_ERASURE_KEY";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    /// PyDSR erasure registry: its SQLite file, or a JSON export
    /// (`[{"fingerprint": ...}, ...]` or `["<hex>", ...]`).
    registry: PathBuf,
    /// Identifier kind -> record field, e.g. `{"email": "email"}`.
    identifiers: BTreeMap<String, String>,
    /// Environment variable holding the HMAC key. Default `PYDSR_ERASURE_KEY`.
    #[serde(default)]
    key_env: Option<String>,
}

/// Loaded erasure policy: the tombstones plus how to read identifiers.
pub struct ErasurePolicy {
    key: Vec<u8>,
    fingerprints: HashSet<String>,
    identifiers: BTreeMap<String, String>,
}

impl std::fmt::Debug for ErasurePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErasurePolicy")
            .field("tombstones", &self.fingerprints.len())
            .field("identifiers", &self.identifiers)
            .finish_non_exhaustive()
    }
}

impl Clone for ErasurePolicy {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            fingerprints: self.fingerprints.clone(),
            identifiers: self.identifiers.clone(),
        }
    }
}

/// Same normalisation as `pydsr.erasure.normalise`.
pub fn normalise(kind: &str, value: &str) -> String {
    let v = value.trim();
    match kind {
        "email" => v.to_lowercase(),
        "phone" => {
            let digits: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
            if v.starts_with('+') {
                format!("+{digits}")
            } else {
                digits
            }
        }
        _ => v.to_string(),
    }
}

/// `HMAC-SHA256(key, "<kind>:<normalised value>")`, lowercase hex.
pub fn fingerprint(key: &[u8], kind: &str, value: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(format!("{kind}:{}", normalise(kind, value)).as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn load_fingerprints(path: &Path) -> Result<HashSet<String>, String> {
    let is_json = path.extension().and_then(|e| e.to_str()) == Some("json");
    if is_json {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("erasure registry {}: {e}", path.display()))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("erasure registry {}: {e}", path.display()))?;
        let items = value
            .as_array()
            .ok_or("erasure registry JSON must be a list")?;
        return items
            .iter()
            .map(|item| match item {
                Value::String(s) => Ok(s.to_lowercase()),
                Value::Object(o) => o
                    .get("fingerprint")
                    .and_then(Value::as_str)
                    .map(str::to_lowercase)
                    .ok_or_else(|| "erasure registry entry without fingerprint".to_string()),
                _ => Err("erasure registry entries must be strings or objects".to_string()),
            })
            .collect();
    }
    if !path.exists() {
        return Err(format!(
            "erasure registry {} does not exist",
            path.display()
        ));
    }
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("erasure registry {}: {e}", path.display()))?;
    let mut stmt = conn
        .prepare("SELECT fingerprint FROM tombstones")
        .map_err(|e| format!("erasure registry {}: {e}", path.display()))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.map(|r| r.map_err(|e| e.to_string())).collect()
}

impl ErasurePolicy {
    /// Parse a policy from JSON and load its registry. The key comes from
    /// the environment variable the policy names (never from the JSON).
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let raw: RawPolicy = serde_json::from_value(value.clone())
            .map_err(|e| format!("invalid erasure policy: {e}"))?;
        let env = raw.key_env.as_deref().unwrap_or(KEY_ENV);
        let key =
            std::env::var(env).map_err(|_| format!("erasure policy needs the key in ${env}"))?;
        Self::new(
            key.into_bytes(),
            load_fingerprints(&raw.registry)?,
            raw.identifiers,
        )
    }

    pub fn new(
        key: Vec<u8>,
        fingerprints: HashSet<String>,
        identifiers: BTreeMap<String, String>,
    ) -> Result<Self, String> {
        if key.len() < 16 {
            return Err("the erasure key must be at least 16 bytes".into());
        }
        if identifiers.is_empty() {
            return Err("erasure policy needs at least one identifier field".into());
        }
        Ok(Self {
            key,
            fingerprints,
            identifiers,
        })
    }

    pub fn tombstones(&self) -> usize {
        self.fingerprints.len()
    }

    /// Whether any configured identifier in `data` matches a tombstone.
    pub fn is_erased(&self, data: &Value) -> bool {
        self.identifiers.iter().any(|(kind, field)| {
            let value = match data.get(field) {
                Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => return false,
            };
            self.fingerprints
                .contains(&fingerprint(&self.key, kind, &value))
        })
    }

    /// Split a batch into records that may be exported and a count of
    /// records dropped because the person was erased.
    pub fn gate(&self, records: Vec<Record>) -> (Vec<Record>, u64) {
        let before = records.len();
        let kept: Vec<Record> = records
            .into_iter()
            .filter(|r| !self.is_erased(&r.data))
            .collect();
        let dropped = (before - kept.len()) as u64;
        (kept, dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &[u8] = b"0123456789abcdef-test-key";
    const PYDSR_ADA: &str = "602fd9a720348b3924ef6299aa061afd1abdac5ac6076828fbca8b39f37e9da6";

    fn rec(id: &str, data: Value) -> Record {
        Record {
            id: id.into(),
            data,
            metadata: crate::connectors::RecordMetadata {
                source: "test".into(),
                source_timestamp: None,
                received_at: "2026-12-07T00:00:00Z".into(),
                operation: crate::connectors::RecordOperation::Insert,
            },
        }
    }

    #[test]
    fn matches_pydsr_fingerprints() {
        // pydsr.fingerprint(KEY, "email", "ada@example.com"), cross-checked
        // against the Python implementation.
        assert_eq!(fingerprint(KEY, "email", "ada@example.com"), PYDSR_ADA);
        assert_eq!(
            fingerprint(KEY, "email", " Ada@Example.com "),
            fingerprint(KEY, "email", "ada@example.com")
        );
        assert_eq!(normalise("phone", " +44 (20) 7946-0000"), "+442079460000");
        assert_eq!(normalise("phone", "020 7946"), "0207946");
    }

    #[test]
    fn gate_drops_erased_people() {
        let fps = HashSet::from([fingerprint(KEY, "email", "ada@example.com")]);
        let ids = BTreeMap::from([("email".to_string(), "email".to_string())]);
        let policy = ErasurePolicy::new(KEY.to_vec(), fps, ids).unwrap();
        let records = vec![
            rec("1", json!({"email": "ADA@example.com"})),
            rec("2", json!({"email": "bob@example.com"})),
            rec("3", json!({"name": "no email"})),
        ];
        let (kept, dropped) = policy.gate(records);
        assert_eq!(dropped, 1);
        assert_eq!(
            kept.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["2", "3"]
        );
    }

    #[test]
    fn rejects_short_keys_and_empty_identifiers() {
        assert!(ErasurePolicy::new(
            b"short".to_vec(),
            HashSet::new(),
            BTreeMap::from([("email".into(), "email".into())])
        )
        .is_err());
        assert!(ErasurePolicy::new(KEY.to_vec(), HashSet::new(), BTreeMap::new()).is_err());
    }
}
