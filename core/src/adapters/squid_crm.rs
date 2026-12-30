//! Squid-CRM destination adapter.
//!
//! This is the concrete reverse-ETL -> Squid-CRM contract:
//!
//! - POST to `/rest/people` or `/rest/companies` with Squid's native create
//!   payload shape (the request body is the object input, not a `data.create*`
//!   envelope; that envelope is the response shape).
//! - Send a stable `Idempotency-Key` per source record, so a retry after a
//!   transport failure replays Squid's stored response instead of creating a
//!   duplicate.
//! - Send `X-Correlation-Id` using the same stable key for log correlation.
//!
//! Configuration:
//!
//! ```json
//! {
//!   "base_url": "http://localhost:3000",
//!   "object": "people",
//!   "idempotency_key_prefix": "pyreverseetl",
//!   "update_existing": false,
//!   "auth": {"type": "bearer", "token": "..."}
//! }
//! ```
//!
//! Supported objects are `people` (or `person`) and `companies` (or
//! `company`). Only an explicit field allowlist is forwarded, so warehouse
//! columns are not accidentally expanded into the CRM. Person records require
//! a first/last name and a primary email; the latter is required by this
//! adapter even though Squid-CRM itself allows an empty email string.
//!
//! By default the adapter is create-only: a retry replays Squid's stored
//! response, and a changed source record reuses the same key with a new body,
//! which Squid-CRM rejects with 409.
//!
//! With `"update_existing": true` the adapter first looks the record up by
//! its natural key (a person's primary email, a company's domain). A match is
//! updated with `PATCH /rest/{object}/{id}`; no match is created. Both writes
//! use a key that includes a hash of the payload, so a retry of the same
//! content replays and a change is a new, distinct write. A company without a
//! domain has no natural key and is always created.

use super::{
    AdapterError, AuthMethod, BatchResult, DestinationAdapter, DestinationSchema, FieldMapping,
    FieldType, OperationResult, RetryPolicy,
};
use crate::Entity;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SquidObject {
    People,
    Companies,
}

impl SquidObject {
    fn parse(raw: &str) -> Result<Self, AdapterError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "people" | "person" | "persons" => Ok(Self::People),
            "companies" | "company" => Ok(Self::Companies),
            other => Err(AdapterError::InvalidConfiguration(format!(
                "unsupported Squid-CRM object '{other}' (supported: people, companies)"
            ))),
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::People => "people",
            Self::Companies => "companies",
        }
    }

    fn response_key(self) -> &'static str {
        match self {
            Self::People => "createPerson",
            Self::Companies => "createCompany",
        }
    }

    fn update_response_key(self) -> &'static str {
        match self {
            Self::People => "updatePerson",
            Self::Companies => "updateCompany",
        }
    }

    /// Squid-CRM filter field holding this object's natural key.
    fn natural_key_field(self) -> &'static str {
        match self {
            Self::People => "emails.primaryEmail",
            Self::Companies => "domainName.primaryLinkUrl",
        }
    }

    fn natural_key(self, payload: &Value) -> Option<String> {
        let value = match self {
            Self::People => payload.pointer("/emails/primaryEmail"),
            Self::Companies => payload.pointer("/domainName/primaryLinkUrl"),
        };
        value
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }
}

/// What the adapter did with one record.
enum Write {
    Created(Value),
    Updated(Value),
}

pub struct SquidCrmAdapter {
    base_url: String,
    object: SquidObject,
    headers: HashMap<String, String>,
    client: reqwest::blocking::Client,
    retry_policy: RetryPolicy,
    idempotency_key_prefix: String,
    update_existing: bool,
}

