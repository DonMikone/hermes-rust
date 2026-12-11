//! Durable delivery-obligation ledger for final replies (upstream `gateway/delivery_ledger.py` +
//! `persistence/sqlite/gateway/_delivery_ledger.py`): rows in `state.db` `delivery_obligations`,
//! owned by `(pid, process start time)` so a crash between finalize and platform ACK never loses
//! (or silently duplicates) a reply. Shared byte-compatibly with a Python gateway.

use crate::hex;
use crate::platform::{classify_send_error, is_chat_level_not_found};
use crate::status;
use hermes_state::Store;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const MAX_ATTEMPTS: i64 = 3;
pub const STALE_AFTER_SECONDS: f64 = 24.0 * 3600.0;
pub const RETENTION_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
pub const MAX_ROWS: i64 = 500;
pub const RECOVERED_MARKER: &str =
    "♻️ Recovered reply — the gateway restarted during delivery, so this may be a duplicate:\n\n";
pub const RECONNECTED_MARKER: &str = "♻️ Recovered reply — the messaging platform reconnected after the original delivery failed, so this may be a duplicate:\n\n";
pub const FLOOD_MARKER: &str = "♻️ Recovered reply — the messaging platform's rate limit refused the original, so part of it may already have arrived above:\n\n";
const RETRY_BACKOFF_SECONDS: [f64; 2] = [30.0, 120.0];
const FLOOD_PREFIX: &str = "flood_control:";
const FLOOD_DEFAULT: f64 = 60.0;
pub const FLOOD_RETRY_CAP_SECONDS: f64 = 900.0;

/// `sha256(f"{session_key}|{message_ref}|{content}")[:24]`.
pub fn compute_obligation_id(session_key: &str, message_ref: &str, content: &str) -> String {
    hex(&Sha256::digest(format!("{session_key}|{message_ref}|{content}").as_bytes())[..12])
}

fn raw_flood_wait(text: &str) -> Option<f64> {
    let t = text.to_lowercase();
    let i = t.find("flood control exceeded")?;
    let rest = &t[i..];
    let j = rest.find("retry in")? + "retry in".len();
    let num: String = rest[j..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse().ok()
}

/// A flood refusal (`flood_control:<s>` or the platform's own wording).
pub fn is_flood_error(e: &str) -> bool {
    let t = e.trim().to_lowercase();
    t.starts_with(FLOOD_PREFIX) || raw_flood_wait(&t).is_some()
}

/// The wait the platform asked for.
pub fn flood_wait_seconds(e: &str) -> f64 {
    let t = e.trim().to_lowercase();
    let w = match t.strip_prefix(FLOOD_PREFIX) {
        Some(n) => n.trim().parse().unwrap_or(FLOOD_DEFAULT),
        None => raw_flood_wait(&t).unwrap_or(FLOOD_DEFAULT),
    };
    if w > 0.0 { w } else { FLOOD_DEFAULT }
}

/// Whole-chat death (`classify_dead_error`): forbidden, or a chat-level not_found.
pub fn is_dead_error(e: &str) -> bool {
    let kind = classify_send_error(e);
    kind == "forbidden" || (kind == "not_found" && is_chat_level_not_found(e))
}

/// Earliest resend of a failed row, or `None` when the runtime must leave it alone.
pub fn retry_not_before(updated_at: f64, last_error: &str, attempts: i64) -> Option<f64> {
    if is_flood_error(last_error) {
        return Some(updated_at + flood_wait_seconds(last_error));
    }
    if last_error.trim().eq_ignore_ascii_case("send_path_degraded") {
        return Some(updated_at);
    }
    if is_dead_error(last_error) || attempts >= MAX_ATTEMPTS - 1 {
        return None;
    }
    Some(updated_at + RETRY_BACKOFF_SECONDS[attempts.max(0) as usize])
}

/// A row claimed for redelivery.
#[derive(Clone, Debug, PartialEq)]
pub struct Claimed {
    pub obligation_id: String,
    pub session_key: String,
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub content: String,
    /// Marker to prefix (`None` = redeliver plainly).
    pub marker: Option<&'static str>,
    pub profile: String,
    /// Adopted inside a flood wait (no attempt spent); resend at `not_before`.
    pub not_before: Option<f64>,
}

impl Claimed {
    /// Text to send.
    pub fn text(&self) -> String {
        format!("{}{}", self.marker.unwrap_or(""), self.content)
    }
}

fn ensure_table(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS delivery_obligations (
            obligation_id TEXT PRIMARY KEY,
            session_key TEXT NOT NULL,
            platform TEXT NOT NULL,
            chat_id TEXT NOT NULL,
            thread_id TEXT,
            content TEXT NOT NULL,
            state TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL,
            owner_pid INTEGER,
            owner_started_at INTEGER,
            last_error TEXT,
            adapter_profile TEXT
        )",
    )?;
    let has_profile = c
        .prepare("PRAGMA table_info(delivery_obligations)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .flatten()
        .any(|n| n == "adapter_profile");
    if !has_profile {
        c.execute(
            "ALTER TABLE delivery_obligations ADD COLUMN adapter_profile TEXT",
            [],
        )?;
    }
    Ok(())
}

fn prune(c: &Connection, now: f64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM delivery_obligations WHERE state IN ('delivered', 'abandoned') AND updated_at < ?1",
        [now - RETENTION_SECONDS],
    )?;
    let total: i64 = c.query_row("SELECT COUNT(*) FROM delivery_obligations", [], |r| {
        r.get(0)
    })?;
    if total > MAX_ROWS {
        c.execute(
            "DELETE FROM delivery_obligations WHERE obligation_id IN (
                SELECT obligation_id FROM delivery_obligations
                ORDER BY CASE state WHEN 'delivered' THEN 0 WHEN 'abandoned' THEN 1 ELSE 2 END, updated_at ASC
                LIMIT ?1)",
            [total - MAX_ROWS],
        )?;
    }
    Ok(())
}

