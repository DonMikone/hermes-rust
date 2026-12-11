//! hermes-state: the shared `state.db` (upstream schema v35) — sessions, messages, titles, compression
//! lineage and search, read and written with upstream semantics so Python Hermes and hermes-rs share one store.
//!
//! Rows travel as JSON objects ([`Record`]) with upstream column names, exactly like upstream's `dict(row)`;
//! messages use upstream's message-dict shape (the `hermes_llm::Message` JSON form plus persistence keys).
//! All calls are blocking; async callers wrap them in `spawn_blocking`.

pub mod compression;
pub mod lineage;
pub mod messages;
pub mod pyfmt;
pub mod search;
pub mod sessions;
pub mod store;
pub mod titles;
mod upstream_sql;

pub use compression::CompressionChild;
pub use messages::{AnchoredView, BranchSpec, GetMessages, MessageWindow};
pub use search::{SearchQuery, sanitize_fts5_query};
pub use sessions::{ListOptions, NewSession, TokenUsage};
pub use store::{DbPragmas, JournalMode, OpenOptions, Patience, ReadOnly, SCHEMA_VERSION, Store};

/// A row as a JSON object keyed by column name (upstream `dict(row)`).
pub type Record = serde_json::Map<String, serde_json::Value>;

/// Store errors; `Display` texts are upstream's user-facing messages where one exists.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// SQLite failure.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// Filesystem failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The on-disk schema is not v35; the store was opened read-only.
    #[error(
        "hermes-rs: state.db schema v{0} differs from supported v35; opened read-only. Run upstream hermes once to migrate."
    )]
    SchemaReadOnly(i64),
    /// The store was opened read-only on request.
    #[error("state: store is read-only")]
    ReadOnly,
    /// Rejected input (upstream `ValueError`), e.g. a taken or too-long title.
    #[error("{0}")]
    Invalid(String),
    /// The session (or anchor) does not exist.
    #[error("state: not found")]
    NotFound,
    /// Upstream `AuthorityRefusal` code (`not_found`, `session_busy`, `unknown_execution`).
    #[error("refused: {0}")]
    Refused(&'static str),
    /// Append to a session already closed by compression.
    #[error(
        "Session '{0}' is closed by compression; adopt its live continuation before appending messages"
    )]
    CompressionClosed(String),
    /// Another writer holds the session's turn lease (message is upstream's).
    #[error("{0}")]
    TurnLease(String),
    /// Another writer is compressing the session.
    #[error("Session '{0}' is being compressed by another writer")]
    CompressionInProgress(String),
}

impl Error {
    /// SQLite reported lock contention (`database is locked` / busy).
    pub fn is_lock(&self) -> bool {
        matches!(self, Error::Sqlite(rusqlite::Error::SqliteFailure(e, _))
            if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    }
}

/// Crate result.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// `time.time()`.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `?,?,?` for `n` bound parameters.
pub(crate) fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// `escape_like`: make `%`, `_` and `\` literal for `LIKE ... ESCAPE '\'`.
pub(crate) fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Read one row into a [`Record`] (BLOB columns become null, as upstream drops raw bytes from dicts).
pub(crate) fn row_record(row: &rusqlite::Row) -> rusqlite::Result<Record> {
    use rusqlite::types::ValueRef;
    use serde_json::Value;
    let stmt = row.as_ref();
    let mut rec = Record::with_capacity(stmt.column_count());
    for i in 0..stmt.column_count() {
        let v = match row.get_ref(i)? {
            ValueRef::Null | ValueRef::Blob(_) => Value::Null,
            ValueRef::Integer(n) => Value::from(n),
            ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
            ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        };
        rec.insert(stmt.column_name(i)?.to_string(), v);
    }
    Ok(rec)
}

/// Run a query returning [`Record`]s.
pub(crate) fn query_records(
    conn: &rusqlite::Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Record>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, row_record)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// String field of a record.
pub(crate) fn rec_str<'a>(rec: &'a Record, key: &str) -> Option<&'a str> {
    rec.get(key).and_then(|v| v.as_str())
}
