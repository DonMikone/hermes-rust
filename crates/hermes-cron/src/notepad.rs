//! `cron/notepad.db`: per-job durable key/value notepad carried across wake-ups
//! (`cron/notepad.py`). Caps are part of the contract: 16 KiB per value, 128-char keys,
//! 64 KiB per job.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use crate::ledger::{open_db, row_map};
use crate::store::CronStore;
use crate::{CronError, Result};

pub const MAX_VALUE_BYTES: usize = 16 * 1024;
pub const MAX_KEY_CHARS: usize = 128;
pub const MAX_JOB_TOTAL_BYTES: usize = 64 * 1024;

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cron_notepad (
             job_id TEXT NOT NULL,
             key TEXT NOT NULL,
             value TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             PRIMARY KEY (job_id, key)
           )",
    )
}

fn path(store: &CronStore) -> std::path::PathBuf {
    store.cron_dir().join("notepad.db")
}

fn txn<T>(store: &CronStore, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let mut conn = open_db(&path(store), 5000, false, init_schema)?;
    let tx = conn.transaction()?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

fn validate(job_id: &str, key: &str, value: &str) -> Result<()> {
    let err = |m: String| Err(CronError::Invalid(m));
    if job_id.is_empty() {
        return err("job_id must be non-empty".into());
    }
    if key.is_empty() {
        return err("key must be non-empty".into());
    }
    if key.chars().count() > MAX_KEY_CHARS {
        return err(format!("key too long (max {MAX_KEY_CHARS} characters)"));
    }
    if value.len() > MAX_VALUE_BYTES {
        return err(format!(
            "value too large (max {MAX_VALUE_BYTES} bytes per key)"
        ));
    }
    Ok(())
}

/// `set_note`: upsert one key; a cap violation leaves the store untouched.
pub fn set_note(
    store: &CronStore,
    job_id: &str,
    key: &str,
    value: &str,
) -> Result<Map<String, Value>> {
    validate(job_id, key, value)?;
    let now = store.now_iso();
    txn(store, |c| {
        let other: i64 = c.query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(key AS BLOB)) + LENGTH(CAST(value AS BLOB))), 0)
             FROM cron_notepad WHERE job_id=? AND key<>?",
            params![job_id, key],
            |r| r.get(0),
        )?;
        if other as usize + key.len() + value.len() > MAX_JOB_TOTAL_BYTES {
            return Err(CronError::Invalid(format!(
                "notepad full: job '{job_id}' would exceed {MAX_JOB_TOTAL_BYTES} bytes total; delete unused keys first"
            )));
        }
        c.execute(
            "INSERT INTO cron_notepad (job_id, key, value, updated_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(job_id, key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            params![job_id, key, value, now],
        )?;
        let mut m = Map::new();
        for (k, v) in [
            ("job_id", job_id),
            ("key", key),
            ("value", value),
            ("updated_at", now.as_str()),
        ] {
            m.insert(k.into(), Value::String(v.into()));
        }
        Ok(m)
    })
}

pub fn get_note(store: &CronStore, job_id: &str, key: &str) -> Result<Option<String>> {
    txn(store, |c| {
        Ok(c.query_row(
            "SELECT value FROM cron_notepad WHERE job_id=? AND key=?",
            params![job_id, key],
            |r| r.get(0),
        )
        .optional()?)
    })
}

pub fn delete_note(store: &CronStore, job_id: &str, key: &str) -> Result<bool> {
    txn(store, |c| {
        Ok(c.execute(
            "DELETE FROM cron_notepad WHERE job_id=? AND key=?",
            params![job_id, key],
        )? > 0)
    })
}

/// All entries of one job, sorted by key.
pub fn list_notes(store: &CronStore, job_id: &str) -> Result<Vec<Map<String, Value>>> {
    txn(store, |c| {
        let mut stmt = c.prepare(
            "SELECT job_id, key, value, updated_at FROM cron_notepad WHERE job_id=? ORDER BY key",
        )?;
        Ok(stmt
            .query_map([job_id], row_map)?
            .collect::<rusqlite::Result<_>>()?)
    })
}

/// `clear_notepad`: delete every key of a job; never creates the DB.
pub fn clear_notepad(store: &CronStore, job_id: &str) -> Result<usize> {
    if !path(store).exists() {
        return Ok(0);
    }
    txn(store, |c| {
        Ok(c.execute("DELETE FROM cron_notepad WHERE job_id=?", [job_id])?)
    })
}

/// `render_notepad_section`: `""` for an empty notepad (byte-identical prompts).
pub fn render_notepad_section(store: &CronStore, job_id: &str) -> String {
    let notes = match list_notes(store, job_id) {
        Ok(n) if !n.is_empty() => n,
        _ => return String::new(),
    };
    let lines: Vec<String> = notes
        .iter()
        .map(|n| {
            format!(
                "- {}: {}",
                n["key"].as_str().unwrap_or(""),
                n["value"].as_str().unwrap_or("")
            )
        })
        .collect();
    format!(
        "## Job notepad (persistent across runs)\nThis durable scratchpad survives between scheduled runs of this job. Update it via the CLI, e.g.:\n`hermes cron notepad {job_id} set <key> <value>` (also: get/delete/list; `hermes cron notepad {job_id} delete <key>` removes an entry).\n\n{}\n\n",
        lines.join("\n")
    )
}