/// This process's owner stamp.
pub fn owner_stamp() -> (i64, Option<i64>) {
    let pid = std::process::id() as i64;
    (pid, status::process_start_time(pid))
}

fn owner_alive(pid: Option<i64>, started: Option<i64>) -> bool {
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return false;
    };
    match status::process_start_time(pid) {
        None => status::pid_exists(pid),
        Some(cur) => started.is_none_or(|s| (cur - s).abs() <= 200),
    }
}

/// The ledger over a `state.db` writer.
#[derive(Clone)]
pub struct DeliveryLedger {
    store: Arc<Store>,
    /// The table exists (created / migrated once per ledger, like upstream's setup).
    ready: Arc<std::sync::OnceLock<()>>,
}

impl DeliveryLedger {
    pub fn new(store: Arc<Store>) -> Self {
        DeliveryLedger {
            store,
            ready: Arc::default(),
        }
    }

    fn write<T>(&self, f: impl Fn(&Connection) -> rusqlite::Result<T>) -> hermes_state::Result<T> {
        let fresh = self.ready.get().is_none();
        let r = self.store.write(|c| {
            if fresh {
                ensure_table(c)?;
            }
            Ok(f(c)?)
        });
        if fresh && r.is_ok() {
            let _ = self.ready.set(());
        }
        r
    }

