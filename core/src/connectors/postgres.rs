// PostgreSQL Connector Implementation
// Real reads and writes over a live PostgreSQL connection via sqlx.
// Supports: Read, Write, Schema Detection, Incremental Reads, Batch Operations, Upsert

use crate::connectors::sql_value::{decimal_to_json, unreadable_column};
use crate::connectors::{
    Capability, ConnectionTest, DestinationConnector, Record, Schema, SourceConnector,
};
use async_trait::async_trait;
#[cfg(test)]
use serde_json::json;
use serde_json::{Map, Value};
use sqlx::postgres::{PgColumn, PgPoolOptions, PgRow, PgTypeKind};
use sqlx::PgPool;
use sqlx::{Column, Executor, Row, SqlSafeStr, Statement, TypeInfo};
use std::collections::HashMap;
use tokio::sync::OnceCell;

#[derive(Debug, Clone)]
pub struct PostgreSQLConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub password: String,
    /// Table this connector reads from / writes to.
    pub table: String,
    /// Column used for `read_incremental`. Reads honestly fail if this isn't
    /// configured, rather than fabricating rows.
    pub incremental_column: Option<String>,
    /// Column used to upsert (`ON CONFLICT (key) DO UPDATE`) on write. Without
    /// it, writes are plain `INSERT`.
    pub upsert_key: Option<String>,
}

impl PostgreSQLConfig {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        database: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            database: database.into(),
            username: username.into(),
            password: password.into(),
            table: table.into(),
            incremental_column: None,
            upsert_key: None,
        }
    }

    pub fn with_incremental_column(mut self, column: impl Into<String>) -> Self {
        self.incremental_column = Some(column.into());
        self
    }

    pub fn with_upsert_key(mut self, column: impl Into<String>) -> Self {
        self.upsert_key = Some(column.into());
        self
    }

    pub fn connection_string(&self) -> String {
        format!(
            "postgresql://{}:{}@{}:{}/{}",
            self.username, self.password, self.host, self.port, self.database
        )
    }

    /// Validate every identifier this config feeds into generated SQL. The
    /// table name and the optional incremental/upsert column names are
    /// interpolated directly into query strings (SQL can't bind identifiers
    /// as parameters), so they must match [`validate_sql_identifier`] before
    /// any query is built.
    fn validate_identifiers(&self) -> crate::Result<()> {
        crate::connectors::validate_sql_identifier(&self.table)?;
        if let Some(col) = &self.incremental_column {
            crate::connectors::validate_sql_identifier(col)?;
        }
        if let Some(key) = &self.upsert_key {
            crate::connectors::validate_sql_identifier(key)?;
        }
        Ok(())
    }
}

/// Convert a JSON value into something we can bind as a SQL parameter,
/// skipping `null` (the column keeps its default/NULL rather than us having to
/// guess a Postgres type for an untyped null parameter).
fn json_to_column_value(value: &Value) -> Option<ColumnValue> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(ColumnValue::Bool(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(ColumnValue::I64(i))
            } else if n.is_u64() {
                // Too big for a signed 64-bit parameter; a float would round it.
                Some(ColumnValue::Text(n.to_string()))
            } else {
                Some(ColumnValue::F64(n.as_f64().unwrap_or_default()))
            }
        }
        Value::String(s) => Some(ColumnValue::Text(s.clone())),
        other => Some(ColumnValue::Json(other.clone())),
    }
}

enum ColumnValue {
    /// JSON null, written as SQL NULL so an upsert clears the old value.
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Text(String),
    Json(Value),
}

/// Quote an identifier that came from the database itself.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// How to select one column so that [`pg_row_to_json`] can read it. Types with
/// no native decoding there are converted by Postgres: arrays to JSON, and
/// everything else (NUMERIC, UUID, DATE, enums, ...) to its text form.
fn select_expression(column: &PgColumn) -> String {
    let name = quote_ident(column.name());
    let info = column.type_info();
    match info.name() {
        "INT2" | "INT4" | "INT8" | "FLOAT4" | "FLOAT8" | "BOOL" | "JSON" | "JSONB"
        | "TIMESTAMP" | "TIMESTAMPTZ" | "TEXT" | "VARCHAR" | "CHAR" | "NAME" => {
            format!("src.{name}")
        }
        _ if matches!(info.kind(), PgTypeKind::Array(_)) => {
            format!("to_jsonb(src.{name}) AS {name}")
        }
        _ => format!("src.{name}::text AS {name}"),
    }
}

