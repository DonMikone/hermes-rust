//! `cron/deliveries.db`: the at-most-once delivery handoff (`cron/delivery_queue.py`) and the
//! write-back of a queued send's terminal outcome (`cron/delivery_outcome.py`).

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use crate::Result;
use crate::ledger::{add_column_if_missing, in_txn, open_db, row_map};
use crate::procs::{owner_is_live, process_start_time, process_token};
use crate::store::{CronStore, Job, py_json_with};

pub const MAX_TERMINAL_DELIVERIES: i64 = 1000;
pub const DEFAULT_DELIVERY_WAIT_TIMEOUT_SECONDS: f64 = 300.0;
const TERMINAL: [&str; 4] = ["delivered", "failed", "unknown", "suppressed"];

/// Rows this process is sending right now (`_ACTIVE_DELIVERIES`).
static ACTIVE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn active() -> std::sync::MutexGuard<'static, HashSet<String>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    for table in ["deliveries", "delivery_tombstones"] {
        let sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?",
                [table],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(sql) = sql.filter(|s| !s.contains("'suppressed'")) {
            conn.execute_batch("SAVEPOINT notification_disposition")?;
            let r = conn.execute_batch(&format!(
                "ALTER TABLE {table} RENAME TO {table}_old; {}; INSERT INTO {table} SELECT * FROM {table}_old; DROP TABLE {table}_old;",
                sql.replace("'unknown'", "'unknown','suppressed'")
            ));
            if let Err(e) = r {
                conn.execute_batch(
                    "ROLLBACK TO notification_disposition; RELEASE notification_disposition",
                )?;
                return Err(e);
            }
            conn.execute_batch("RELEASE notification_disposition")?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS deliveries (
             execution_id TEXT PRIMARY KEY,
             job_json TEXT NOT NULL,
             content TEXT NOT NULL,
             for_failure INTEGER NOT NULL DEFAULT 0,
             status TEXT NOT NULL CHECK(status IN
               ('pending','delivering','delivered','failed','unknown','suppressed')),
             owner_process_id TEXT,
             owner_pid INTEGER,
             owner_started_at INTEGER,
             created_at TEXT NOT NULL,
             finished_at TEXT,
             error TEXT
           );
         CREATE TABLE IF NOT EXISTS delivery_tombstones (
             execution_id TEXT PRIMARY KEY,
             terminal_status TEXT NOT NULL CHECK(terminal_status IN
               ('delivered','failed','unknown','suppressed')),
             finished_at TEXT
           );",
    )?;
    add_column_if_missing(
        conn,
        "deliveries",
        "for_failure",
        "for_failure INTEGER NOT NULL DEFAULT 0",
    )
}

fn connect(store: &CronStore) -> Result<Connection> {
    let path = store.cron_dir().join("deliveries.db");
    let conn = open_db(&path, 5000, true, init_schema)?;
    let _ = hermes_core::fsutil::set_mode(&path, 0o600);
    Ok(conn)
}

fn txn<T>(store: &CronStore, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    in_txn(connect(store)?, f)
}

/// `_prune_terminal_unlocked`: redact terminal payloads, tombstone past the cap.
fn prune_terminal(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "UPDATE deliveries SET job_json='{}', content=''
         WHERE status IN ('delivered','failed','unknown','suppressed') AND (job_json != '{}' OR content != '')",
    )?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM deliveries WHERE status IN ('delivered','failed','unknown','suppressed')",
        [],
        |r| r.get(0),
    )?;
    let excess = count - MAX_TERMINAL_DELIVERIES.max(0);
    if excess > 0 {
        conn.execute(
            "INSERT OR IGNORE INTO delivery_tombstones (execution_id, terminal_status, finished_at)
             SELECT execution_id, status, finished_at FROM deliveries
             WHERE status IN ('delivered','failed','unknown','suppressed')
             ORDER BY julianday(finished_at), finished_at, julianday(created_at), created_at, execution_id
             LIMIT ?",
            [excess],
        )?;
        conn.execute(
            "DELETE FROM deliveries WHERE execution_id IN (
               SELECT execution_id FROM deliveries
               WHERE status IN ('delivered','failed','unknown','suppressed')
               ORDER BY julianday(finished_at), finished_at, julianday(created_at), created_at, execution_id
               LIMIT ?)",
            [excess],
        )?;
    }
    Ok(())
}