impl SquidCrmAdapter {
    pub fn new(config: &HashMap<String, Value>, auth: AuthMethod) -> Result<Self, AdapterError> {
        let base_url = config
            .get("base_url")
            .and_then(Value::as_str)
            .or_else(|| config.get("url").and_then(Value::as_str))
            .map(|value| value.trim_end_matches('/'))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                AdapterError::InvalidConfiguration(
                    "Missing 'base_url' in Squid-CRM destination config".to_string(),
                )
            })?
            .to_string();

        let object = SquidObject::parse(
            config
                .get("object")
                .and_then(Value::as_str)
                .unwrap_or("people"),
        )?;

        let timeout_secs = config
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 300);
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .map_err(|error| AdapterError::ConnectionError(error.to_string()))?;

        let mut headers = build_headers(&auth)?;
        if let Some(extra) = config.get("extra_headers").and_then(|v| v.as_object()) {
            for (name, value) in extra {
                let value = value.as_str().ok_or_else(|| {
                    AdapterError::InvalidConfiguration(format!(
                        "extra_headers value for '{name}' must be a string"
                    ))
                })?;
                headers.insert(name.clone(), value.to_string());
            }
        }
        let idempotency_key_prefix = config
            .get("idempotency_key_prefix")
            .and_then(Value::as_str)
            .map(sanitize_component)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "pyreverseetl".to_string());
        let update_existing = match config.get("update_existing") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(AdapterError::InvalidConfiguration(
                    "'update_existing' must be true or false".to_string(),
                ))
            }
        };

        Ok(Self {
            base_url,
            object,
            headers,
            client,
            retry_policy: RetryPolicy::default(),
            idempotency_key_prefix,
            update_existing,
        })
    }

    fn idempotency_key(&self, entity_id: &str) -> String {
        let id = sanitize_component(entity_id);
        let id = if id.is_empty() {
            format!(
                "record-{}",
                crate::idempotency::content_hash(&json!(entity_id))
            )
        } else {
            id
        };
        let key = format!(
            "{}:{}:{id}",
            self.idempotency_key_prefix,
            self.object.path()
        );
        key.chars().take(255).collect()
    }

    fn transform_entity(&self, entity: &Entity) -> Result<Value, AdapterError> {
        match self.object {
            SquidObject::People => person_payload(entity),
            SquidObject::Companies => company_payload(entity),
        }
    }

    /// Key for a write whose content may change between runs: the record key
    /// plus a hash of the payload.
    fn content_key(&self, entity_id: &str, payload: &Value) -> String {
        let base = self.idempotency_key(entity_id);
        let hash = crate::idempotency::content_hash(payload);
        let keep = 255usize.saturating_sub(hash.len() + 1);
        format!("{}:{hash}", base.chars().take(keep).collect::<String>())
    }

    fn send(&self, payload: &Value, idempotency_key: &str) -> Result<Value, AdapterError> {
        let url = format!("{}/rest/{}", self.base_url, self.object.path());
        self.request(
            reqwest::Method::POST,
            &url,
            &[],
            Some(payload),
            idempotency_key,
        )
    }

    /// Id of the oldest live record whose natural key equals `value`.
    fn find_existing(
        &self,
        value: &str,
        correlation_id: &str,
    ) -> Result<Option<String>, AdapterError> {
        let url = format!("{}/rest/{}", self.base_url, self.object.path());
        // Squid's filter grammar has no escapes: quote with whichever quote
        // character the value does not contain.
        let quote = match (value.contains('"'), value.contains('\'')) {
            (false, _) => '"',
            (true, false) => '\'',
            (true, true) => {
                return Err(AdapterError::ValidationError(
                    "natural key contains both quote characters and cannot be looked up"
                        .to_string(),
                ))
            }
        };
        let filter = format!(
            "{}[eq]:{quote}{value}{quote}",
            self.object.natural_key_field()
        );
        let query = [
            ("filter", filter),
            ("order_by", "createdAt[AscNullsFirst]".to_string()),
            ("limit", "1".to_string()),
        ];
        let response = self.request(reqwest::Method::GET, &url, &query, None, correlation_id)?;
        Ok(response
            .get("data")
            .and_then(|data| data.get(self.object.path()))
            .and_then(Value::as_array)
            .and_then(|records| records.first())
            .and_then(|record| record.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    fn write(&self, entity_id: &str, payload: &Value) -> Result<Write, AdapterError> {
        if !self.update_existing {
            return self
                .send(payload, &self.idempotency_key(entity_id))
                .map(Write::Created);
        }
        let key = self.content_key(entity_id, payload);
        let existing = match self.object.natural_key(payload) {
            Some(value) => self.find_existing(&value, &key)?,
            None => None,
        };
        match existing {
            Some(id) => {
                let url = format!("{}/rest/{}/{id}", self.base_url, self.object.path());
                self.request(reqwest::Method::PATCH, &url, &[], Some(payload), &key)
                    .map(Write::Updated)
            }
            None => self.send(payload, &key).map(Write::Created),
        }
    }

    fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        query: &[(&str, String)],
        payload: Option<&Value>,
        idempotency_key: &str,
    ) -> Result<Value, AdapterError> {
        self.retry_policy.execute_blocking(|| {
            let mut request = self
                .client
                .request(method.clone(), url)
                .header("Accept", "application/json")
                .header("X-Correlation-Id", idempotency_key)
                .query(query);
            if let Some(payload) = payload {
                request = request
                    .header("Idempotency-Key", idempotency_key)
                    .json(payload);
            }

            for (key, value) in &self.headers {
                request = request.header(key.as_str(), value.as_str());
            }

            let response = request
                .send()
                .map_err(|error| AdapterError::NetworkError(error.to_string()))?;
            let status = response.status();
            let retry_after_ms = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .map(|seconds| (seconds.saturating_mul(1_000)).min(30_000) as u32)
                .unwrap_or(5_000);

            match status.as_u16() {
                200..=299 => response
                    .json::<Value>()
                    .map_err(|error| AdapterError::OperationFailed(error.to_string())),
                401 | 403 => Err(AdapterError::AuthenticationFailed(format!(
                    "Squid rejected credentials: HTTP {status}"
                ))),
                409 => Err(AdapterError::OperationFailed(
                    "Squid idempotency conflict: the key was reused with a different body"
                        .to_string(),
                )),
                429 => Err(AdapterError::RateLimitExceeded { retry_after_ms }),
                500..=599 => Err(AdapterError::ConnectionError(format!(
                    "Squid server error: HTTP {status}"
                ))),
                _ => Err(AdapterError::OperationFailed(format!(
                    "Squid returned HTTP {status}"
                ))),
            }
        })
    }
}

fn build_headers(auth: &AuthMethod) -> Result<HashMap<String, String>, AdapterError> {
    let mut headers = HashMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());

    match auth {
        // Squid-CRM API keys are bearer tokens. Accept the generic ApiKey variant
        // as a bearer credential rather than sending a header Squid-CRM ignores.
        AuthMethod::Bearer { token } | AuthMethod::ApiKey { key: token } => {
            headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        }
        AuthMethod::Basic { username, password } => {
            use base64::Engine;
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
            headers.insert("Authorization".to_string(), format!("Basic {encoded}"));
        }
        AuthMethod::OAuth { .. } => {
            return Err(AdapterError::InvalidConfiguration(
                "Squid destinations use a bearer API key, not OAuth".to_string(),
            ));
        }
        AuthMethod::None => {
            return Err(AdapterError::InvalidConfiguration(
                "Squid destinations require a bearer API key".to_string(),
            ));
        }
    }

    Ok(headers)
}