    /// Record a final reply as owed (`pending`), pruning old rows.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        obligation_id: &str,
        session_key: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        content: &str,
        adapter_profile: Option<&str>,
    ) -> hermes_state::Result<()> {
        let (pid, started) = owner_stamp();
        let now = hermes_state::now();
        let profile = adapter_profile
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or("default")
            .to_string();
        self.write(|c| {
            c.execute(
                "INSERT OR REPLACE INTO delivery_obligations
                 (obligation_id, session_key, platform, chat_id, thread_id, content, state, attempts,
                  created_at, updated_at, owner_pid, owner_started_at, adapter_profile)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 0, ?7, ?7, ?8, ?9, ?10)",
                params![obligation_id, session_key, platform, chat_id, thread_id, content, now, pid, started, profile],
            )?;
            prune(c, now)
        })
    }

    fn update_state(&self, id: &str, state: &str, error: &str) -> hermes_state::Result<()> {
        let err: Option<String> = (!error.is_empty()).then(|| error.chars().take(500).collect());
        self.write(|c| {
            c.execute(
                "UPDATE delivery_obligations SET state=?1, updated_at=?2, last_error=?3 WHERE obligation_id=?4",
                params![state, hermes_state::now(), err, id],
            )
            .map(|_| ())
        })
    }

    pub fn mark_attempting(&self, id: &str) -> hermes_state::Result<()> {
        self.update_state(id, "attempting", "")
    }
    pub fn mark_delivered(&self, id: &str) -> hermes_state::Result<()> {
        self.update_state(id, "delivered", "")
    }
    pub fn mark_failed(&self, id: &str, error: &str) -> hermes_state::Result<()> {
        self.update_state(id, "failed", error)
    }

    /// State of one row.
    pub fn state(&self, id: &str) -> hermes_state::Result<Option<(String, i64)>> {
        self.write(|c| {
            c.query_row(
                "SELECT state, attempts FROM delivery_obligations WHERE obligation_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
    }

    /// Boot sweep: claim undelivered rows of dead owners on `deliverable` platforms.
    pub fn sweep_recoverable(&self, deliverable: &[&str]) -> hermes_state::Result<Vec<Claimed>> {
        let (pid, started) = owner_stamp();
        let now = hermes_state::now();
        self.write(|c| {
            type Row = (String, String, String, String, Option<String>, String, String, i64, f64, Option<i64>, Option<i64>, Option<String>, Option<String>, f64);
            let rows: Vec<Row> = c
                .prepare(
                    "SELECT obligation_id, session_key, platform, chat_id, thread_id, content, state, attempts,
                            created_at, owner_pid, owner_started_at, adapter_profile, last_error, updated_at
                     FROM delivery_obligations WHERE state IN ('pending', 'attempting', 'failed')",
                )?
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut out = Vec::new();
            for (oid, key, platform, chat, thread, content, state, attempts, created, opid, ostart, profile, last_error, updated) in rows {
                if owner_alive(opid, ostart) {
                    continue;
                }
                if attempts >= MAX_ATTEMPTS || now - created > STALE_AFTER_SECONDS {
                    c.execute("UPDATE delivery_obligations SET state='abandoned', updated_at=?1 WHERE obligation_id=?2", params![now, oid])?;
                    continue;
                }
                if !deliverable.contains(&platform.as_str()) {
                    continue;
                }
                let profile = profile.unwrap_or_else(|| "default".into());
                let err = last_error.unwrap_or_default();
                let flood = state == "failed" && is_flood_error(&err);
                if flood && now < updated + flood_wait_seconds(&err) {
                    let n = c.execute(
                        "UPDATE delivery_obligations SET owner_pid=?1, owner_started_at=?2,
                         adapter_profile=COALESCE(adapter_profile, 'default')
                         WHERE obligation_id=?3 AND (owner_pid IS ?4 OR owner_pid=?4)",
                        params![pid, started, oid, opid],
                    )?;
                    if n > 0 {
                        out.push(Claimed {
                            obligation_id: oid,
                            session_key: key,
                            platform,
                            chat_id: chat,
                            thread_id: thread,
                            content,
                            marker: None,
                            profile,
                            not_before: Some(updated + flood_wait_seconds(&err)),
                        });
                    }
                    continue;
                }
                let n = c.execute(
                    "UPDATE delivery_obligations SET owner_pid=?1, owner_started_at=?2, attempts=attempts+1, updated_at=?3,
                     adapter_profile=COALESCE(adapter_profile, 'default'), state='attempting',
                     last_error=CASE WHEN ?4 THEN NULL ELSE last_error END
                     WHERE obligation_id=?5 AND (owner_pid IS ?6 OR owner_pid=?6)",
                    params![pid, started, now, flood, oid, opid],
                )?;
                if n > 0 {
                    let needs = state != "pending" || attempts > 0;
                    out.push(Claimed {
                        obligation_id: oid,
                        session_key: key,
                        platform,
                        chat_id: chat,
                        thread_id: thread,
                        content,
                        marker: needs.then_some(if flood { FLOOD_MARKER } else { RECOVERED_MARKER }),
                        profile,
                        not_before: None,
                    });
                }
            }
            Ok(out)
        })
    }

    /// Runtime retry: this process's due failed rows on `platform` (after a reconnect or timer).
    pub fn sweep_failed_for_runtime(
        &self,
        platform: &str,
        profile: Option<&str>,
    ) -> hermes_state::Result<Vec<Claimed>> {
        let (pid, started) = owner_stamp();
        let Some(started) = started else {
            return Ok(Vec::new());
        };
        let expected = match profile {
            None | Some("") | Some("default") => "default".to_string(),
            Some(p) => p.to_string(),
        };
        let now = hermes_state::now();
        self.write(|c| {
            type Row = (String, String, String, Option<String>, String, i64, f64, Option<String>, Option<String>, f64, Option<i64>, Option<i64>);
            let rows: Vec<Row> = c
                .prepare(
                    "SELECT obligation_id, session_key, chat_id, thread_id, content, attempts, created_at,
                            last_error, adapter_profile, updated_at, owner_pid, owner_started_at
                     FROM delivery_obligations WHERE state='failed' AND platform=?1",
                )?
                .query_map([platform], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut out = Vec::new();
            for (oid, key, chat, thread, content, attempts, created, last_error, aprof, updated, opid, ostart) in rows {
                if aprof.as_deref() != Some(expected.as_str()) || opid != Some(pid) || ostart != Some(started) {
                    continue;
                }
                let err = last_error.unwrap_or_default();
                if attempts >= MAX_ATTEMPTS || now - created > STALE_AFTER_SECONDS {
                    c.execute(
                        "UPDATE delivery_obligations SET state='abandoned', updated_at=?1 WHERE obligation_id=?2 AND state='failed'",
                        params![now, oid],
                    )?;
                    continue;
                }
                match retry_not_before(updated, &err, attempts) {
                    Some(nb) if now >= nb => {}
                    _ => continue,
                }
                let n = c.execute(
                    "UPDATE delivery_obligations SET state='attempting', attempts=attempts+1, updated_at=?1, last_error=NULL
                     WHERE obligation_id=?2 AND state='failed' AND owner_pid IS ?3 AND owner_started_at IS ?4",
                    params![now, oid, pid, started],
                )?;
                if n > 0 {
                    out.push(Claimed {
                        obligation_id: oid,
                        session_key: key,
                        platform: platform.to_string(),
                        chat_id: chat,
                        thread_id: thread,
                        content,
                        marker: Some(if is_flood_error(&err) { FLOOD_MARKER } else { RECONNECTED_MARKER }),
                        profile: expected.clone(),
                        not_before: None,
                    });
                }
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> (tempfile::TempDir, DeliveryLedger) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(tmp.path().join("state.db"), Default::default()).unwrap());
        (tmp, DeliveryLedger::new(store))
    }

    // upstream tests/contracts/authority/test_delivery_ledger_contract.py, tests/gateway/test_delivery_ledger*.py
    #[test]
    fn obligation_id_is_stable_and_scoped() {
        let a = compute_obligation_id("agent:main:telegram:dm:1", "m1", "hi");
        assert_eq!(a.len(), 24);
        assert_eq!(
            a,
            compute_obligation_id("agent:main:telegram:dm:1", "m1", "hi")
        );
        assert_ne!(
            a,
            compute_obligation_id("agent:main:telegram:dm:1:7", "m1", "hi")
        );
    }

    #[test]
    fn lifecycle_and_dead_owner_recovery() {
        let (_t, l) = ledger();
        l.record("o1", "k", "telegram", "1", None, "reply", None)
            .unwrap();
        assert_eq!(l.state("o1").unwrap(), Some(("pending".into(), 0)));
        l.mark_attempting("o1").unwrap();
        l.mark_delivered("o1").unwrap();
        assert_eq!(l.state("o1").unwrap().unwrap().0, "delivered");
        // Our own live rows are never claimed by the boot sweep.
        l.record("o2", "k", "telegram", "1", None, "pending reply", None)
            .unwrap();
        assert!(l.sweep_recoverable(&["telegram"]).unwrap().is_empty());
        // A dead owner's pending row is redelivered plainly; an attempting one with a marker.
        l.store
            .write(|c| {
                Ok(c.execute(
                    "UPDATE delivery_obligations SET owner_pid=999999999, owner_started_at=1",
                    [],
                )?)
            })
            .unwrap();
        l.store
            .write(|c| {
                Ok(c.execute(
                    "INSERT INTO delivery_obligations VALUES ('o3','k','telegram','1',NULL,'mid',  'attempting',0,?1,?1,999999999,1,NULL,'default')",
                    [hermes_state::now()],
                )?)
            })
            .unwrap();
        let claimed = l.sweep_recoverable(&["telegram", "discord"]).unwrap();
        let o2 = claimed.iter().find(|c| c.obligation_id == "o2").unwrap();
        assert_eq!(o2.marker, None);
        let o3 = claimed.iter().find(|c| c.obligation_id == "o3").unwrap();
        assert_eq!(o3.text(), format!("{RECOVERED_MARKER}mid"));
        assert_eq!(l.state("o3").unwrap(), Some(("attempting".into(), 1)));
    }

    #[test]
    fn runtime_retry_backoff_flood_and_dead_targets() {
        assert_eq!(retry_not_before(100.0, "flood_control:30", 0), Some(130.0));
        assert_eq!(
            retry_not_before(100.0, "Flood control exceeded. Retry in 185 seconds", 0),
            Some(285.0)
        );
        assert_eq!(
            retry_not_before(100.0, "send_path_degraded", 2),
            Some(100.0)
        );
        assert_eq!(
            retry_not_before(100.0, "Forbidden: bot was blocked by the user", 0),
            None
        );
        assert_eq!(
            retry_not_before(100.0, "Bad Request: message thread not found", 0),
            Some(130.0)
        );
        assert_eq!(retry_not_before(100.0, "timeout", 1), Some(220.0));
        assert_eq!(
            retry_not_before(100.0, "timeout", 2),
            None,
            "last attempt left to the boot sweep"
        );
        let (_t, l) = ledger();
        l.record("f1", "k", "discord", "1", None, "x", None)
            .unwrap();
        l.mark_failed("f1", "send_path_degraded").unwrap();
        let got = l.sweep_failed_for_runtime("discord", None).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].marker, Some(RECONNECTED_MARKER));
        assert_eq!(l.state("f1").unwrap(), Some(("attempting".into(), 1)));
    }
}
