//! A JSON feed over HTTP: another application's data through its API instead
//! of its database.
//!
//! The feed answers `GET <url>?limit=<n>&after=<cursor>` with
//!
//! ```json
//! {"items": [{"id": "..."}], "cursor": "where to go on from", "more": true}
//! ```
//!
//! `after` is left out the first time. The cursor means nothing here: it is
//! only given back. PyOutreach's `/v1/message-outcomes` and PyCustomerHub's
//! `/audiences/changes` answer this way.

use std::time::Duration;

use serde_json::Value;

use super::{Record, RecordMetadata, RecordOperation};

const PAGE: u64 = 500;
const TRIES: u32 = 4;

#[derive(Clone)]
pub struct ApiConfig {
    pub url: String,
    /// Sent as `Authorization: Bearer`.
    pub token: Option<String>,
    /// The field that names an item. Default `id`.
    pub id_field: String,
    /// Sent with every request, as given.
    pub extra_headers: Vec<(String, String)>,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiConfig")
            .field("url", &self.name())
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

impl ApiConfig {
    pub fn new(url: &str, token: Option<String>) -> crate::Result<Self> {
        let parsed = url::Url::parse(url)
            .map_err(|e| crate::Error::ConfigError(format!("invalid api url: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(crate::Error::ConfigError(
                "api url must be http or https".to_string(),
            ));
        }
        Ok(Self {
            url: url.to_string(),
            token,
            id_field: "id".to_string(),
            extra_headers: Vec::new(),
        })
    }

    /// The address without credentials, for logs, lineage and stored cursors.
    /// The query stays: it often says whose data it is.
    pub fn name(&self) -> String {
        match url::Url::parse(&self.url) {
            Ok(mut url) => {
                let _ = url.set_password(None);
                let _ = url.set_username("");
                url.to_string()
            }
            Err(_) => "invalid".to_string(),
        }
    }
}

/// Everything after `after`, and where the next read goes on. The cursor stays
/// `None` if the feed gave none.
pub async fn read_feed(
    config: &ApiConfig,
    after: Option<String>,
    limit: Option<u64>,
) -> crate::Result<(Vec<Record>, Option<String>)> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        // A redirect would carry the token to another place.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| crate::Error::ConnectorError(e.to_string()))?;
    let mut records = Vec::new();
    let mut cursor = after;
    loop {
        let left = limit.map_or(PAGE, |l| l.saturating_sub(records.len() as u64).min(PAGE));
        if left == 0 {
            break;
        }
        let page = fetch(&client, config, cursor.as_deref(), left).await?;
        let items = page
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| crate::Error::ConnectorError("the api answered no 'items'".into()))?;
        let received_at = chrono::Utc::now().to_rfc3339();
        for item in items {
            let id = match item.get(&config.id_field) {
                Some(Value::String(id)) if !id.is_empty() => id.clone(),
                Some(Value::Number(id)) => id.to_string(),
                _ => {
                    return Err(crate::Error::ConnectorError(format!(
                        "an item of the api has no '{}'",
                        config.id_field
                    )))
                }
            };
            records.push(Record {
                id,
                data: item.clone(),
                metadata: RecordMetadata {
                    source: "api".to_string(),
                    source_timestamp: None,
                    received_at: received_at.clone(),
                    operation: RecordOperation::Upsert,
                },
            });
        }
        let next = page
            .get("cursor")
            .and_then(Value::as_str)
            .map(str::to_string);
        let moved = next.is_some() && next != cursor;
        if next.is_some() {
            cursor = next;
        }
        let more = page.get("more").and_then(Value::as_bool).unwrap_or(false);
        if !more {
            break;
        }
        if !moved {
            return Err(crate::Error::ConnectorError(
                "the api says there is more, but gives the same cursor".to_string(),
            ));
        }
    }
    Ok((records, cursor))
}

async fn fetch(
    client: &reqwest::Client,
    config: &ApiConfig,
    after: Option<&str>,
    limit: u64,
) -> crate::Result<Value> {
    let mut last = String::new();
    for attempt in 0..TRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
        }
        let mut request = client
            .get(&config.url)
            .query(&[("limit", limit.to_string())]);
        if let Some(after) = after {
            request = request.query(&[("after", after)]);
        }
        if let Some(token) = &config.token {
            request = request.bearer_auth(token);
        }
        for (name, value) in &config.extra_headers {
            request = request.header(name, value);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return response.json().await.map_err(|e| {
                        crate::Error::ConnectorError(format!(
                            "the api answered no JSON: {}",
                            e.without_url()
                        ))
                    });
                }
                last = format!("HTTP {status}");
                if !status.is_server_error() && status.as_u16() != 429 {
                    break;
                }
            }
            Err(e) => last = e.without_url().to_string(),
        }
    }
    Err(crate::Error::ConnectorError(format!(
        "could not read {}: {last}",
        config.name()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::MockHttpServer;

    fn config(server: &MockHttpServer) -> ApiConfig {
        ApiConfig::new(
            &format!("{}/feed?tenant_id=t", server.base_url),
            Some("secret".into()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn reads_every_page_and_says_where_to_go_on() {
        let server = MockHttpServer::start_sequence(vec![
            (503, "".into()),
            (
                200,
                r#"{"items":[{"id":"a"},{"id":2}],"cursor":"c1","more":true}"#.into(),
            ),
            (
                200,
                r#"{"items":[{"id":"b"}],"cursor":"c 2","more":false}"#.into(),
            ),
        ]);
        let (records, cursor) = read_feed(&config(&server), Some("c0".into()), None)
            .await
            .unwrap();
        let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["a", "2", "b"]);
        assert_eq!(cursor.as_deref(), Some("c 2"));
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].path, "/feed?tenant_id=t&limit=500&after=c0");
        assert_eq!(requests[2].path, "/feed?tenant_id=t&limit=500&after=c1");
        assert_eq!(requests[2].headers["authorization"], "Bearer secret");
    }

    #[tokio::test]
    async fn a_feed_that_goes_in_circles_or_refuses_is_an_error() {
        let server = MockHttpServer::start(200, r#"{"items":[],"cursor":"c0","more":true}"#);
        assert!(read_feed(&config(&server), Some("c0".into()), None)
            .await
            .is_err());
        let server = MockHttpServer::start(401, "{}");
        let error = read_feed(&config(&server), None, None).await.unwrap_err();
        assert!(error.to_string().contains("401"), "{error}");
        assert_eq!(server.requests().len(), 1, "a refusal is not tried again");
        assert!(!format!("{:?}", config(&server)).contains("secret"));
    }
}
