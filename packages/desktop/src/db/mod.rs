//! Sessions against the databases the user manages. The app's own data lives
//! in `crate::store`, not here.

pub mod plan;
mod postgres;
mod qdrant;
mod redis;
pub mod sql;
mod sqlite;
pub mod tunnel;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shared::DbConnectionRecord;

pub use sql::{TableRef, Value};

pub const DRIVER_SQLITE: &str = "sqlite";
pub const DRIVER_POSTGRES: &str = "postgres";
pub const DRIVER_REDIS: &str = "redis";
pub const DRIVER_QDRANT: &str = "qdrant";

/// Whether the driver speaks SQL. Redis and Qdrant take commands and
/// requests, and their tables are keys and points.
pub fn is_sql(driver: &str) -> bool {
    matches!(driver, DRIVER_SQLITE | DRIVER_POSTGRES)
}

/// Whether `text`, written for `driver`, may change data. It errs toward yes,
/// since it only decides whether to ask first.
pub fn writes(driver: &str, text: &str) -> bool {
    match driver {
        DRIVER_REDIS => redis::writes(text),
        DRIVER_QDRANT => qdrant::writes(text),
        _ => sql::writes(text),
    }
}

/// Simple queries carry no types, so a column counts as numeric when every
/// value in it reads as a number.
fn mark_numeric(result: &mut ResultSet) {
    for (index, column) in result.columns.iter_mut().enumerate() {
        let mut values = result.rows.iter().filter_map(|row| row[index].as_deref());
        column.numeric = values.clone().next().is_some()
            && values.all(|value| value.parse::<f64>().is_ok_and(f64::is_finite));
    }
}

/// `error` and each error that caused it, joined with `: `. The driver's own
/// text is only the kind ("error connecting to server"); the reason, such as
/// a refused connection or a failed TLS handshake, is in its sources.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    text
}

/// Rows a query in the editor may return before the result is cut short.
// ponytail: results are read into memory in one go; switch to a cursor and
// fetch on scroll if queries larger than this need to be browsed.
pub const ROW_LIMIT: usize = 10_000;