/// Generic Postgres row -> JSON object mapping so this connector can work
/// against any table without compile-time knowledge of its schema. `columns`
/// are the table's own columns, in the same order as the row's.
fn pg_row_to_json(row: &PgRow, columns: &[PgColumn]) -> crate::Result<Value> {
    let mut map = Map::new();
    for (i, column) in columns.iter().enumerate() {
        let type_name = column.type_info().name();
        let value = pg_value_to_json(row, i, type_name)
            .map_err(|e| unreadable_column(column.name(), type_name, e))?;
        map.insert(column.name().to_string(), value.unwrap_or(Value::Null));
    }
    Ok(Value::Object(map))
}

fn pg_value_to_json(row: &PgRow, i: usize, type_name: &str) -> sqlx::Result<Option<Value>> {
    Ok(match type_name {
        "INT2" => row.try_get::<Option<i16>, _>(i)?.map(Value::from),
        "INT4" => row.try_get::<Option<i32>, _>(i)?.map(Value::from),
        "INT8" => row.try_get::<Option<i64>, _>(i)?.map(Value::from),
        "FLOAT4" => row.try_get::<Option<f32>, _>(i)?.map(Value::from),
        "FLOAT8" => row.try_get::<Option<f64>, _>(i)?.map(Value::from),
        "BOOL" => row.try_get::<Option<bool>, _>(i)?.map(Value::from),
        "NUMERIC" => row
            .try_get::<Option<String>, _>(i)?
            .map(|v| decimal_to_json(&v)),
        // Without a time zone the value is taken to be UTC, as the MySQL
        // connector does for DATETIME.
        "TIMESTAMP" => match row.try_get::<Option<chrono::NaiveDateTime>, _>(i) {
            Ok(v) => v.map(|v| Value::from(v.and_utc().to_rfc3339())),
            Err(e) => Some(infinite_timestamp(row, i).ok_or(e)?),
        },
        "TIMESTAMPTZ" => match row.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>(i) {
            Ok(v) => v.map(|v| Value::from(v.to_rfc3339())),
            Err(e) => Some(infinite_timestamp(row, i).ok_or(e)?),
        },
        // JSON columns, and arrays converted by `select_expression`.
        _ if matches!(row.column(i).type_info().name(), "JSON" | "JSONB") => {
            row.try_get::<Option<Value>, _>(i)?
        }
        _ => row.try_get::<Option<String>, _>(i)?.map(Value::from),
    })
}

/// Postgres stores `infinity` and `-infinity` timestamps as the largest and
/// smallest 64-bit integers.
fn infinite_timestamp(row: &PgRow, i: usize) -> Option<Value> {
    match row.try_get_unchecked::<i64, _>(i) {
        Ok(i64::MAX) => Some(Value::from("infinity")),
        Ok(i64::MIN) => Some(Value::from("-infinity")),
        _ => None,
    }
}

/// A destination column's type, as needed to write text values into it.
struct PgTarget {
    /// Schema-qualified, quoted name from the system catalog.
    cast: String,
    /// `pg_type.typcategory`: 'S' for strings, 'A' for arrays, ...
    category: String,
    is_json: bool,
}

/// A JSON array as a Postgres array literal, e.g. `{"a",NULL}`.
fn array_literal(items: &[Value]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|item| match item {
            Value::Null => "NULL".to_string(),
            Value::Array(inner) => array_literal(inner),
            other => {
                let text = match other {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
            }
        })
        .collect();
    format!("{{{}}}", items.join(","))
}

pub struct PostgreSQLConnector {
    config: PostgreSQLConfig,
    pool: OnceCell<PgPool>,
}

impl PostgreSQLConnector {
    pub fn new(config: PostgreSQLConfig) -> Self {
        Self {
            config,
            pool: OnceCell::new(),
        }
    }

    pub fn connection_string(&self) -> String {
        self.config.connection_string()
    }

    async fn pool(&self) -> crate::Result<&PgPool> {
        // Validate the config's SQL identifiers before any connection is used:
        // every read/write method below goes through here before building a
        // query, so this is the single choke point that keeps an unvalidated
        // table/column name from ever reaching `format!`-built SQL.
        self.config.validate_identifiers()?;
        self.pool
            .get_or_try_init(|| async {
                PgPoolOptions::new()
                    .max_connections(5)
                    .connect(&self.config.connection_string())
                    .await
                    .map_err(|e| {
                        crate::Error::ConnectorError(format!("PostgreSQL connect failed: {e}"))
                    })
            })
            .await
    }

