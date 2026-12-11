//! `cron/executions.db`: the durable audit ledger of execution attempts (`cron/executions.py`)
//! plus occurrence identity (`cron/occurrences.py`). Schema, statuses and fencing are upstream's;
//! terminal rows are immutable and capped at [`MAX_TERMINAL_EXECUTIONS`].

use std::path::Path;
use std::time::Duration;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value};

use crate::Result;
use crate::clock::{PyDateTime, fromisoformat, isoformat};
use crate::procs::{owner_is_live, process_start_time, process_token};
use crate::store::{CronStore, Job};

pub const MAX_TERMINAL_EXECUTIONS: i64 = 1000;
pub const HANDOFF_ADOPTION_GRACE_SECONDS: f64 = 30.0;
pub const LIVE_OWNER_STALE_CLAIM_FLOOR_SECONDS: f64 = 7200.0;
pub const LEDGER_BUSY_TIMEOUT_MS: u64 = 30_000;
/// `FIRE_CLAIM_SKEW_SECONDS`: a claim this close before its slot still owns it.
pub const FIRE_CLAIM_SKEW_SECONDS: i64 = 60;
pub const CLAIM_TTL_INACTIVITY_HEADROOM: f64 = 3.0;

/// One ledger row as `dict(row)`.
pub type Execution = Map<String, Value>;

const STATUS_CHECK: &str =
    "('claimed','running','completed','failed','unknown','cancelled','missed')";
const OWNER_GONE_REASON: &str = "Scheduler restarted after this execution's owner exited before a durable terminal state; whether side effects ran is unknown.";
const OWNER_WEDGED_REASON: &str = "Owner process is still alive but the claim outlived the derived stale bound; treated as wedged (#115692). The process was not terminated; whether side effects ran is unknown.";

/// `hermes_cli.sqlite_util.open_db`: parent created, busy timeout, WAL, optional
/// `synchronous=FULL`, then the schema initializer.
pub(crate) fn open_db(
    path: &Path,
    busy_ms: u64,
    synchronous_full: bool,
    init: fn(&Connection) -> rusqlite::Result<()>,
) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        CronStore::ensure_cron_dir(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(busy_ms))?;
    conn.execute_batch(&format!("PRAGMA busy_timeout={busy_ms}"))?;
    // ponytail: plain WAL switch; upstream's network-FS fallback probe is not ported. Upgrade
    // path: port sqlite_support.apply_wal_with_fallback.
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if synchronous_full {
        conn.execute_batch("PRAGMA synchronous=FULL")?;
    }
    init(&conn)?;
    Ok(conn)
}

/// `add_column_if_missing`.
pub(crate) fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    ddl: &str,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .any(|c| c == column);
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {ddl}"))?;
    }
    Ok(())
}

/// `dict(row)` with SQLite types mapped onto JSON.
pub(crate) fn row_map(row: &Row<'_>) -> rusqlite::Result<Map<String, Value>> {
    let mut m = Map::new();
    let stmt = row.as_ref();
    for i in 0..stmt.column_count() {
        let name = stmt.column_name(i)?.to_owned();
        let v = match row.get_ref(i)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => Value::from(n),
            ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
            ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
            ValueRef::Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        };
        m.insert(name, v);
    }
    Ok(m)
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS executions (
             id TEXT PRIMARY KEY,
             job_id TEXT NOT NULL,
             source TEXT NOT NULL,
             process_id TEXT NOT NULL,
             pid INTEGER NOT NULL,
             process_started_at INTEGER,
             status TEXT NOT NULL CHECK(status IN
               {STATUS_CHECK}),
             handoff_pending INTEGER NOT NULL DEFAULT 0,
             handoff_started_at REAL,
             claimed_at TEXT NOT NULL,
             started_at TEXT,
             finished_at TEXT,
             error TEXT
           )"
    ))?;
    widen_status_check(conn)?;
    add_column_if_missing(
        conn,
        "executions",
        "handoff_pending",
        "handoff_pending INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(
        conn,
        "executions",
        "handoff_started_at",
        "handoff_started_at REAL",
    )?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_executions_job_claimed ON executions(job_id, claimed_at DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_executions_status_claimed ON executions(status, claimed_at DESC, id DESC);",
    )?;
    add_column_if_missing(
        conn,
        "executions",
        "delivery_outcome",
        "delivery_outcome TEXT",
    )?;
    add_column_if_missing(
        conn,
        "executions",
        "scheduled_instant",
        "scheduled_instant TEXT",
    )?;
    add_column_if_missing(conn, "executions", "progress_at", "progress_at TEXT")?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_executions_occurrence ON executions(job_id, scheduled_instant) WHERE status='completed'",
    )
}

