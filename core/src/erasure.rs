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
//!
//! The same registry file holds PyDSR's active restrictions (Art. 18) and
//! objections (Art. 21). [`ErasurePolicy::restriction_from_json`] loads
//! those instead; restricted people are left out of the export but their
//! old dead-letter rows are kept (restriction limits use, it does not erase).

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
    /// Restriction policies only: the use this export is for, e.g.
    /// `direct_marketing`. Restrictions with scope `all` or this scope
    /// apply. Without it, every active restriction applies.
    #[serde(default)]
    scope: Option<String>,
}

/// Which list of the registry a policy reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Tombstones,
    Restrictions,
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

fn scope_applies(entry_scope: Option<&str>, wanted: Option<&str>) -> bool {
    match (entry_scope, wanted) {
        (_, None) | (None, _) => true,
        (Some(s), Some(w)) => s == "all" || s == w,
    }
}

fn load_fingerprints(
    path: &Path,
    list: List,
    scope: Option<&str>,
) -> Result<HashSet<String>, String> {
    let is_json = path.extension().and_then(|e| e.to_str()) == Some("json");
    if is_json {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("erasure registry {}: {e}", path.display()))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("erasure registry {}: {e}", path.display()))?;
        let items = value
            .as_array()
            .ok_or("erasure registry JSON must be a list")?;
        let mut out = HashSet::new();
        for item in items {
            match item {
                Value::String(s) => {
                    out.insert(s.to_lowercase());
                }
                Value::Object(o) => {
                    let fp = o
                        .get("fingerprint")
                        .and_then(Value::as_str)
                        .ok_or("erasure registry entry without fingerprint")?;
                    if scope_applies(o.get("scope").and_then(Value::as_str), scope) {
                        out.insert(fp.to_lowercase());
                    }
                }
                _ => return Err("erasure registry entries must be strings or objects".into()),
            }
        }
        return Ok(out);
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
    let sql = match list {
        List::Tombstones => "SELECT fingerprint, NULL FROM tombstones",
        List::Restrictions => "SELECT fingerprint, scope FROM restrictions WHERE lifted_at IS NULL",
    };
    let mut stmt = conn.prepare(sql).map_err(|e| {
        format!(
            "registry {}: {e}{}",
            path.display(),
            if list == List::Restrictions {
                " (restrictions need PyDSR 0.3 or later)"
            } else {
                ""
            }
        )
    })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut out = HashSet::new();
    for row in rows {
        let (fp, entry_scope) = row.map_err(|e| e.to_string())?;
        if scope_applies(entry_scope.as_deref(), scope) {
            out.insert(fp);
        }
    }
    Ok(out)
}

impl ErasurePolicy {
    /// Parse a policy from JSON and load its registry. The key comes from
    /// the environment variable the policy names (never from the JSON).
    pub fn from_json(value: &Value) -> Result<Self, String> {
        Self::load(value, List::Tombstones, "erasure")
    }

    /// Like [`from_json`](Self::from_json), but loads the registry's active
    /// restrictions and objections (PyDSR 0.3+). The optional `scope` names
    /// the use of this export, e.g. `direct_marketing`.
    pub fn restriction_from_json(value: &Value) -> Result<Self, String> {
        Self::load(value, List::Restrictions, "restriction")
    }

    fn load(value: &Value, list: List, what: &str) -> Result<Self, String> {
        let raw: RawPolicy = serde_json::from_value(value.clone())
            .map_err(|e| format!("invalid {what} policy: {e}"))?;
        if list == List::Tombstones && raw.scope.is_some() {
            return Err("scope applies to restriction policies only".into());
        }
        let env = raw.key_env.as_deref().unwrap_or(KEY_ENV);
        let key =
            std::env::var(env).map_err(|_| format!("{what} policy needs the key in ${env}"))?;
        Self::new(
            key.into_bytes(),
            load_fingerprints(&raw.registry, list, raw.scope.as_deref())?,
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
    fn restrictions_load_active_entries_by_scope() {
        let dir = std::env::temp_dir().join(format!("prx_restr_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("erasure.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        // The table PyDSR 0.3 creates.
        conn.execute_batch(
            "CREATE TABLE restrictions (fingerprint TEXT NOT NULL, kind TEXT NOT NULL,
               scope TEXT NOT NULL, request_id TEXT NOT NULL, created_at TEXT NOT NULL,
               lifted_at TEXT, PRIMARY KEY (fingerprint, scope));
             INSERT INTO restrictions VALUES ('aa', 'email', 'all', 'r1', 't', NULL);
             INSERT INTO restrictions VALUES ('bb', 'email', 'direct_marketing', 'r2', 't', NULL);
             INSERT INTO restrictions VALUES ('cc', 'email', 'all', 'r3', 't', 't2');",
        )
        .unwrap();
        drop(conn);
        let any = load_fingerprints(&db, List::Restrictions, None).unwrap();
        assert_eq!(any, HashSet::from(["aa".into(), "bb".into()]));
        let marketing =
            load_fingerprints(&db, List::Restrictions, Some("direct_marketing")).unwrap();
        assert_eq!(marketing, HashSet::from(["aa".into(), "bb".into()]));
        let analytics = load_fingerprints(&db, List::Restrictions, Some("analytics")).unwrap();
        assert_eq!(analytics, HashSet::from(["aa".into()]));
        // An erasure-only registry has no restrictions table.
        let json = dir.join("restrictions.json");
        std::fs::write(
            &json,
            r#"[{"fingerprint":"AA","scope":"all"},{"fingerprint":"bb","scope":"direct_marketing"}]"#,
        )
        .unwrap();
        let from_json = load_fingerprints(&json, List::Restrictions, Some("analytics")).unwrap();
        assert_eq!(from_json, HashSet::from(["aa".into()]));
        let _ = std::fs::remove_dir_all(dir);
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