/// Rows a table tab loads at a time.
pub const PAGE_SIZE: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// The declared type, empty when the database does not report one.
    pub type_name: String,
    /// Numbers align right in the grid.
    pub numeric: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResultSet {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// More rows existed than [`ROW_LIMIT`].
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Rows(ResultSet),
    Affected(u64),
    Error {
        message: String,
        /// Byte offset into the SQL that was run, when the database gives one.
        position: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementResult {
    pub sql: String,
    pub outcome: Outcome,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Table,
    View,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub table: TableRef,
    pub kind: ObjectKind,
    pub columns: Vec<ColumnInfo>,
}

/// An open connection to one database. Cloning shares the connection.
#[derive(Debug, Clone)]
pub enum Session {
    Sqlite(sqlite::SqliteSession),
    Postgres(Arc<postgres::PostgresSession>),
    Redis(Arc<redis::RedisSession>),
    Qdrant(Arc<qdrant::QdrantSession>),
}

impl Session {
    pub async fn open(record: &DbConnectionRecord) -> Result<Self, String> {
        match record.driver.as_str() {
            DRIVER_SQLITE => sqlite::SqliteSession::open(record.path.clone(), record.read_only)
                .await
                .map(Session::Sqlite),
            DRIVER_POSTGRES => postgres::PostgresSession::open(record)
                .await
                .map(|session| Session::Postgres(Arc::new(session))),
            DRIVER_REDIS => redis::RedisSession::open(record)
                .await
                .map(|session| Session::Redis(Arc::new(session))),
            DRIVER_QDRANT => qdrant::QdrantSession::open(record)
                .await
                .map(|session| Session::Qdrant(Arc::new(session))),
            other => Err(format!("unsupported database driver: {other}")),
        }
    }

    /// Runs every statement in `sql` in order, stopping at the first error.
    /// Redis and Qdrant take a command or a request in place of a statement.
    pub async fn run(&self, sql: String) -> Vec<StatementResult> {
        match self {
            Session::Sqlite(session) => session.run(sql).await,
            Session::Postgres(session) => session.run(sql).await,
            Session::Redis(session) => session.run(sql).await,
            Session::Qdrant(session) => session.run(sql).await,
        }
    }

    /// Parses `sql` without running it; the first error and its byte offset.
    pub async fn check(&self, sql: String) -> Option<(String, usize)> {
        match self {
            Session::Sqlite(session) => session.check(sql).await,
            Session::Postgres(session) => session.check(sql).await,
            Session::Redis(_) => redis::check(&sql),
            Session::Qdrant(_) => qdrant::check(&sql),
        }
    }

    /// Every table and view with its columns.
    // ponytail: loads all columns up front; load them per table on expand if a
    // schema with thousands of tables makes connecting slow.
    pub async fn tables(&self) -> Result<Vec<TableInfo>, String> {
        match self {
            Session::Sqlite(session) => session.tables().await,
            Session::Postgres(session) => session.tables().await,
            Session::Redis(session) => session.tables().await,
            Session::Qdrant(session) => session.tables().await,
        }
    }

    /// Read-only queries that describe `table`, by title.
    pub fn structure_queries(&self, table: &TableRef) -> Vec<(&'static str, String)> {
        match self {
            Session::Sqlite(_) => sqlite::structure_queries(table),
            Session::Postgres(_) => postgres::structure_queries(table),
            Session::Redis(_) => redis::structure_queries(),
            Session::Qdrant(_) => qdrant::structure_queries(table),
        }
    }

    /// The server version, for the Test connection result.
    pub async fn version(&self) -> Result<String, String> {
        match self {
            Session::Sqlite(session) => session.version().await,
            Session::Postgres(session) => session.version().await,
            Session::Redis(session) => session.version().await,
            Session::Qdrant(session) => session.version().await,
        }
    }

    /// Runs one read-only query; rows come back as JSON objects. Open a
    /// session for this alone: PostgreSQL leaves its read-only transaction open.
    pub async fn select_json(
        &self,
        sql: String,
        limit: usize,
    ) -> Result<(Vec<String>, bool), String> {
        match self {
            Session::Sqlite(session) => session.select_json(sql, limit).await,
            Session::Postgres(session) => session.select_json(&sql, limit).await,
            Session::Redis(session) => session.select_json(sql, limit).await,
            Session::Qdrant(session) => session.select_json(&sql, limit).await,
        }
    }

    /// Runs exactly one statement and returns the rows it changed.
    pub async fn execute_one(&self, sql: String) -> Result<u64, String> {
        match self {
            Session::Sqlite(session) => session.execute_one(sql).await,
            Session::Postgres(session) => session.execute_one(&sql).await,
            Session::Redis(_) | Session::Qdrant(_) => Err(not_sql()),
        }
    }

    /// Adds `rows` to a Redis database or a Qdrant collection; SQL sessions
    /// take [`Session::execute_one`] for this and the two below.
    pub async fn insert(
        &self,
        table: &str,
        rows: &[&serde_json::Map<String, serde_json::Value>],
    ) -> Result<u64, String> {
        match self {
            Session::Redis(session) => session.insert(table, rows).await,
            Session::Qdrant(session) => session.insert(table, rows).await,
            Session::Sqlite(_) | Session::Postgres(_) => Err(needs_sql()),
        }
    }

    /// Changes what `filter` matches: a key pattern in Redis, a filter object
    /// in Qdrant.
    pub async fn update(
        &self,
        table: &str,
        set: &serde_json::Map<String, serde_json::Value>,
        filter: &str,
    ) -> Result<u64, String> {
        match self {
            Session::Redis(session) => session.update(table, set, filter).await,
            Session::Qdrant(session) => session.update(table, set, filter).await,
            Session::Sqlite(_) | Session::Postgres(_) => Err(needs_sql()),
        }
    }

    /// Deletes what `filter` matches.
    pub async fn delete(&self, table: &str, filter: &str) -> Result<u64, String> {
        match self {
            Session::Redis(session) => session.delete(table, filter).await,
            Session::Qdrant(session) => session.delete(table, filter).await,
            Session::Sqlite(_) | Session::Postgres(_) => Err(needs_sql()),
        }
    }

    /// A transaction the user opened is still open, perhaps failed.
    pub async fn in_transaction(&self) -> bool {
        match self {
            Session::Sqlite(session) => session.in_transaction().await,
            Session::Postgres(session) => session.in_transaction().await,
            Session::Redis(_) | Session::Qdrant(_) => false,
        }
    }

    /// The server ended the connection, or the network to it dropped.
    pub fn is_closed(&self) -> bool {
        match self {
            Session::Sqlite(_) => false,
            Session::Postgres(session) => session.is_closed(),
            Session::Redis(session) => session.is_closed(),
            Session::Qdrant(session) => session.is_closed(),
        }
    }

    /// Stops the statement that is running, if any.
    pub fn cancel(&self) {
        match self {
            Session::Sqlite(session) => session.cancel(),
            Session::Postgres(session) => session.cancel(),
            Session::Redis(session) => session.cancel(),
            Session::Qdrant(session) => session.cancel(),
        }
    }

    /// One page of a table. `filter` is the user's own condition: a WHERE
    /// condition in SQL, a key pattern in Redis, a filter object in Qdrant.
    /// Redis and Qdrant keep their own order, and ignore `order`.
    pub async fn page(
        &self,
        table: &TableRef,
        filter: &str,
        order: Option<(&str, sql::Direction)>,
        limit: usize,
        offset: usize,
    ) -> Result<ResultSet, String> {
        match self {
            Session::Redis(session) => session.page(table, filter, limit, offset).await,
            Session::Qdrant(session) => session.page(table, filter, limit, offset).await,
            Session::Sqlite(_) | Session::Postgres(_) => {
                let query = sql::page_query(table, filter, order, limit, offset);
                match self.run(query).await.pop().map(|last| last.outcome) {
                    Some(Outcome::Rows(page)) => Ok(page),
                    Some(Outcome::Error { message, .. }) => Err(message),
                    _ => Err("the table returned no rows".to_string()),
                }
            }
        }
    }

    /// Every row of `table` that `filter` keeps, read a page at a time so no
    /// read is cut short at [`ROW_LIMIT`]. `order` should be unique, or rows
    /// may land on two pages or none.
    pub async fn read_all(
        &self,
        table: &TableRef,
        filter: &str,
        order: Option<(&str, sql::Direction)>,
    ) -> Result<ResultSet, String> {
        const CHUNK: usize = 5_000;
        let mut all = ResultSet::default();
        loop {
            let page = self
                .page(table, filter, order, CHUNK, all.rows.len())
                .await?;
            let done = page.rows.len() < CHUNK;
            all.columns = page.columns;
            all.rows.extend(page.rows);
            if done {
                return Ok(all);
            }
        }
    }
}

fn needs_sql() -> String {
    "this connection takes SQL".to_string()
}

fn not_sql() -> String {
    "this connection does not speak SQL".to_string()
}

/// The open sessions, by saved connection id.
#[derive(Debug, Default)]
pub struct SessionManager {
    sessions: Mutex<HashMap<String, Session>>,
}

impl SessionManager {
    /// The open session for `record`, opening one if there is none or the
    /// one there was has closed.
    pub async fn connect(&self, record: &DbConnectionRecord) -> Result<Session, String> {
        if let Some(session) = self.get(&record.id) {
            if !session.is_closed() {
                return Ok(session);
            }
            tracing::info!(connection = %record.id, "Reconnecting a closed session");
        }
        let session = Session::open(record).await?;
        self.sessions
            .lock()
            .unwrap()
            .insert(record.id.clone(), session.clone());
        Ok(session)
    }

    pub fn get(&self, id: &str) -> Option<Session> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    pub fn disconnect(&self, id: &str) {
        self.sessions.lock().unwrap().remove(id);
    }
}

#[cfg(test)]
pub(crate) mod tests;