/// `_widen_status_check`: rebuild a pre-`cancelled`/`missed` ledger once.
fn widen_status_check(conn: &Connection) -> rusqlite::Result<()> {
    let current = |c: &Connection| -> rusqlite::Result<Option<String>> {
        c.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='executions'",
            [],
            |r| r.get(0),
        )
        .optional()
    };
    if current(conn)?.is_none_or(|s| s.contains("'missed'")) {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        if let Some(old) = current(conn)?.filter(|s| !s.contains("'missed'")) {
            let mut stmt = conn.prepare("PRAGMA table_info(executions)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get(1))?
                .collect::<rusqlite::Result<_>>()?;
            let cols = cols.join(", ");
            conn.execute_batch("ALTER TABLE executions RENAME TO executions_pre_widen")?;
            conn.execute_batch(&old.replacen("'unknown')", "'unknown','cancelled','missed')", 1))?;
            conn.execute_batch(&format!(
                "INSERT INTO executions ({cols}) SELECT {cols} FROM executions_pre_widen; DROP TABLE executions_pre_widen"
            ))?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT"),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn connect(store: &CronStore) -> Result<Connection> {
    open_db(
        &store.cron_dir().join("executions.db"),
        LEDGER_BUSY_TIMEOUT_MS,
        true,
        init_schema,
    )
}

/// Run `f` inside one transaction (`with transaction(conn)`), committing on success.
pub(crate) fn in_txn<T>(
    mut conn: Connection,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction()?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

fn txn<T>(store: &CronStore, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    in_txn(connect(store)?, f)
}

fn fetch(conn: &Connection, id: &str) -> Result<Option<Execution>> {
    Ok(conn
        .query_row("SELECT * FROM executions WHERE id=?", [id], row_map)
        .optional()?)
}

fn prune(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM executions WHERE id IN (
             SELECT id FROM executions
             WHERE status IN ('completed','failed','unknown','cancelled','missed')
             ORDER BY julianday(finished_at) DESC, finished_at DESC,
                      julianday(claimed_at) DESC, claimed_at DESC, id DESC LIMIT -1 OFFSET ?
           )",
        [MAX_TERMINAL_EXECUTIONS.max(0)],
    )
    .map(|_| ())
}

/// `occurrences.scheduled_instant`: canonical UTC identity of an aware instant, else `None`.
pub fn scheduled_instant(value: Option<&str>) -> Option<String> {
    match fromisoformat(value?).ok()? {
        PyDateTime::Aware(a) => Some(isoformat(&a.to_utc().fixed_offset())),
        PyDateTime::Naive(_) => None,
    }
}

fn pid() -> i64 {
    i64::from(std::process::id())
}

/// `create_execution`: persist a `claimed` attempt before dispatch.
pub fn create_execution(
    store: &CronStore,
    job_id: &str,
    source: &str,
    scheduled: Option<&str>,
) -> Result<Execution> {
    let now = store.now_iso();
    let id = uuid::Uuid::new_v4().simple().to_string();
    txn(store, |c| {
        c.execute(
            "INSERT INTO executions (id, job_id, source, process_id, pid, process_started_at, status, claimed_at, scheduled_instant)
             VALUES (?, ?, ?, ?, ?, ?, 'claimed', ?, ?)",
            params![id, job_id, source, process_token(), pid(), process_start_time(std::process::id()), now, scheduled_instant(scheduled)],
        )?;
        Ok(fetch(c, &id)?.expect("inserted row"))
    })
}

/// `set_execution_occurrence`.
pub fn set_execution_occurrence(store: &CronStore, id: &str, instant: Option<&str>) -> Result<()> {
    txn(store, |c| {
        let n = c.execute(
            "UPDATE executions SET scheduled_instant=? WHERE id=? AND status='claimed' AND handoff_pending=0 AND process_id=? AND pid=?",
            params![scheduled_instant(instant), id, process_token(), pid()],
        )?;
        if n != 1 {
            return Err(crate::CronError::Store(
                "Cron occurrence could not be bound before dispatch".into(),
            ));
        }
        Ok(())
    })
}

/// `mark_execution_running`: the single `claimed` → `running` CAS of this process.
pub fn mark_execution_running(store: &CronStore, id: &str) -> Result<Option<Execution>> {
    let now = store.now_iso();
    txn(store, |c| {
        let n = c.execute(
            "UPDATE executions SET status='running', started_at=?, handoff_pending=0, handoff_started_at=NULL
             WHERE id=? AND status='claimed' AND handoff_pending=0 AND process_id=? AND pid=?",
            params![now, id, process_token(), pid()],
        )?;
        if n != 1 {
            return Ok(None);
        }
        fetch(c, id)
    })
}

/// `touch_execution_progress`.
pub fn touch_execution_progress(store: &CronStore, id: &str) -> Result<bool> {
    let now = store.now_iso();
    txn(store, |c| {
        Ok(c.execute(
            "UPDATE executions SET progress_at=? WHERE id=? AND status IN ('claimed','running') AND process_id=? AND pid=?",
            params![now, id, process_token(), pid()],
        )? == 1)
    })
}

/// `finish_execution`: write a terminal result once (owner-fenced).
pub fn finish_execution(
    store: &CronStore,
    id: &str,
    success: bool,
    error: Option<&str>,
    delivery_outcome: Option<&str>,
    cancelled: bool,
) -> Result<Option<Execution>> {
    let now = store.now_iso();
    let status = if cancelled {
        "cancelled"
    } else if success {
        "completed"
    } else {
        "failed"
    };
    let detail = (!success).then(|| {
        crate::notices::sanitize_persisted_error(Some(
            error.filter(|e| !e.is_empty()).unwrap_or("unknown failure"),
        ))
        .unwrap_or_default()
    });
    txn(store, |c| {
        let n = c.execute(
            "UPDATE executions SET status=?, finished_at=?, error=?, handoff_pending=0, handoff_started_at=NULL, delivery_outcome=?
             WHERE id=? AND status IN ('claimed','running') AND process_id=? AND pid=?",
            params![status, now, detail, delivery_outcome, id, process_token(), pid()],
        )?;
        if n != 1 {
            return Ok(None);
        }
        prune(c)?;
        fetch(c, id)
    })
}

/// `settle_unstarted_execution`: best effort close of a never-started receipt.
pub fn settle_unstarted_execution(store: &CronStore, id: &str, job_id: &str, error: &str) {
    if let Err(e) = finish_execution(store, id, false, Some(error), None, false) {
        tracing::error!("Job '{job_id}': failed to close execution receipt {id} ({error}): {e}");
    }
}

/// `give_up_execution`: the firer itself records its in-flight attempt `unknown`.
pub fn give_up_execution(store: &CronStore, id: &str, reason: &str) -> Result<bool> {
    let now = store.now_iso();
    txn(store, |c| {
        let n = c.execute(
            "UPDATE executions SET status='unknown', finished_at=?, error=?, handoff_pending=0, handoff_started_at=NULL
             WHERE id=? AND status IN ('claimed','running') AND process_id=? AND pid=?",
            params![now, reason, id, process_token(), pid()],
        )?;
        if n == 1 {
            prune(c)?;
        }
        Ok(n == 1)
    })
}

/// `record_missed_occurrences`: one terminal `missed ×N` row for skipped slots.
pub fn record_missed_occurrences(
    store: &CronStore,
    job_id: &str,
    count: u64,
    first_instant: Option<&str>,
    detail: &str,
) -> Result<Option<Execution>> {
    if count < 1 {
        return Ok(None);
    }
    let now = store.now_iso();
    let id = uuid::Uuid::new_v4().simple().to_string();
    txn(store, |c| {
        c.execute(
            "INSERT INTO executions (id, job_id, source, process_id, pid, process_started_at, status, claimed_at, finished_at, error, scheduled_instant)
             VALUES (?, ?, 'scheduler', ?, ?, ?, 'missed', ?, ?, ?, ?)",
            params![id, job_id, process_token(), pid(), process_start_time(std::process::id()), now, now,
                    format!("missed \u{d7}{count} ({detail})"), scheduled_instant(first_instant)],
        )?;
        prune(c)?;
        fetch(c, &id)
    })
}

/// `settle_delivery_outcome`: replace a terminal attempt's `queued` outcome once.
pub fn settle_delivery_outcome(store: &CronStore, id: &str, outcome: &str) -> Result<bool> {
    txn(store, |c| {
        Ok(c.execute(
            "UPDATE executions SET delivery_outcome=? WHERE id=? AND delivery_outcome='queued' AND status IN ('completed','failed','unknown')",
            params![outcome, id],
        )? == 1)
    })
}

fn age_seconds(store: &CronStore, at: &str) -> f64 {
    match fromisoformat(at) {
        Ok(dt) => crate::clock::elapsed_seconds(
            &store.clock().now(),
            &crate::clock::ensure_aware(dt, store.clock().profile_zone()),
        ),
        Err(_) => 0.0,
    }
}

/// `_live_owner_stale_after_seconds`: `max(3 × timeout, script timeout, 7200)`; `None` when the
/// inactivity timeout is unlimited.
pub fn live_owner_stale_after_seconds(store: &CronStore) -> Option<f64> {
    let s = store.settings();
    if !s.inactivity_timeout.is_finite() || s.inactivity_timeout <= 0.0 {
        return None;
    }
    Some(
        (s.inactivity_timeout * CLAIM_TTL_INACTIVITY_HEADROOM)
            .max(s.script_timeout)
            .max(LIVE_OWNER_STALE_CLAIM_FLOOR_SECONDS),
    )
}

/// `recover_interrupted_executions`: mark rows of provably dead (or wedged) owners `unknown`.
pub fn recover_interrupted_executions(store: &CronStore) -> Result<usize> {
    let now = store.now_iso();
    txn(store, |c| {
        let rows: Vec<Execution> = {
            let mut stmt = c.prepare(
                "SELECT id, status, process_id, pid, process_started_at, handoff_pending, handoff_started_at, claimed_at, progress_at
                 FROM executions WHERE status IN ('claimed','running')",
            )?;
            stmt.query_map([], row_map)?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut changed = 0;
        let mut stale_after: Option<Option<f64>> = None;
        for row in rows {
            let s = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
            if s("process_id") == process_token() {
                continue;
            }
            let owner_pid = row.get("pid").and_then(Value::as_i64).unwrap_or(0);
            let started = row.get("process_started_at").and_then(Value::as_i64);
            let mut reason = OWNER_GONE_REASON;
            if owner_is_live(owner_pid, started) {
                let bound =
                    *stale_after.get_or_insert_with(|| live_owner_stale_after_seconds(store));
                let progress = row
                    .get("progress_at")
                    .and_then(Value::as_str)
                    .unwrap_or(&s("claimed_at"))
                    .to_owned();
                match bound {
                    Some(b) if age_seconds(store, &progress) > b => reason = OWNER_WEDGED_REASON,
                    _ => continue,
                }
            }
            let handoff_pending = row
                .get("handoff_pending")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let handoff_at = row.get("handoff_started_at").and_then(Value::as_f64);
            if handoff_pending != 0
                && handoff_at
                    .is_some_and(|t| crate::store::epoch_now() - t < HANDOFF_ADOPTION_GRACE_SECONDS)
            {
                continue;
            }
            changed += c.execute(
                "UPDATE executions SET status='unknown', finished_at=?, error=?, handoff_pending=0, handoff_started_at=NULL
                 WHERE id=? AND status=? AND process_id=? AND pid=? AND handoff_pending=? AND handoff_started_at IS ?
                   AND claimed_at=? AND progress_at IS ?",
                params![now, reason, s("id"), s("status"), s("process_id"), owner_pid, handoff_pending,
                        handoff_at, s("claimed_at"), row.get("progress_at").and_then(Value::as_str)],
            )?;
        }
        if changed > 0 {
            prune(c)?;
        }
        Ok(changed)
    })
}

/// `list_executions`: newest first by instant, cursor-paginated on `claimed_at`.
pub fn list_executions(
    store: &CronStore,
    job_id: Option<&str>,
    limit: i64,
    before_claimed_at: Option<&str>,
) -> Result<Vec<Execution>> {
    let mut clauses = Vec::new();
    let mut args: Vec<String> = Vec::new();
    if let Some(j) = job_id {
        clauses.push("job_id=?");
        args.push(j.to_owned());
    }
    if let Some(b) = before_claimed_at {
        clauses.push("(julianday(claimed_at), claimed_at) < (julianday(?), ?)");
        args.push(b.to_owned());
        args.push(b.to_owned());
    }
    let where_ = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    args.push(limit.clamp(1, 500).to_string());
    txn(store, |c| {
        let mut stmt = c.prepare(&format!(
            "SELECT * FROM executions{where_} ORDER BY julianday(claimed_at) DESC, claimed_at DESC, id DESC LIMIT ?"
        ))?;
        Ok(stmt
            .query_map(rusqlite::params_from_iter(args.iter()), row_map)?
            .collect::<rusqlite::Result<_>>()?)
    })
}

pub fn get_execution(store: &CronStore, id: &str) -> Result<Option<Execution>> {
    txn(store, |c| fetch(c, id))
}

pub fn latest_execution(store: &CronStore, job_id: &str) -> Result<Option<Execution>> {
    Ok(list_executions(store, Some(job_id), 1, None)?
        .into_iter()
        .next())
}

fn row_owner_live(row: &Execution) -> bool {
    if row.get("process_id").and_then(Value::as_str) == Some(process_token()) {
        return row.get("status").and_then(Value::as_str) != Some("unknown");
    }
    owner_is_live(
        row.get("pid").and_then(Value::as_i64).unwrap_or(0),
        row.get("process_started_at").and_then(Value::as_i64),
    )
}

/// `live_inflight_execution`: the latest non-`missed` attempt while its owner is live.
pub fn live_inflight_execution(store: &CronStore, job_id: &str) -> Result<Option<Execution>> {
    let row = txn(store, |c| {
        Ok(c.query_row(
            "SELECT * FROM executions WHERE job_id=? AND status != 'missed'
             ORDER BY julianday(claimed_at) DESC, claimed_at DESC, id DESC LIMIT 1",
            [job_id],
            row_map,
        )
        .optional()?)
    })?;
    Ok(row.filter(|r| {
        matches!(
            r.get("status").and_then(Value::as_str),
            Some("claimed" | "running")
        ) && owner_is_live(
            r.get("pid").and_then(Value::as_i64).unwrap_or(0),
            r.get("process_started_at").and_then(Value::as_i64),
        )
    }))
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

fn dedup_ids(ids: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    ids.iter()
        .filter(|i| !i.is_empty() && seen.insert(i.as_str()))
        .cloned()
        .collect()
}

/// `live_executions`: each job's newest claimed/running attempt under a live owner.
pub fn live_executions(store: &CronStore, ids: &[String]) -> Result<Map<String, Value>> {
    let clean = dedup_ids(ids);
    if clean.is_empty() {
        return Ok(Map::new());
    }
    let rows: Vec<Execution> = txn(store, |c| {
        let mut stmt = c.prepare(&format!(
            "SELECT * FROM executions WHERE job_id IN ({}) AND status IN ('claimed', 'running')
             ORDER BY julianday(claimed_at) DESC, claimed_at DESC, id DESC",
            placeholders(clean.len())
        ))?;
        Ok(stmt
            .query_map(rusqlite::params_from_iter(clean.iter()), row_map)?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    let mut live = Map::new();
    for row in rows {
        let jid = row
            .get("job_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !live.contains_key(&jid) && row_owner_live(&row) {
            live.insert(jid, Value::Object(row));
        }
    }
    Ok(live)
}

/// `cancellable_execution`.
pub fn cancellable_execution(store: &CronStore, job_id: &str) -> Result<Option<Execution>> {
    Ok(live_executions(store, &[job_id.to_owned()])?
        .remove(job_id)
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        }))
}

/// `latest_executions`: latest attempt per job in one windowed query.
pub fn latest_executions(store: &CronStore, ids: &[String]) -> Result<Map<String, Value>> {
    let clean = dedup_ids(ids);
    if clean.is_empty() {
        return Ok(Map::new());
    }
    let rows: Vec<Execution> = txn(store, |c| {
        let mut stmt = c.prepare(&format!(
            "SELECT e.* FROM executions e WHERE e.id IN (
               SELECT id FROM (
                 SELECT id, ROW_NUMBER() OVER (PARTITION BY job_id
                          ORDER BY julianday(claimed_at) DESC, claimed_at DESC, id DESC) AS rn
                 FROM executions WHERE job_id IN ({}))
               WHERE rn=1)",
            placeholders(clean.len())
        ))?;
        Ok(stmt
            .query_map(rusqlite::params_from_iter(clean.iter()), row_map)?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get("job_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                Value::Object(r),
            )
        })
        .collect())
}

/// `occurrences.completed_occurrence`: a `completed` row already took this slot (unknown /
/// failed attempts never prove completion). Ledger errors keep the slot eligible.
pub fn completed_occurrence(store: &CronStore, job: &Job, instant: Option<&str>) -> bool {
    let Some(instant) = scheduled_instant(instant) else {
        return false;
    };
    let job_id = crate::jobs::text(job, "id");
    let earliest = fromisoformat(&instant).ok().and_then(|d| match d {
        PyDateTime::Aware(a) => Some(a - chrono::Duration::seconds(FIRE_CLAIM_SKEW_SECONDS)),
        PyDateTime::Naive(_) => None,
    });
    let rows = txn(store, |c| {
        let mut stmt = c.prepare(
            "SELECT id, finished_at, claimed_at FROM executions WHERE job_id=? AND scheduled_instant=? AND status='completed'",
        )?;
        Ok(stmt
            .query_map(params![job_id, instant], row_map)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    });
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Cannot check completed occurrence for job {job_id}: {e}");
            return false;
        }
    };
    for row in rows {
        let at = row
            .get("finished_at")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| row.get("claimed_at").and_then(Value::as_str));
        let completed_at = scheduled_instant(at).and_then(|s| match fromisoformat(&s).ok()? {
            PyDateTime::Aware(a) => Some(a),
            PyDateTime::Naive(_) => None,
        });
        if completed_at.is_none() || earliest.zip(completed_at).is_none_or(|(e, c)| c >= e) {
            let name = job
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&job_id)
                .to_owned();
            let rid = row
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_owned();
            let at = at.unwrap_or("?").to_owned();
            tracing::warn!(
                "Job '{name}' ({job_id}): scheduled occurrence {instant} was already completed by execution {rid} (finished {at}); skipping the due slot without a new run"
            );
            return true;
        }
    }
    false
}

/// `occurrences.redelivered_occurrence_taken`: an external fire naming a past slot that a run
/// already took (completed or in flight). Errors propagate so the transport can retry.
pub fn redelivered_occurrence_taken(
    store: &CronStore,
    job: &Job,
    occurrence: Option<&str>,
    current: Option<&str>,
) -> Result<bool> {
    let Some(instant) = scheduled_instant(occurrence) else {
        return Ok(false);
    };
    if Some(instant.as_str()) == current {
        return Ok(false);
    }
    let job_id = crate::jobs::text(job, "id");
    let in_flight = txn(store, |c| {
        Ok(c.query_row(
            "SELECT 1 FROM executions WHERE job_id=? AND scheduled_instant=? AND status IN ('claimed','running') LIMIT 1",
            params![job_id, instant],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
    })?;
    Ok(in_flight || completed_occurrence(store, job, Some(&instant)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_instant_is_utc_canonical() {
        assert_eq!(
            scheduled_instant(Some("2026-10-24T10:00:00+02:00")).as_deref(),
            Some("2026-10-24T08:00:00+00:00")
        );
        assert_eq!(scheduled_instant(Some("2026-10-24T10:00:00")), None);
        assert_eq!(scheduled_instant(Some("junk")), None);
        assert_eq!(scheduled_instant(None), None);
    }
}