fn value_for<'a>(entity: &'a Entity, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| {
        entity
            .get_attribute(key)
            .or_else(|| entity.get_trait(key))
            .filter(|value| !value.is_null())
    })
}

fn string_for(entity: &Entity, keys: &[&str]) -> Option<String> {
    value_for(entity, keys)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn nested_string_for(entity: &Entity, object_key: &str, nested_key: &str) -> Option<String> {
    value_for(entity, &[object_key])
        .and_then(Value::as_object)
        .and_then(|object| object.get(nested_key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn person_payload(entity: &Entity) -> Result<Value, AdapterError> {
    let first_name = string_for(entity, &["first_name", "firstName", "given_name"])
        .or_else(|| nested_string_for(entity, "name", "firstName"))
        .unwrap_or_default();
    let last_name = string_for(entity, &["last_name", "lastName", "family_name"])
        .or_else(|| nested_string_for(entity, "name", "lastName"))
        .unwrap_or_default();
    if first_name.is_empty() && last_name.is_empty() {
        return Err(AdapterError::ValidationError(
            "Squid person activation requires first_name or last_name".to_string(),
        ));
    }

    let email = string_for(
        entity,
        &[
            "email",
            "primary_email",
            "primaryEmail",
            "emails.primaryEmail",
        ],
    )
    .or_else(|| nested_string_for(entity, "emails", "primaryEmail"))
    .ok_or_else(|| {
        AdapterError::ValidationError("Squid person activation requires email".to_string())
    })?;

    let mut payload = Map::new();
    payload.insert(
        "name".into(),
        json!({"firstName": first_name, "lastName": last_name}),
    );
    payload.insert("emails".into(), json!({"primaryEmail": email}));

    if let Some(job_title) = string_for(entity, &["job_title", "jobTitle"]) {
        payload.insert("jobTitle".into(), json!(job_title));
    }
    if let Some(phone) = string_for(
        entity,
        &[
            "phone",
            "primary_phone",
            "primaryPhone",
            "phones.primaryPhoneNumber",
        ],
    )
    .or_else(|| nested_string_for(entity, "phones", "primaryPhoneNumber"))
    {
        let mut phones = Map::new();
        phones.insert("primaryPhoneNumber".into(), json!(phone));
        // Without its calling code, WhatsApp cannot use a national number.
        for (ours, theirs) in [
            ("phone_calling_code", "primaryPhoneCallingCode"),
            ("phone_country_code", "primaryPhoneCountryCode"),
        ] {
            if let Some(value) = string_for(entity, &[ours, theirs, &format!("phones.{theirs}")])
                .or_else(|| nested_string_for(entity, "phones", theirs))
            {
                phones.insert(theirs.into(), json!(value));
            }
        }
        payload.insert("phones".into(), Value::Object(phones));
    }
    if let Some(company_id) = string_for(entity, &["company_id", "companyId"]) {
        payload.insert("companyId".into(), json!(company_id));
    }

    Ok(Value::Object(payload))
}

fn company_payload(entity: &Entity) -> Result<Value, AdapterError> {
    let name = string_for(entity, &["name", "company_name", "companyName"]).ok_or_else(|| {
        AdapterError::ValidationError("Squid company activation requires name".to_string())
    })?;
    let mut payload = Map::new();
    payload.insert("name".into(), json!(name));
    if let Some(domain) = string_for(
        entity,
        &["domain", "domain_name", "domainName", "website", "url"],
    ) {
        payload.insert(
            "domainName".into(),
            json!({"primaryLinkLabel": "", "primaryLinkUrl": domain}),
        );
    }
    Ok(Value::Object(payload))
}

fn sanitize_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ':' | '@')
            {
                character
            } else {
                '-'
            }
        })
        .take(120)
        .collect()
}