    /// Look up a column's `information_schema.columns.data_type` so callers can
    /// cast an incoming text parameter to the right type before comparing it
    /// against that column (see `read_incremental`).
    async fn column_pg_type(&self, column: &str, pool: &PgPool) -> crate::Result<String> {
        let row = sqlx::query(
            "SELECT data_type FROM information_schema.columns WHERE table_name = $1 AND column_name = $2",
        )
        .bind(&self.config.table)
        .bind(column)
        .fetch_optional(pool)
        .await
        .map_err(|e| crate::Error::ConnectorError(format!("column type lookup failed: {e}")))?;
        Ok(row
            .and_then(|r| r.try_get::<String, _>("data_type").ok())
            .unwrap_or_else(|| "text".to_string()))
    }

    /// The table's columns, and the select list that reads them without loss.
    async fn source_columns(&self, pool: &PgPool) -> crate::Result<(Vec<PgColumn>, String)> {
        let query = format!("SELECT * FROM \"{}\"", self.config.table);
        let statement = pool
            .prepare(sqlx::AssertSqlSafe(query).into_sql_str())
            .await
            .map_err(|e| crate::Error::ConnectorError(format!("reading columns failed: {e}")))?;
        let columns = statement.columns().to_vec();
        let list = columns
            .iter()
            .map(select_expression)
            .collect::<Vec<_>>()
            .join(", ");
        Ok((columns, list))
    }

    /// The destination table's column types, by column name.
    async fn target_columns(&self, pool: &PgPool) -> crate::Result<HashMap<String, PgTarget>> {
        let rows = sqlx::query(
            "SELECT a.attname::text, quote_ident(n.nspname) || '.' || quote_ident(t.typname), \
                    t.typcategory::text, t.typname IN ('json', 'jsonb') \
             FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped",
        )
        .bind(quote_ident(&self.config.table))
        .fetch_all(pool)
        .await
        .map_err(|e| crate::Error::ConnectorError(format!("column type lookup failed: {e}")))?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    PgTarget {
                        cast: row.try_get(1)?,
                        category: row.try_get(2)?,
                        is_json: row.try_get(3)?,
                    },
                ))
            })
            .collect::<sqlx::Result<_>>()
            .map_err(|e| crate::Error::ConnectorError(format!("column type lookup failed: {e}")))
    }

    fn records_from_rows(
        &self,
        rows: &[PgRow],
        columns: &[PgColumn],
    ) -> crate::Result<Vec<Record>> {
        rows.iter()
            .map(|row| self.record_from_row(row, columns))
            .collect()
    }

    fn record_from_row(&self, row: &PgRow, columns: &[PgColumn]) -> crate::Result<Record> {
        let data = pg_row_to_json(row, columns)?;
        let id = data
            .get("id")
            .map(|v| v.to_string().trim_matches('"').to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        Ok(Record {
            id,
            data,
            metadata: crate::connectors::RecordMetadata {
                source: "postgres".to_string(),
                source_timestamp: None,
                received_at: chrono::Utc::now().to_rfc3339(),
                operation: crate::connectors::RecordOperation::Insert,
            },
        })
    }
}

#[async_trait]
impl SourceConnector for PostgreSQLConnector {
    fn name(&self) -> &str {
        "PostgreSQL"
    }

    fn description(&self) -> &str {
        "Read data from PostgreSQL databases"
    }

    async fn test_connection(&self) -> crate::Result<ConnectionTest> {
        match self.pool().await {
            Ok(pool) => match sqlx::query("SELECT 1").execute(pool).await {
                Ok(_) => Ok(ConnectionTest::success("PostgreSQL connection successful")),
                Err(e) => Ok(ConnectionTest::failure(
                    "PostgreSQL connection failed",
                    Some(e.to_string()),
                )),
            },
            Err(e) => Ok(ConnectionTest::failure(
                "PostgreSQL connection failed",
                Some(e.to_string()),
            )),
        }
    }

    async fn detect_schema(&self) -> crate::Result<Schema> {
        let pool = self.pool().await?;
        let rows = sqlx::query(
            "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
             WHERE table_name = $1 ORDER BY ordinal_position",
        )
        .bind(&self.config.table)
        .fetch_all(pool)
        .await
        .map_err(|e| crate::Error::ConnectorError(format!("schema detection failed: {e}")))?;

        let fields = rows
            .iter()
            .map(|row| {
                let name: String = row.try_get("column_name").unwrap_or_default();
                let data_type: String = row.try_get("data_type").unwrap_or_default();
                let is_nullable: String = row
                    .try_get("is_nullable")
                    .unwrap_or_else(|_| "YES".to_string());
                crate::connectors::Field {
                    name,
                    field_type: data_type,
                    required: is_nullable == "NO",
                    description: None,
                }
            })
            .collect();

        Ok(Schema {
            fields,
            sample_records: Vec::new(),
        })
    }