/// `json.dumps(job, ensure_ascii=False, sort_keys=True)`.
fn job_json(job: &Job) -> String {
    let mut sorted: Vec<(&String, &Value)> = job.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let m: Map<String, Value> = sorted
        .into_iter()
        .map(|(k, v)| (k.clone(), sort_value(v)))
        .collect();
    py_json_with(&Value::Object(m), false)
}

fn sort_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sort_value(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

/// `enqueue`: persist one idempotent delivery request (a tombstoned id reports its outcome).
pub fn enqueue(
    store: &CronStore,
    execution_id: &str,
    job: &Job,
    content: &str,
    for_failure: bool,
) -> Result<Map<String, Value>> {
    let now = store.now_iso();
    let mut conn = connect(store)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let tomb = tx
        .query_row(
            "SELECT terminal_status, finished_at FROM delivery_tombstones WHERE execution_id=?",
            [execution_id],
            row_map,
        )
        .optional()?;
    if let Some(t) = tomb {
        let mut out = Map::new();
        out.insert("execution_id".into(), Value::String(execution_id.into()));
        out.insert(
            "status".into(),
            t.get("terminal_status").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "finished_at".into(),
            t.get("finished_at").cloned().unwrap_or(Value::Null),
        );
        tx.commit()?;
        return Ok(out);
    }
    tx.execute(
        "INSERT OR IGNORE INTO deliveries (execution_id, job_json, content, for_failure, status, created_at)
         VALUES (?, ?, ?, ?, 'pending', ?)",
        params![execution_id, job_json(job), content, i64::from(for_failure), now],
    )?;
    let row = tx.query_row(
        "SELECT * FROM deliveries WHERE execution_id=?",
        [execution_id],
        row_map,
    )?;
    tx.commit()?;
    Ok(row)
}

/// `get_status`: the row, else its tombstone.
pub fn get_status(store: &CronStore, execution_id: &str) -> Result<Option<Map<String, Value>>> {
    txn(store, |c| {
        if let Some(row) = c
            .query_row(
                "SELECT * FROM deliveries WHERE execution_id=?",
                [execution_id],
                row_map,
            )
            .optional()?
        {
            return Ok(Some(row));
        }
        Ok(c.query_row(
            "SELECT execution_id, terminal_status, finished_at FROM delivery_tombstones WHERE execution_id=?",
            [execution_id],
            row_map,
        )
        .optional()?
        .map(|t| {
            let mut m = Map::new();
            m.insert("execution_id".into(), t["execution_id"].clone());
            m.insert("status".into(), t["terminal_status"].clone());
            m.insert("finished_at".into(), t["finished_at"].clone());
            m.insert("error".into(), Value::Null);
            m
        }))
    })
}

/// A claimed pending send.
#[derive(Debug, Clone)]
pub struct ClaimedDelivery {
    pub execution_id: String,
    pub job: Job,
    pub content: String,
    pub for_failure: bool,
}

/// Drop `execution_id` from this process's active sends (after its terminal write).
pub fn forget_active(execution_id: &str) {
    active().remove(execution_id);
}

/// `claim_next`: atomically claim one pending send (oldest by instant).
pub fn claim_next(
    store: &CronStore,
    execution_id: Option<&str>,
) -> Result<Option<ClaimedDelivery>> {
    txn(store, |c| {
        let Some(id): Option<String> = c
            .query_row(
                "SELECT execution_id FROM deliveries WHERE status='pending' AND (? IS NULL OR execution_id=?)
                 ORDER BY julianday(created_at), created_at, execution_id LIMIT 1",
                params![execution_id, execution_id],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let n = c.execute(
            "UPDATE deliveries SET status='delivering', owner_process_id=?, owner_pid=?, owner_started_at=?
             WHERE execution_id=? AND status='pending'",
            params![process_token(), i64::from(std::process::id()), process_start_time(std::process::id()), id],
        )?;
        if n != 1 {
            return Ok(None);
        }
        let row = c.query_row(
            "SELECT * FROM deliveries WHERE execution_id=?",
            [&id],
            row_map,
        )?;
        active().insert(id.clone());
        let job = match serde_json::from_str::<Value>(row["job_json"].as_str().unwrap_or("{}")) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        Ok(Some(ClaimedDelivery {
            execution_id: id,
            job,
            content: row["content"].as_str().unwrap_or("").to_owned(),
            for_failure: row["for_failure"].as_i64().unwrap_or(0) != 0,
        }))
    })
}

/// `_finish`: terminalize a row this process is sending.
pub fn finish(
    store: &CronStore,
    execution_id: &str,
    error: Option<&str>,
    suppressed: bool,
) -> Result<bool> {
    let status = if error.is_some() {
        "failed"
    } else if suppressed {
        "suppressed"
    } else {
        "delivered"
    };
    let safe = error.map(crate::notices::redact);
    let now = store.now_iso();
    txn(store, |c| {
        let n = c.execute(
            "UPDATE deliveries SET status=?, finished_at=?, error=?
             WHERE execution_id=? AND status='delivering' AND owner_process_id=? AND owner_pid=?",
            params![
                status,
                now,
                safe,
                execution_id,
                process_token(),
                i64::from(std::process::id())
            ],
        )?;
        prune_terminal(c)?;
        Ok(n == 1)
    })
}

/// `recover_abandoned`: fence dead senders `unknown`; never replay an uncertain send.
pub fn recover_abandoned(store: &CronStore) -> Result<usize> {
    let now = store.now_iso();
    let fenced: Vec<(String, String)> = txn(store, |c| {
        let rows: Vec<Map<String, Value>> = {
            let mut stmt = c.prepare(
                "SELECT execution_id, job_json, for_failure, owner_process_id, owner_pid, owner_started_at
                 FROM deliveries WHERE status='delivering'",
            )?;
            stmt.query_map([], row_map)?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut fenced = Vec::new();
        for row in rows {
            let id = row["execution_id"].as_str().unwrap_or("").to_owned();
            let same = row.get("owner_process_id").and_then(Value::as_str) == Some(process_token());
            if same {
                if active().contains(&id) {
                    continue;
                }
            } else if owner_is_live(
                row.get("owner_pid").and_then(Value::as_i64).unwrap_or(0),
                row.get("owner_started_at").and_then(Value::as_i64),
            ) {
                continue;
            }
            let error = if same {
                "Gateway finished delivery but could not persist its outcome; send was not retried."
            } else {
                "Gateway exited during delivery; send outcome is unknown and was not retried."
            };
            let n = c.execute(
                "UPDATE deliveries SET status='unknown', finished_at=?, error=? WHERE execution_id=? AND status='delivering'",
                params![now, error, id],
            )?;
            if n > 0 {
                let job_id =
                    serde_json::from_str::<Value>(row["job_json"].as_str().unwrap_or("{}"))
                        .ok()
                        .and_then(|j| j.get("id").and_then(Value::as_str).map(str::to_owned))
                        .unwrap_or_default();
                fenced.push((job_id, id));
            }
        }
        prune_terminal(c)?;
        Ok(fenced)
    })?;
    // ponytail: no delivery-failure incident / notice for a fenced send (cron/incidents.py is not
    // ported); the run's record still settles to delivery_failed. Upgrade path: port
    // delivery_outcome.record_delivery_result with the incidents table.
    for (job_id, id) in &fenced {
        settle_quietly(store, job_id, id);
    }
    Ok(fenced.len())
}

/// `drain`: deliver pending rows through `send` (returns the delivery error, if any),
/// terminalizing every claimed row; returns how many rows were processed.
pub fn drain(
    store: &CronStore,
    limit: usize,
    execution_id: Option<&str>,
    mut send: impl FnMut(&mut ClaimedDelivery) -> Option<String>,
) -> Result<usize> {
    recover_abandoned(store)?;
    let mut processed = 0;
    for _ in 0..limit {
        let Some(mut row) = claim_next(store, execution_id)? else {
            break;
        };
        let id = row.execution_id.clone();
        let error = send(&mut row);
        let suppressed = crate::jobs::truthy(row.job.get("_notification_all_targets_suppressed"));
        let finished = finish(store, &id, error.as_deref(), suppressed);
        active().remove(&id);
        if finished? {
            let job_id = crate::jobs::text(&row.job, "id");
            settle_quietly(store, &job_id, &id);
        }
        processed += 1;
    }
    Ok(processed)
}

/// `_terminal`: `(ledger_outcome, delivery_error)` once the queue row is terminal.
fn terminal(
    store: &CronStore,
    execution_id: &str,
) -> Result<Option<(&'static str, Option<String>)>> {
    let Some(row) = get_status(store, execution_id)? else {
        return Ok(None);
    };
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    let outcome = match status {
        "delivered" => "delivered",
        "suppressed" => "suppressed",
        "failed" | "unknown" => "failed",
        _ => return Ok(None),
    };
    let error = matches!(status, "failed" | "unknown").then(|| {
        row.get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .map_or_else(|| format!("delivery {status}"), str::to_owned)
    });
    Ok(Some((outcome, error)))
}

/// `settled_outcome`: the ledger outcome a drain already reached (`None` while queued).
pub fn settled_outcome(store: &CronStore, execution_id: &str) -> Option<&'static str> {
    terminal(store, execution_id).ok().flatten().map(|t| t.0)
}

/// `settle_queued_delivery`: apply the queue's terminal outcome to the ledger and the job.
pub fn settle_queued_delivery(store: &CronStore, job_id: &str, execution_id: &str) -> Result<bool> {
    if job_id.is_empty() || execution_id.is_empty() {
        return Ok(false);
    }
    let Some((outcome, error)) = terminal(store, execution_id)? else {
        return Ok(false);
    };
    crate::ledger::settle_delivery_outcome(store, execution_id, outcome)?;
    settle_job_record(store, job_id, execution_id, error.as_deref())?;
    Ok(true)
}

/// `settle_quietly`: bookkeeping failure never undoes a terminal send.
pub fn settle_quietly(store: &CronStore, job_id: &str, execution_id: &str) {
    if let Err(e) = settle_queued_delivery(store, job_id, execution_id) {
        tracing::warn!("Cron delivery {execution_id}: outcome write-back failed: {e}");
    }
}

/// `_settle_job_record`: stamp the outcome while `execution_id` is still the job's current run.
fn settle_job_record(
    store: &CronStore,
    job_id: &str,
    execution_id: &str,
    error: Option<&str>,
) -> Result<bool> {
    let error = crate::notices::sanitize_persisted_error(error);
    let latest = crate::ledger::latest_execution(store, job_id)?;
    if latest
        .as_ref()
        .and_then(|l| l.get("id"))
        .and_then(Value::as_str)
        != Some(execution_id)
    {
        return Ok(false);
    }
    let mut txn = store.lock_jobs()?;
    let mut jobs = txn.load()?;
    let Some(job) = jobs
        .iter_mut()
        .find(|j| j.get("id").and_then(Value::as_str) == Some(job_id))
    else {
        return Ok(false);
    };
    let last = job
        .get("canonical_completions")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .and_then(Value::as_str);
    if last != Some(execution_id) {
        return Ok(false);
    }
    let mut status = job.get("last_status").cloned().unwrap_or(Value::Null);
    if status.as_str() == Some("delivery_queued") {
        status = Value::String(
            if error.is_some() {
                "delivery_failed"
            } else {
                "ok"
            }
            .into(),
        );
    }
    let err_v = error.map_or(Value::Null, Value::String);
    if Some(&status) == job.get("last_status") && Some(&err_v) == job.get("last_delivery_error") {
        return Ok(true);
    }
    job.insert("last_status".into(), status);
    job.insert("last_delivery_error".into(), err_v);
    txn.save(jobs, &[], false)?;
    Ok(true)
}

/// `_terminalize_wait_timeout`: a still-pending row stays queued (deferral, `""`); a row caught
/// mid-send is fenced `unknown`.
pub fn terminalize_wait_timeout(store: &CronStore, execution_id: &str) -> Result<String> {
    let now = store.now_iso();
    txn(store, |c| {
        let status: Option<String> = c
            .query_row(
                "SELECT status FROM deliveries WHERE execution_id=?",
                [execution_id],
                |r| r.get(0),
            )
            .optional()?;
        if status.as_deref() == Some("pending") {
            tracing::warn!(
                "Cron delivery {execution_id}: no live gateway within the wait budget; left queued for the next gateway"
            );
            return Ok(String::new());
        }
        c.execute(
            "UPDATE deliveries SET status='unknown', finished_at=?, error=? WHERE execution_id=? AND status='delivering'",
            params![now, "timed out while gateway delivery was in progress; outcome is unknown and was not retried", execution_id],
        )?;
        let row = c
            .query_row(
                "SELECT status, error FROM deliveries WHERE execution_id=?",
                [execution_id],
                row_map,
            )
            .optional()?;
        prune_terminal(c)?;
        Ok(match row {
            None => "timed out waiting for live gateway delivery".into(),
            Some(r) => {
                let st = r.get("status").and_then(Value::as_str).unwrap_or("");
                if matches!(st, "delivered" | "suppressed") {
                    String::new()
                } else {
                    r.get("error")
                        .and_then(Value::as_str)
                        .filter(|e| !e.is_empty())
                        .map_or_else(|| format!("delivery {st}"), str::to_owned)
                }
            }
        })
    })
}

/// Whether a status is terminal.
pub fn is_terminal(status: &str) -> bool {
    TERMINAL.contains(&status)
}

/// Delivery outcome of the job's latest message-bearing run (`_last_message_outcome`): pages the
/// whole retained ledger, so a long quiet stretch cannot hide an unseen report.
fn last_message_outcome(store: &CronStore, job_id: &str) -> Result<Option<String>> {
    let mut cursor: Option<String> = None;
    loop {
        let rows = crate::ledger::list_executions(store, Some(job_id), 500, cursor.as_deref())?;
        for row in &rows {
            match row.get("delivery_outcome").and_then(Value::as_str) {
                None | Some("suppressed" | "suppressed_acked") => {}
                Some(o) => return Ok(Some(o.to_owned())),
            }
        }
        if rows.len() < 500 {
            return Ok(None);
        }
        cursor = rows
            .last()
            .and_then(|r| r.get("claimed_at"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
}

/// `previous_output_delivery_note`: the `context_from: self` caveat; "" when the previous run's
/// message reached the user.
pub fn previous_output_delivery_note(store: &CronStore, job: &Job) -> String {
    let id = job.get("id").and_then(Value::as_str).unwrap_or("");
    let outcome = match last_message_outcome(store, id) {
        Ok(o) => o,
        Err(e) => {
            tracing::debug!("Cron job {id}: ledger unreadable for continuity note: {e}");
            return String::new();
        }
    };
    let note = match outcome.as_deref() {
        Some("failed") => {
            "That output was NOT delivered: the platform refused it{reason}. The user has not seen it, so do not treat it as already reported."
        }
        Some("not_configured") => {
            "That output was not delivered anywhere (the job had no delivery target). The user has not seen it."
        }
        Some("queued") => {
            "Delivery of that output was never confirmed; the user may not have seen it."
        }
        _ => return String::new(),
    };
    let error = job
        .get("last_delivery_error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let error: String = error.chars().take(160).collect();
    let reason = if error.is_empty() {
        String::new()
    } else {
        format!(" ({error})")
    };
    note.replace("{reason}", &reason)
}