impl DestinationAdapter for SquidCrmAdapter {
    fn authenticate(&self) -> Result<(), AdapterError> {
        if self.base_url.is_empty() {
            return Err(AdapterError::AuthenticationFailed(
                "No Squid-CRM base_url configured".to_string(),
            ));
        }
        if !self.headers.contains_key("Authorization") {
            return Err(AdapterError::AuthenticationFailed(
                "No Squid-CRM API key configured".to_string(),
            ));
        }
        Ok(())
    }

    fn upsert(
        &self,
        entity: &Entity,
        _mappings: &[FieldMapping],
    ) -> Result<OperationResult, AdapterError> {
        let payload = match self.transform_entity(entity) {
            Ok(payload) => payload,
            Err(error) => {
                return Ok(OperationResult {
                    id: entity.id.clone(),
                    success: false,
                    external_id: None,
                    error_message: Some(error.to_string()),
                });
            }
        };
        match self.write(&entity.id, &payload) {
            Ok(write) => {
                let (response, response_key) = match &write {
                    Write::Created(response) => (response, self.object.response_key()),
                    Write::Updated(response) => (response, self.object.update_response_key()),
                };
                let external_id = response
                    .get("data")
                    .and_then(|data| data.get(response_key))
                    .and_then(|record| record.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Ok(OperationResult {
                    id: entity.id.clone(),
                    success: true,
                    external_id,
                    error_message: None,
                })
            }
            Err(error) => Ok(OperationResult {
                id: entity.id.clone(),
                success: false,
                external_id: None,
                error_message: Some(error.to_string()),
            }),
        }
    }

    fn batch_upsert(
        &self,
        entities: Vec<Entity>,
        mappings: &[FieldMapping],
    ) -> Result<BatchResult, AdapterError> {
        let start = std::time::Instant::now();
        let total = entities.len() as u32;
        let mut successful = 0;
        let mut failed = 0;
        let mut results = Vec::with_capacity(entities.len());

        for entity in entities {
            let result = self.upsert(&entity, mappings)?;
            if result.success {
                successful += 1;
            } else {
                failed += 1;
            }
            results.push(result);
        }

        Ok(BatchResult {
            total,
            successful,
            failed,
            results,
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }

    fn delete(&self, _id: &str) -> Result<(), AdapterError> {
        Err(AdapterError::NotImplemented(
            "Squid activation is create-only; deleting by a warehouse id is unsafe".to_string(),
        ))
    }

    fn get_schema(&self) -> Result<DestinationSchema, AdapterError> {
        let mut fields = HashMap::new();
        match self.object {
            SquidObject::People => {
                fields.insert(
                    "first_name".to_string(),
                    FieldType::String { max_length: None },
                );
                fields.insert(
                    "last_name".to_string(),
                    FieldType::String { max_length: None },
                );
                fields.insert("email".to_string(), FieldType::Email);
                fields.insert("phone".to_string(), FieldType::String { max_length: None });
                fields.insert(
                    "job_title".to_string(),
                    FieldType::String { max_length: None },
                );
                fields.insert(
                    "company_id".to_string(),
                    FieldType::String { max_length: None },
                );
            }
            SquidObject::Companies => {
                fields.insert("name".to_string(), FieldType::String { max_length: None });
                fields.insert("domain".to_string(), FieldType::Url);
            }
        }
        Ok(DestinationSchema {
            fields,
            required_fields: match self.object {
                SquidObject::People => {
                    vec!["first_name".into(), "last_name".into(), "email".into()]
                }
                SquidObject::Companies => vec!["name".into()],
            },
            max_batch_size: 1_000,
        })
    }

    fn name(&self) -> &str {
        "squid-crm"
    }

    fn version(&self) -> &str {
        "0.1.0"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityType;
    use crate::testing::MockHttpServer;
    use serde_json::json;

    fn config(server: &MockHttpServer) -> HashMap<String, Value> {
        let mut config = HashMap::new();
        config.insert("base_url".to_string(), json!(server.base_url));
        config.insert("object".to_string(), json!("people"));
        config
    }

    fn person() -> Entity {
        Entity::new(EntityType::Customer, "email", "row-1")
            .add_attribute("first_name", json!("Ada"))
            .add_attribute("last_name", json!("Lovelace"))
            .add_attribute("email", json!("ada@example.com"))
            .add_attribute("job_title", json!("Engineer"))
            .add_attribute("company_id", json!("00000000-0000-4000-8000-000000000001"))
    }

    #[test]
    fn person_payload_uses_native_squid_shape_and_allowlist() {
        let mut entity = person();
        entity.attributes["secret_unrelated"] = json!("must not be forwarded");
        let server = MockHttpServer::start(201, r#"{"data":{"createPerson":{"id":"squid-1"}}}"#);
        let adapter = SquidCrmAdapter::new(
            &config(&server),
            AuthMethod::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let result = adapter.upsert(&entity, &[]).unwrap();
        assert!(result.success);
        assert_eq!(result.external_id.as_deref(), Some("squid-1"));

        let request = server.last_request().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/rest/people");
        assert_eq!(request.headers["authorization"], "Bearer test-token");
        assert_eq!(
            request.headers["idempotency-key"],
            "pyreverseetl:people:row-1"
        );
        assert_eq!(
            request.headers["x-correlation-id"],
            "pyreverseetl:people:row-1"
        );
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["name"]["firstName"], "Ada");
        assert_eq!(body["name"]["lastName"], "Lovelace");
        assert_eq!(body["emails"]["primaryEmail"], "ada@example.com");
        assert_eq!(body["jobTitle"], "Engineer");
        assert_eq!(body["companyId"], "00000000-0000-4000-8000-000000000001");
        assert!(body.get("secret_unrelated").is_none());
    }

    #[test]
    fn idempotency_key_is_stable_for_retries() {
        let server = MockHttpServer::start(201, r#"{"data":{"createPerson":{"id":"squid-1"}}}"#);
        let adapter = SquidCrmAdapter::new(
            &config(&server),
            AuthMethod::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let entity = person();
        adapter.upsert(&entity, &[]).unwrap();
        adapter.upsert(&entity, &[]).unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers["idempotency-key"],
            requests[1].headers["idempotency-key"]
        );
    }

    #[test]
    fn a_phone_number_keeps_its_calling_code() {
        for entity in [
            person()
                .add_attribute("phone", json!("0170 1234567"))
                .add_attribute("phone_calling_code", json!("+49"))
                .add_attribute("phone_country_code", json!("DE")),
            person().add_attribute(
                "phones",
                json!({"primaryPhoneNumber": "0170 1234567", "primaryPhoneCallingCode": "+49",
                    "primaryPhoneCountryCode": "DE"}),
            ),
        ] {
            let phones = &person_payload(&entity).unwrap()["phones"];
            assert_eq!(
                phones,
                &json!({"primaryPhoneNumber": "0170 1234567", "primaryPhoneCallingCode": "+49",
                    "primaryPhoneCountryCode": "DE"})
            );
        }
        let bare = person().add_attribute("phone", json!("+49170"));
        assert_eq!(
            person_payload(&bare).unwrap()["phones"],
            json!({"primaryPhoneNumber": "+49170"})
        );
    }

    #[test]
    fn missing_email_is_a_validation_error() {
        let server = MockHttpServer::start(201, "{}");
        let adapter = SquidCrmAdapter::new(
            &config(&server),
            AuthMethod::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let entity = Entity::new(EntityType::Customer, "id", "row-1")
            .add_attribute("first_name", json!("Ada"))
            .add_attribute("last_name", json!("Lovelace"));
        let result = adapter.upsert(&entity, &[]).unwrap();
        assert!(!result.success);
        assert!(result.error_message.unwrap().contains("requires email"));
    }

    #[test]
    fn conflict_is_not_retried() {
        let server = MockHttpServer::start(409, r#"{"messages":["conflict"]}"#);
        let adapter = SquidCrmAdapter::new(
            &config(&server),
            AuthMethod::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let result = adapter.upsert(&person(), &[]).unwrap();
        assert!(!result.success);
        assert!(result
            .error_message
            .unwrap()
            .contains("idempotency conflict"));
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn companies_use_the_company_endpoint_and_payload() {
        let server = MockHttpServer::start(201, r#"{"data":{"createCompany":{"id":"company-1"}}}"#);
        let mut cfg = config(&server);
        cfg.insert("object".to_string(), json!("company"));
        let adapter = SquidCrmAdapter::new(
            &cfg,
            AuthMethod::ApiKey {
                key: "api-key".to_string(),
            },
        )
        .unwrap();
        let entity = Entity::new(EntityType::Company, "id", "company-row")
            .add_attribute("name", json!("Acme"))
            .add_attribute("domain", json!("https://acme.example"));
        let result = adapter.upsert(&entity, &[]).unwrap();
        assert!(result.success);
        assert_eq!(result.external_id.as_deref(), Some("company-1"));
        let request = server.last_request().unwrap();
        assert_eq!(request.path, "/rest/companies");
        assert_eq!(request.headers["authorization"], "Bearer api-key");
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["name"], "Acme");
        assert_eq!(body["domainName"]["primaryLinkUrl"], "https://acme.example");
    }

    fn updating(server: &MockHttpServer) -> SquidCrmAdapter {
        let mut cfg = config(server);
        cfg.insert("update_existing".to_string(), json!(true));
        SquidCrmAdapter::new(
            &cfg,
            AuthMethod::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap()
    }

    #[test]
    fn update_existing_patches_the_matching_person() {
        let server = MockHttpServer::start_sequence(vec![
            (
                200,
                r#"{"data":{"people":[{"id":"squid-7"}]},"totalCount":1}"#.to_string(),
            ),
            (
                200,
                r#"{"data":{"updatePerson":{"id":"squid-7"}}}"#.to_string(),
            ),
        ]);
        let result = updating(&server).upsert(&person(), &[]).unwrap();
        assert!(result.success, "{:?}", result.error_message);
        assert_eq!(result.external_id.as_deref(), Some("squid-7"));

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert!(
            requests[0].path.starts_with("/rest/people?"),
            "{}",
            requests[0].path
        );
        assert!(
            requests[0]
                .path
                .contains("emails.primaryEmail%5Beq%5D%3A%22ada%40example.com%22"),
            "{}",
            requests[0].path
        );
        assert!(!requests[0].headers.contains_key("idempotency-key"));
        assert_eq!(requests[1].method, "PATCH");
        assert_eq!(requests[1].path, "/rest/people/squid-7");
        let key = &requests[1].headers["idempotency-key"];
        assert!(key.starts_with("pyreverseetl:people:row-1:"), "{key}");
        let body: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(body["jobTitle"], "Engineer");
    }

    #[test]
    fn update_existing_creates_when_nothing_matches() {
        let server = MockHttpServer::start_sequence(vec![
            (200, r#"{"data":{"people":[]},"totalCount":0}"#.to_string()),
            (
                201,
                r#"{"data":{"createPerson":{"id":"squid-8"}}}"#.to_string(),
            ),
        ]);
        let result = updating(&server).upsert(&person(), &[]).unwrap();
        assert!(result.success, "{:?}", result.error_message);
        assert_eq!(result.external_id.as_deref(), Some("squid-8"));
        let requests = server.requests();
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/rest/people");
    }

    #[test]
    fn update_keys_change_with_content_and_repeat_for_retries() {
        let server = MockHttpServer::start_sequence(vec![(
            200,
            r#"{"data":{"people":[]},"totalCount":0}"#.to_string(),
        )]);
        let adapter = updating(&server);
        let original = person_payload(&person()).unwrap();
        let changed =
            person_payload(&person().add_attribute("job_title", json!("Director"))).unwrap();
        assert_eq!(
            adapter.content_key("row-1", &original),
            adapter.content_key("row-1", &original)
        );
        assert_ne!(
            adapter.content_key("row-1", &original),
            adapter.content_key("row-1", &changed)
        );
    }

    #[test]
    fn company_without_domain_is_created_without_lookup() {
        let server = MockHttpServer::start(201, r#"{"data":{"createCompany":{"id":"c-1"}}}"#);
        let mut cfg = config(&server);
        cfg.insert("object".to_string(), json!("companies"));
        cfg.insert("update_existing".to_string(), json!(true));
        let adapter = SquidCrmAdapter::new(
            &cfg,
            AuthMethod::Bearer {
                token: "t".to_string(),
            },
        )
        .unwrap();
        let entity =
            Entity::new(EntityType::Company, "id", "c-row").add_attribute("name", json!("Acme"));
        assert!(adapter.upsert(&entity, &[]).unwrap().success);
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
    }

    #[test]
    fn update_existing_must_be_a_boolean() {
        let server = MockHttpServer::start(201, "{}");
        let mut cfg = config(&server);
        cfg.insert("update_existing".to_string(), json!("yes"));
        let error = SquidCrmAdapter::new(
            &cfg,
            AuthMethod::Bearer {
                token: "t".to_string(),
            },
        )
        .err()
        .expect("rejected");
        assert!(error.to_string().contains("update_existing"));
    }

    #[test]
    fn no_auth_is_rejected_for_squid() {
        let server = MockHttpServer::start(201, "{}");
        let error = SquidCrmAdapter::new(&config(&server), AuthMethod::None)
            .err()
            .expect("rejected");
        assert!(error.to_string().contains("bearer API key"));
    }
}