    async fn read_all(&self) -> crate::Result<Vec<Record>> {
        let pool = self.pool().await?;
        let (columns, list) = self.source_columns(pool).await?;
        let query = format!("SELECT {list} FROM \"{}\" AS src", self.config.table);
        let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .fetch_all(pool)
            .await
            .map_err(|e| crate::Error::ConnectorError(format!("read_all failed: {e}")))?;
        self.records_from_rows(&rows, &columns)
    }

    async fn read_batch(&self, offset: u64, limit: u64) -> crate::Result<Vec<Record>> {
        let pool = self.pool().await?;
        let (columns, list) = self.source_columns(pool).await?;
        let query = format!(
            "SELECT {list} FROM \"{}\" AS src LIMIT $1 OFFSET $2",
            self.config.table
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(pool)
            .await
            .map_err(|e| crate::Error::ConnectorError(format!("read_batch failed: {e}")))?;
        self.records_from_rows(&rows, &columns)
    }

    async fn read_incremental(&self, last_value: &str) -> crate::Result<Vec<Record>> {
        let column = self.config.incremental_column.as_ref().ok_or_else(|| {
            crate::Error::ConfigError(
                "read_incremental requires PostgreSQLConfig.incremental_column to be set"
                    .to_string(),
            )
        })?;
        let pool = self.pool().await?;

        // `last_value` always arrives as text, but the incremental column can be
        // any type (integer id, timestamp, etc). sqlx binds `&str` as a TEXT
        // parameter, and Postgres won't implicitly compare `integer > text` --
        // so cast the *parameter* to the column's real type in the query. The
        // cast keyword comes from a fixed whitelist (never interpolated from
        // user input) so this stays injection-safe despite being string-built SQL.
        let pg_type = self.column_pg_type(column, pool).await?;
        let cast = match pg_type.as_str() {
            "integer" | "smallint" => "::integer",
            "bigint" => "::bigint",
            "numeric" => "::numeric",
            "real" | "double precision" => "::double precision",
            "timestamp without time zone" | "timestamp with time zone" => "::timestamptz",
            "date" => "::date",
            _ => "::text",
        };

        // `src.` makes both refer to the table's column, not to the text form
        // of it that the select list may give the same name.
        let (columns, list) = self.source_columns(pool).await?;
        let query = format!(
            "SELECT {list} FROM \"{}\" AS src WHERE src.\"{}\" > $1{cast} ORDER BY src.\"{}\"",
            self.config.table, column, column
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
            .bind(last_value)
            .fetch_all(pool)
            .await
            .map_err(|e| crate::Error::ConnectorError(format!("read_incremental failed: {e}")))?;
        self.records_from_rows(&rows, &columns)
    }

    fn capabilities(&self) -> Vec<Capability> {
        let mut caps = vec![
            Capability::Read,
            Capability::SchemaDetection,
            Capability::Batch,
        ];
        if self.config.incremental_column.is_some() {
            caps.push(Capability::IncrementalRead);
        }
        caps
    }
}

#[async_trait]
impl DestinationConnector for PostgreSQLConnector {
    fn name(&self) -> &str {
        "PostgreSQL"
    }

    fn description(&self) -> &str {
        "Write data to PostgreSQL databases"
    }

    async fn test_connection(&self) -> crate::Result<ConnectionTest> {
        SourceConnector::test_connection(self).await
    }

    async fn write_record(&self, record: &Record) -> crate::Result<()> {
        self.write_batch(std::slice::from_ref(record)).await?;
        Ok(())
    }

    async fn write_batch(&self, records: &[Record]) -> crate::Result<usize> {
        let pool = self.pool().await?;
        let mut written = 0usize;
        let targets = self.target_columns(pool).await?;
        // One transaction for the batch: a row that fails leaves none of the
        // batch written, instead of an unknown prefix of it.
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| crate::Error::ConnectorError(format!("write failed: {e}")))?;

        for record in records {
            let obj = match record.data.as_object() {
                Some(obj) => obj,
                None => continue,
            };

            let columns: Vec<(&String, ColumnValue)> = obj
                .iter()
                .filter_map(|(k, v)| {
                    let value = match (v, targets.get(k)) {
                        (Value::Array(items), Some(t)) if t.category == "A" => {
                            Some(ColumnValue::Text(array_literal(items)))
                        }
                        (Value::Null, _) => Some(ColumnValue::Null),
                        _ => json_to_column_value(v),
                    };
                    value.map(|cv| (k, cv))
                })
                .collect();
            if columns.is_empty() {
                continue;
            }
            // Column names come from record keys, i.e. from source data, and
            // are interpolated into the INSERT. Validate them like the
            // configured identifiers so a key such as `a"); DROP ...` can
            // never reach the SQL text.
            for (column, _) in &columns {
                crate::connectors::validate_sql_identifier(column)?;
            }

            let col_list = columns
                .iter()
                .map(|(c, _)| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            // Postgres won't turn a text parameter into a uuid, date, numeric,
            // enum or array by itself, so cast it to the column's own type.
            // NULL is written into the SQL text (it has no type to bind as),
            // so parameters are numbered over the other columns only.
            let mut param = 0;
            let placeholders = columns
                .iter()
                .map(|(c, value)| {
                    if matches!(value, ColumnValue::Null) {
                        return "NULL".to_string();
                    }
                    param += 1;
                    match (value, targets.get(*c)) {
                        (ColumnValue::Text(_), Some(t)) if t.category != "S" && !t.is_json => {
                            format!("${param}::text::{}", t.cast)
                        }
                        _ => format!("${param}"),
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");

            let mut query = format!(
                "INSERT INTO \"{}\" ({}) VALUES ({})",
                self.config.table, col_list, placeholders
            );

            if let Some(key) = &self.config.upsert_key {
                let updates = columns
                    .iter()
                    .filter(|(c, _)| *c != key)
                    .map(|(c, _)| format!("\"{c}\" = EXCLUDED.\"{c}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                if updates.is_empty() {
                    query.push_str(&format!(" ON CONFLICT (\"{key}\") DO NOTHING"));
                } else {
                    query.push_str(&format!(" ON CONFLICT (\"{key}\") DO UPDATE SET {updates}"));
                }
            }

            let mut q = sqlx::query(sqlx::AssertSqlSafe(query.as_str()));
            for (_, value) in &columns {
                q = match value {
                    ColumnValue::Null => q,
                    ColumnValue::Bool(b) => q.bind(*b),
                    ColumnValue::I64(i) => q.bind(*i),
                    ColumnValue::F64(f) => q.bind(*f),
                    ColumnValue::Text(s) => q.bind(s.clone()),
                    ColumnValue::Json(j) => q.bind(j.clone()),
                };
            }

            q.execute(&mut *tx)
                .await
                .map_err(|e| crate::Error::ConnectorError(format!("write failed: {e}")))?;
            written += 1;
        }

        tx.commit()
            .await
            .map_err(|e| crate::Error::ConnectorError(format!("write failed: {e}")))?;
        Ok(written)
    }

    async fn validate_records(&self, records: &[Record]) -> crate::Result<()> {
        for record in records {
            if !record.data.is_object() {
                return Err(crate::Error::ConfigError(format!(
                    "record {} is not a JSON object and cannot be written to a SQL table",
                    record.id
                )));
            }
        }
        Ok(())
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability::Write, Capability::Batch]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> PostgreSQLConfig {
        PostgreSQLConfig::new("localhost", 5432, "testdb", "user", "pass", "customers")
    }

    #[test]
    fn connection_string_format() {
        let config = test_config();
        let conn_str = config.connection_string();
        assert!(conn_str.contains("postgresql://"));
        assert!(conn_str.contains("user:pass@localhost:5432/testdb"));
    }

    #[test]
    fn json_to_column_value_skips_null() {
        assert!(json_to_column_value(&json!(null)).is_none());
        assert!(matches!(
            json_to_column_value(&json!(5)),
            Some(ColumnValue::I64(5))
        ));
        assert!(matches!(
            json_to_column_value(&json!(5.5)),
            Some(ColumnValue::F64(_))
        ));
        assert!(matches!(
            json_to_column_value(&json!(true)),
            Some(ColumnValue::Bool(true))
        ));
        assert!(matches!(
            json_to_column_value(&json!("x")),
            Some(ColumnValue::Text(_))
        ));
    }

    #[test]
    fn config_builders_set_optional_fields() {
        let config = test_config()
            .with_incremental_column("updated_at")
            .with_upsert_key("id");
        assert_eq!(config.incremental_column.as_deref(), Some("updated_at"));
        assert_eq!(config.upsert_key.as_deref(), Some("id"));
    }

    #[tokio::test]
    async fn capabilities_reflect_incremental_configuration() {
        let connector = PostgreSQLConnector::new(test_config());
        assert!(!SourceConnector::capabilities(&connector).contains(&Capability::IncrementalRead));

        let connector =
            PostgreSQLConnector::new(test_config().with_incremental_column("updated_at"));
        assert!(SourceConnector::capabilities(&connector).contains(&Capability::IncrementalRead));
    }

    // -- Real, Docker-backed round-trip tests -----------------------------
    #[test]
    fn array_literal_quotes_and_nests() {
        let items = [json!("a,b"), json!("q\"u\\o"), Value::Null, json!("NULL")];
        assert_eq!(array_literal(&items), r#"{"a,b","q\"u\\o",NULL,"NULL"}"#);
        assert_eq!(
            array_literal(&[json!([1, 2]), json!([3, 4])]),
            r#"{{"1","2"},{"3","4"}}"#
        );
        assert_eq!(array_literal(&[]), "{}");
    }

    // These require a live PostgreSQL instance and are gated behind `#[ignore]`
    // so `cargo test` stays hermetic by default. Run them explicitly with a
    // real database, e.g.:
    //
    //   docker run --rm -d -p 5439:5432 -e POSTGRES_PASSWORD=postgres \
    //       -e POSTGRES_DB=pyreverseetl_test --name pyreverseetl-pg-test postgres:16
    //   PYREVERSEETL_TEST_PG_PORT=5439 cargo test -p pyreverseetl-core \
    //       --lib connectors::postgres -- --ignored

    fn docker_test_config(table: &str) -> PostgreSQLConfig {
        let port: u16 = std::env::var("PYREVERSEETL_TEST_PG_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(5439);
        PostgreSQLConfig::new(
            "127.0.0.1",
            port,
            "pyreverseetl_test",
            "postgres",
            "postgres",
            table,
        )
        .with_upsert_key("id")
    }

    #[tokio::test]
    #[ignore]
    async fn real_postgres_write_then_read_round_trip() {
        let config = docker_test_config("lineage_test_customers");
        let connector = PostgreSQLConnector::new(config.clone());
        let pool = connector.pool().await.expect("connect to test postgres");

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE IF NOT EXISTS \"{}\" (id INT PRIMARY KEY, name TEXT, ltv DOUBLE PRECISION)",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM \"{}\"",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();

        let records: Vec<Record> = (0..5)
            .map(|i| Record {
                id: i.to_string(),
                data: json!({"id": i, "name": format!("Customer {i}"), "ltv": (i as f64) * 100.5}),
                metadata: crate::connectors::RecordMetadata {
                    source: "test".to_string(),
                    source_timestamp: None,
                    received_at: chrono::Utc::now().to_rfc3339(),
                    operation: crate::connectors::RecordOperation::Insert,
                },
            })
            .collect();

        let written = DestinationConnector::write_batch(&connector, &records)
            .await
            .unwrap();
        assert_eq!(written, 5);

        let read_back = SourceConnector::read_all(&connector).await.unwrap();
        assert_eq!(read_back.len(), 5);
        let customer_2 = read_back.iter().find(|r| r.data["id"] == json!(2)).unwrap();
        assert_eq!(customer_2.data["name"], json!("Customer 2"));
        assert_eq!(customer_2.data["ltv"], json!(201.0));

        // Upsert path: re-write id=2 with a new name, row count stays 5.
        let updated = Record {
            id: "2".to_string(),
            data: json!({"id": 2, "name": "Updated Customer", "ltv": 999.0}),
            metadata: crate::connectors::RecordMetadata {
                source: "test".to_string(),
                source_timestamp: None,
                received_at: chrono::Utc::now().to_rfc3339(),
                operation: crate::connectors::RecordOperation::Update,
            },
        };
        DestinationConnector::write_batch(&connector, std::slice::from_ref(&updated))
            .await
            .unwrap();
        let read_back = SourceConnector::read_all(&connector).await.unwrap();
        assert_eq!(read_back.len(), 5, "upsert must not duplicate rows");
        let customer_2 = read_back.iter().find(|r| r.data["id"] == json!(2)).unwrap();
        assert_eq!(customer_2.data["name"], json!("Updated Customer"));

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TABLE \"{}\"",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore]
    async fn real_postgres_schema_detection() {
        let config = docker_test_config("lineage_test_schema");
        let connector = PostgreSQLConnector::new(config.clone());
        let pool = connector.pool().await.expect("connect to test postgres");

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE IF NOT EXISTS \"{}\" (id INT PRIMARY KEY, email TEXT NOT NULL)",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();

        let schema = SourceConnector::detect_schema(&connector).await.unwrap();
        assert!(schema.fields.iter().any(|f| f.name == "id"));
        let email_field = schema.fields.iter().find(|f| f.name == "email").unwrap();
        assert!(
            email_field.required,
            "NOT NULL column must be reported as required"
        );

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TABLE \"{}\"",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore]
    async fn real_postgres_incremental_read() {
        let config = docker_test_config("lineage_test_incremental").with_incremental_column("id");
        let connector = PostgreSQLConnector::new(config.clone());
        let pool = connector.pool().await.expect("connect to test postgres");

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE IF NOT EXISTS \"{}\" (id INT PRIMARY KEY, name TEXT)",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM \"{}\"",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();

        for i in 1..=10 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO \"{}\" (id, name) VALUES ($1, $2)",
                config.table
            )))
            .bind(i)
            .bind(format!("Row {i}"))
            .execute(pool)
            .await
            .unwrap();
        }

        let incremental = SourceConnector::read_incremental(&connector, "5")
            .await
            .unwrap();
        assert_eq!(
            incremental.len(),
            5,
            "only rows with id > 5 should come back"
        );

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TABLE \"{}\"",
            config.table
        )))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn run_sql(pool: &PgPool, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(pool)
            .await
            .unwrap();
    }

    const TYPES_DDL: &str = "(id UUID PRIMARY KEY, amount NUMERIC(12,2), big NUMERIC, \
        whole NUMERIC(10,0), seen TIMESTAMP, seen_tz TIMESTAMPTZ, born DATE, wake TIME, \
        tags TEXT[], scores INT[], mood prx_mood, addr INET, gap INTERVAL, raw BYTEA, \
        doc JSONB, ends TIMESTAMPTZ, code CHAR(3), nothing NUMERIC)";

    /// NUMERIC, TIMESTAMP, DATE, UUID, arrays, enums and the rest used to be
    /// read as `null`, so a sync wrote nulls over good data and reported success.
    #[tokio::test]
    #[ignore]
    async fn real_postgres_every_type_survives_read_and_write() {
        let source = PostgreSQLConnector::new(docker_test_config("prx_types_src"));
        let dest = PostgreSQLConnector::new(docker_test_config("prx_types_dst"));
        let pool = source.pool().await.expect("connect to test postgres");
        run_sql(
            pool,
            "DROP TABLE IF EXISTS prx_types_src, prx_types_dst; DROP TYPE IF EXISTS prx_mood; \
             CREATE TYPE prx_mood AS ENUM ('happy', 'sad')",
        )
        .await;
        for table in ["prx_types_src", "prx_types_dst"] {
            run_sql(pool, &format!("CREATE TABLE {table} {TYPES_DDL}")).await;
        }
        run_sql(
            pool,
            "INSERT INTO prx_types_src VALUES ('6f1c1f0e-5d0a-4c57-9d5c-0a8f8d1b2c3d', 1234.50, \
             12345678901234567890.123456789, 42, '2026-01-02 03:04:05', '2026-01-02 03:04:05+02', \
             '1990-05-17', '07:30:00', ARRAY['a,b', 'q\"uote', NULL, 'NULL'], '{{1,2},{3,4}}', \
             'happy', '10.0.0.1', '1 day 2 hours', '\\xdeadbeef', '{\"k\": [1, 2]}', 'infinity', \
             'GBP', NULL)",
        )
        .await;

        let rows = SourceConnector::read_all(&source).await.unwrap();
        assert_eq!(
            rows[0].data,
            json!({
                "id": "6f1c1f0e-5d0a-4c57-9d5c-0a8f8d1b2c3d",
                "amount": 1234.5,
                // More digits than a JSON number can hold: text, never rounded.
                "big": "12345678901234567890.123456789",
                "whole": 42,
                "seen": "2026-01-02T03:04:05+00:00",
                "seen_tz": "2026-01-02T01:04:05+00:00",
                "born": "1990-05-17",
                "wake": "07:30:00",
                "tags": ["a,b", "q\"uote", null, "NULL"],
                "scores": [[1, 2], [3, 4]],
                "mood": "happy",
                "addr": "10.0.0.1/32",
                "gap": "1 day 02:00:00",
                "raw": "\\xdeadbeef",
                "doc": {"k": [1, 2]},
                "ends": "infinity",
                "code": "GBP",
                "nothing": null,
            })
        );
        assert_eq!(rows[0].id, "6f1c1f0e-5d0a-4c57-9d5c-0a8f8d1b2c3d");
        let batch = SourceConnector::read_batch(&source, 0, 10).await.unwrap();
        assert_eq!(batch[0].data, rows[0].data);

        // Writing them back must reproduce the row exactly; twice, for the upsert.
        for _ in 0..2 {
            DestinationConnector::write_batch(&dest, &rows)
                .await
                .unwrap();
        }
        let same: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM prx_types_src s JOIN prx_types_dst d ON s::text = d::text",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(same, 1, "destination row differs from the source row");

        run_sql(
            pool,
            "DROP TABLE prx_types_src, prx_types_dst; DROP TYPE prx_mood",
        )
        .await;
    }

    /// A NUMERIC cursor is read as text; ordering must still be numeric.
    #[tokio::test]
    #[ignore]
    async fn real_postgres_incremental_on_numeric_orders_numerically() {
        let source = PostgreSQLConnector::new(
            docker_test_config("prx_numeric_cursor").with_incremental_column("v"),
        );
        let pool = source.pool().await.expect("connect to test postgres");
        run_sql(
            pool,
            "DROP TABLE IF EXISTS prx_numeric_cursor; \
             CREATE TABLE prx_numeric_cursor (id INT PRIMARY KEY, v NUMERIC); \
             INSERT INTO prx_numeric_cursor VALUES (1, 9), (2, 100), (3, 20.5), (4, 1)",
        )
        .await;
        let rows = SourceConnector::read_incremental(&source, "1")
            .await
            .unwrap();
        let values: Vec<&Value> = rows.iter().map(|r| &r.data["v"]).collect();
        assert_eq!(values, [&json!(9), &json!(20.5), &json!(100)]);
        run_sql(pool, "DROP TABLE prx_numeric_cursor").await;
    }

    fn plain_record(data: Value) -> Record {
        Record {
            id: data["id"].to_string(),
            data,
            metadata: crate::connectors::RecordMetadata {
                source: "test".to_string(),
                source_timestamp: None,
                received_at: chrono::Utc::now().to_rfc3339(),
                operation: crate::connectors::RecordOperation::Insert,
            },
        }
    }

    async fn fresh_table(table: &str, columns: &str) -> (PostgreSQLConfig, PgPool) {
        let config = docker_test_config(table);
        let connector = PostgreSQLConnector::new(config.clone());
        let pool = connector
            .pool()
            .await
            .expect("connect to test postgres")
            .clone();
        for sql in [
            format!("DROP TABLE IF EXISTS \"{table}\""),
            format!("CREATE TABLE \"{table}\" ({columns})"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&pool)
                .await
                .unwrap();
        }
        (config, pool)
    }

    #[tokio::test]
    #[ignore]
    async fn real_postgres_upsert_with_null_clears_the_old_value() {
        let (config, pool) = fresh_table(
            "null_upsert_test",
            "id INT PRIMARY KEY, name TEXT, score INT, tags TEXT[], extra JSONB",
        )
        .await;
        let dest = PostgreSQLConnector::new(config);
        DestinationConnector::write_batch(
            &dest,
            &[plain_record(
                json!({"id": 1, "name": "Ann", "score": 5, "tags": ["a"], "extra": {"k": 1}}),
            )],
        )
        .await
        .unwrap();
        DestinationConnector::write_batch(
            &dest,
            &[plain_record(
                json!({"id": 1, "name": null, "score": null, "tags": null, "extra": null}),
            )],
        )
        .await
        .unwrap();
        let row: (
            Option<String>,
            Option<i32>,
            Option<Vec<String>>,
            Option<Value>,
        ) = sqlx::query_as("SELECT name, score, tags, extra FROM null_upsert_test WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row, (None, None, None, None));
    }

    #[tokio::test]
    #[ignore]
    async fn real_postgres_batch_is_all_or_nothing() {
        let (config, pool) =
            fresh_table("atomic_batch_test", "id INT PRIMARY KEY, n INT NOT NULL").await;
        let dest = PostgreSQLConnector::new(config.clone());
        let rows = [
            plain_record(json!({"id": 1, "n": 1})),
            plain_record(json!({"id": 2, "n": 2})),
            plain_record(json!({"id": 3, "n": "not a number"})),
        ];
        assert!(DestinationConnector::write_batch(&dest, &rows)
            .await
            .is_err());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM atomic_batch_test")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "a failed batch must leave nothing written");
    }
}
