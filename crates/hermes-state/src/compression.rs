//! Compression and turn coordination on the store: compression locks and turn leases
//! (`authority/coordination.py`), rotation publication (`publish_compression_child`), in-place compaction
//! (`archive_and_compact`) and transcript replacement (`replace_messages`).

use crate::lineage::turn_lease_key;
use crate::messages::{
    active_transcript_counts, check_mutation_guards, clone_message_rows, finish_rows,
    insert_prepared, prepare_rows,
};
use crate::sessions::{merge_model_config, parse_model_config, store_system_prompt, truthy};
use crate::store::Patience;
use crate::{Error, Record, Result, Store, now, pyfmt, query_records, rec_str};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

/// End reasons written by automatic cleanup, which a live compression may clear (`_AUTOMATIC_END_REASONS`).
pub const AUTOMATIC_END_REASONS: [&str; 8] = [
    "agent_close",
    "ws_orphan_reap",
    "superseded_by_resume",
    "startup_orphan_reap",
    "tui_shutdown",
    "ws_disconnect",
    "idle_timeout",
    "lru_evict",
];
/// Conversation-level `model_config` keys a compression continuation carries (`_CONVERSATION_MODEL_CONFIG_KEYS`).
const CONVERSATION_MODEL_CONFIG_KEYS: [&str; 6] = [
    "onboarding_run",
    "prompt_refresh_epoch",
    "_chat_adopted",
    "cron_inbox",
    "cron_inbox_continued",
    "_worktrees",
];
const TURN_LEASE_SWEEP_GRACE_SECONDS: f64 = 86_400.0;

/// The rotation handoff of `publish_compression_child`.
#[derive(Debug, Default)]
pub struct CompressionChild<'a> {
    /// Ended parent (closed with `end_reason='compression'`).
    pub parent_session_id: &'a str,
    /// New child id.
    pub child_session_id: &'a str,
    /// Child source label.
    pub source: &'a str,
    /// Child model.
    pub model: Option<&'a str>,
    /// Child `model_config` (conversation keys of the parent are carried under it).
    pub model_config: Option<Record>,
    /// Child system prompt.
    pub system_prompt: Option<&'a str>,
    /// Child cwd (default: the parent's).
    pub cwd: Option<&'a str>,
    /// Child profile (default: the parent's, then the store's).
    pub profile_name: Option<&'a str>,
    /// Holder that must own the parent's compression lock (None skips the lease check).
    pub compression_lock_holder: Option<&'a str>,
    /// Parent's newest row already represented in the handoff; later active rows are cloned after it.
    pub watermark: Option<i64>,
    /// Upper bound of the cloned foreign tail.
    pub watermark_ceiling: Option<i64>,
}

/// `_claim_lease_row`: reclaim a stale holder's row, claim ours, confirm ownership.
fn claim_lease_row(
    c: &Connection,
    table: &str,
    key_col: &str,
    key: &str,
    holder: &str,
    t: f64,
    expires: f64,
) -> Result<bool> {
    let row: Option<(String, f64)> = c
        .query_row(
            &format!("SELECT holder, expires_at FROM {table} WHERE {key_col} = ?"),
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // ponytail: stale = expired only (upstream also reclaims provably dead local holder processes).
    if let Some((h, e)) = row
        && e <= t
    {
        c.execute(
            &format!("DELETE FROM {table} WHERE {key_col} = ? AND holder = ?"),
            params![key, h],
        )?;
        tracing::warn!("Reclaimed stale {table} row for {key} (holder={h})");
    }
    c.execute(
        &format!("INSERT OR IGNORE INTO {table} ({key_col}, holder, acquired_at, expires_at) VALUES (?, ?, ?, ?)"),
        params![key, holder, t, expires],
    )?;
    let owner: Option<String> = c
        .query_row(
            &format!("SELECT holder FROM {table} WHERE {key_col} = ?"),
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(owner.as_deref() == Some(holder))
}

/// Row ids selected by `sql`.
fn tail_ids(c: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> Result<Vec<i64>> {
    let mut stmt = c.prepare(sql)?;
    Ok(stmt
        .query_map(p, |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The caller must own a live compression lock on `session_id` (no holder skips the check).
fn require_compression_lock(c: &Connection, session_id: &str, holder: Option<&str>) -> Result<()> {
    let Some(holder) = holder else { return Ok(()) };
    let lock: Option<(String, f64)> = c
        .query_row(
            "SELECT holder, expires_at FROM compression_locks WHERE session_id = ?",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if lock.is_some_and(|(h, e)| h == holder && e > now()) {
        Ok(())
    } else {
        Err(Error::CompressionInProgress(session_id.to_string()))
    }
}

impl Store {
    /// Try to take the session's compression lock for `holder`; false when another live holder owns it.
    pub fn try_acquire_compression_lock(
        &self,
        session_id: &str,
        holder: &str,
        ttl_seconds: f64,
    ) -> Result<bool> {
        if session_id.is_empty() {
            return Ok(false);
        }
        let t = now();
        self.write(|c| {
            claim_lease_row(
                c,
                "compression_locks",
                "session_id",
                session_id,
                holder,
                t,
                t + ttl_seconds,
            )
        })
    }

    /// Extend the compression lock `holder` owns.
    pub fn refresh_compression_lock(
        &self,
        session_id: &str,
        holder: &str,
        ttl_seconds: f64,
    ) -> Result<bool> {
        let expires = now() + ttl_seconds;
        self.write(|c| {
            Ok(c.execute(
                "UPDATE compression_locks SET expires_at = ? WHERE session_id = ? AND holder = ?",
                params![expires, session_id, holder],
            )? > 0)
        })
    }

    /// Release the compression lock `holder` owns.
    pub fn release_compression_lock(&self, session_id: &str, holder: &str) -> Result<()> {
        self.write(|c| {
            c.execute(
                "DELETE FROM compression_locks WHERE session_id = ? AND holder = ?",
                params![session_id, holder],
            )?;
            Ok(())
        })
    }

    /// Live compression lock holder.
    pub fn get_compression_lock_holder(&self, session_id: &str) -> Result<Option<String>> {
        let t = now();
        self.read(|c| {
            Ok(c.query_row(
                "SELECT holder FROM compression_locks WHERE session_id = ? AND expires_at >= ?",
                params![session_id, t],
                |r| r.get(0),
            )
            .optional()?)
        })
    }

    /// Take the conversation's turn lease for `holder` (keyed on the compression root).
    pub fn try_acquire_turn_lease(
        &self,
        session_id: &str,
        holder: &str,
        ttl_seconds: f64,
    ) -> Result<bool> {
        if session_id.is_empty() || holder.is_empty() {
            return Ok(false);
        }
        let t = now();
        let expires = t + ttl_seconds.max(0.1);
        self.write(|c| {
            c.execute(
                "DELETE FROM session_turn_leases WHERE expires_at < ?",
                [t - TURN_LEASE_SWEEP_GRACE_SECONDS],
            )?;
            let key = turn_lease_key(c, session_id)?;
            claim_lease_row(
                c,
                "session_turn_leases",
                "conversation_id",
                &key,
                holder,
                t,
                expires,
            )
        })
    }

    /// Extend the turn lease `holder` owns.
    pub fn refresh_turn_lease(
        &self,
        session_id: &str,
        holder: &str,
        ttl_seconds: f64,
    ) -> Result<bool> {
        if session_id.is_empty() || holder.is_empty() {
            return Ok(false);
        }
        let expires = now() + ttl_seconds.max(0.1);
        self.write(|c| {
            let key = turn_lease_key(c, session_id)?;
            Ok(c.execute(
                "UPDATE session_turn_leases SET expires_at = ? WHERE conversation_id = ? AND holder = ?",
                params![expires, key, holder],
            )? > 0)
        })
    }

    /// Release the turn lease `holder` owns.
    pub fn release_turn_lease(&self, session_id: &str, holder: &str) -> Result<()> {
        if session_id.is_empty() || holder.is_empty() {
            return Ok(());
        }
        self.write(|c| {
            let key = turn_lease_key(c, session_id)?;
            c.execute(
                "DELETE FROM session_turn_leases WHERE conversation_id = ? AND holder = ?",
                params![key, holder],
            )?;
            Ok(())
        })
    }

    /// Expiry of the turn lease `holder` owns.
    pub fn turn_lease_expires_at(&self, session_id: &str, holder: &str) -> Result<Option<f64>> {
        self.read(|c| {
            let key = turn_lease_key(c, session_id)?;
            Ok(c.query_row(
                "SELECT expires_at FROM session_turn_leases WHERE conversation_id = ? AND holder = ?",
                params![key, holder],
                |r| r.get(0),
            )
            .optional()?)
        })
    }

    /// Highest active row id of the session (the compression-start watermark), 0 when empty.
    pub fn get_active_message_watermark(&self, session_id: &str) -> Result<i64> {
        self.read(|c| {
            Ok(c.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM messages WHERE session_id = ? AND active = 1",
                [session_id],
                |r| r.get(0),
            )?)
        })
    }

    /// Atomically close a parent and publish its compression child with the handoff `messages`; the
    /// parent's concurrent tail above `watermark` is cloned after the handoff. Identity is stamped onto
    /// `messages`.
    pub fn publish_compression_child(
        &self,
        p: &CompressionChild<'_>,
        messages: &mut [Record],
    ) -> Result<()> {
        if messages.is_empty() {
            return Err(Error::Invalid(
                "Compression child handoff must not be empty".into(),
            ));
        }
        let mut done = None;
        let res = self.write_with(Patience::Transcript, |c| {
            let parent_id = p.parent_session_id;
            require_compression_lock(c, parent_id, p.compression_lock_holder)?;
            let Some(parent) = query_records(
                c,
                "SELECT ended_at, end_reason, cwd, git_branch, git_repo_root, user_id, session_key, chat_id, chat_type, \
                 thread_id, display_name, origin_json, profile_name, tool_names, archived, auto_archived, pinned, \
                 model_config, created_source, project_id FROM sessions WHERE id = ?",
                [parent_id],
            )?
            .into_iter()
            .next() else {
                return Err(Error::NotFound);
            };
            if !parent.get("ended_at").is_none_or(Value::is_null) {
                if !rec_str(&parent, "end_reason").is_some_and(|r| AUTOMATIC_END_REASONS.contains(&r)) {
                    return Err(Error::Invalid(format!("Compression parent already ended: {parent_id}")));
                }
                c.execute("UPDATE sessions SET ended_at = NULL, end_reason = NULL WHERE id = ?", [parent_id])?;
            }
            let cfg_in = p.model_config.clone().unwrap_or_default();
            let continuation = !cfg_in.contains_key("_branched_from") && !cfg_in.contains_key("_reset_from");
            let mut cfg: Record = if continuation {
                parse_model_config(rec_str(&parent, "model_config"))
                    .into_iter()
                    .filter(|(k, _)| CONVERSATION_MODEL_CONFIG_KEYS.contains(&k.as_str()))
                    .collect()
            } else {
                Record::new()
            };
            cfg.extend(cfg_in.clone());
            let surface = |l: Option<&str>| match l {
                None | Some("" | "local" | "unknown") => None,
                Some("gui") => Some("desktop".to_string()),
                Some(l) => Some(l.to_string()),
            };
            let created = surface(rec_str(&parent, "created_source")).or_else(|| surface(Some(p.source)));
            let hash = store_system_prompt(c, p.system_prompt)?;
            let pv = |k: &str| parent.get(k).map_or(rusqlite::types::Value::Null, crate::sessions::json_param);
            let flag = |k: &str| if continuation { parent.get(k).and_then(Value::as_i64).unwrap_or(0) } else { 0 };
            c.execute(
                "INSERT INTO sessions (id, source, created_source, model, model_config, system_prompt, system_prompt_hash, \
                 tool_names, parent_session_id, cwd, git_branch, git_repo_root, profile_name, user_id, session_key, chat_id, \
                 chat_type, thread_id, display_name, origin_json, pinned, started_at, archived, auto_archived, project_id) \
                 VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    p.child_session_id,
                    p.source,
                    created,
                    p.model,
                    (!cfg.is_empty()).then(|| pyfmt::json_dumps(&Value::Object(cfg.clone()), false)),
                    hash,
                    pv("tool_names"),
                    parent_id,
                    p.cwd.map_or_else(|| pv("cwd"), |s| rusqlite::types::Value::Text(s.into())),
                    pv("git_branch"),
                    pv("git_repo_root"),
                    p.profile_name
                        .map(str::to_string)
                        .or_else(|| rec_str(&parent, "profile_name").map(str::to_string))
                        .or(self.profile_name.clone()),
                    pv("user_id"),
                    pv("session_key"),
                    pv("chat_id"),
                    pv("chat_type"),
                    pv("thread_id"),
                    pv("display_name"),
                    pv("origin_json"),
                    flag("pinned"),
                    now(),
                    flag("archived"),
                    flag("auto_archived"),
                    if cfg_in.contains_key("_reset_from") { rusqlite::types::Value::Null } else { pv("project_id") },
                ],
            )?;
            carry_parent_timestamps(c, parent_id, messages)?;
            let prepared = prepare_rows(p.child_session_id, messages);
            let ids = insert_prepared(c, &prepared)?;
            let (mut total, mut calls) = (ids.len() as i64, prepared.tool_calls);
            if let Some(wm) = p.watermark {
                let ceiling = p.watermark_ceiling.unwrap_or(i64::MAX);
                let tail = tail_ids(
                    c,
                    "SELECT id FROM messages WHERE session_id = ? AND active = 1 AND id > ? AND id <= ? ORDER BY id",
                    &[&parent_id, &wm, &ceiling],
                )?;
                calls += clone_message_rows(c, &tail, Some(p.child_session_id))?;
                total += tail.len() as i64;
            }
            c.execute(
                "UPDATE sessions SET message_count = ?, tool_call_count = ? WHERE id = ?",
                params![total, calls, p.child_session_id],
            )?;
            let updated = c.execute(
                "UPDATE sessions SET ended_at = ?, end_reason = 'compression' WHERE id = ? AND ended_at IS NULL",
                params![now(), parent_id],
            )?;
            if updated != 1 {
                return Err(Error::Invalid(format!("Compression parent changed during publication: {parent_id}")));
            }
            done = Some((prepared, ids));
            Ok(())
        });
        if let Some((prepared, ids)) = done {
            finish_rows(messages, &prepared, &ids);
        }
        res
    }

    /// Non-destructive in-place compaction: active rows (up to `watermark`) become `active=0, compacted=1`,
    /// `compacted` is inserted as the new live transcript, and rows above `watermark` are cloned after it.
    /// Returns the new active count.
    // ponytail: no covered-id proof, carried-tail rewind flags or display re-fold (coverage.py); the
    // watermark path only. Upgrade when micro-compaction lands.
    pub fn archive_and_compact(
        &self,
        session_id: &str,
        compacted: &mut [Record],
        watermark: Option<i64>,
        lock_holder: Option<&str>,
        model_config_patch: Option<&Record>,
    ) -> Result<i64> {
        let mut done = None;
        let res = self.write_with(Patience::Transcript, |c| {
            require_compression_lock(c, session_id, lock_holder)?;
            let patched = match model_config_patch {
                Some(patch) => {
                    let raw: Option<String> = c
                        .query_row("SELECT model_config FROM sessions WHERE id = ?", [session_id], |r| r.get(0))
                        .optional()?
                        .ok_or(Error::NotFound)?;
                    Some(merge_model_config(raw.as_deref(), patch))
                }
                None => None,
            };
            let tail = match watermark {
                Some(wm) => tail_ids(
                    c,
                    "SELECT id FROM messages WHERE session_id = ? AND active = 1 AND id > ? ORDER BY id",
                    &[&session_id, &wm],
                )?,
                None => Vec::new(),
            };
            c.execute("UPDATE messages SET active = 0, compacted = 1 WHERE session_id = ? AND active = 1", [session_id])?;
            let prepared = prepare_rows(session_id, compacted);
            let ids = insert_prepared(c, &prepared)?;
            let mut inserted = ids.len() as i64;
            let mut calls = prepared.tool_calls;
            if !tail.is_empty() {
                calls += clone_message_rows(c, &tail, None)?;
                inserted += tail.len() as i64;
                // The originals of re-sequenced rows are superseded duplicates: rewind flags.
                for id in &tail {
                    c.execute("UPDATE messages SET active = 0, compacted = 0 WHERE id = ?", [id])?;
                }
            }
            match &patched {
                Some(cfg) => c.execute(
                    "UPDATE sessions SET message_count = ?, tool_call_count = ?, model_config = ? WHERE id = ?",
                    params![inserted, calls, cfg, session_id],
                )?,
                None => c.execute(
                    "UPDATE sessions SET message_count = ?, tool_call_count = ? WHERE id = ?",
                    params![inserted, calls, session_id],
                )?,
            };
            done = Some((prepared, ids));
            Ok(inserted)
        });
        if let Some((prepared, ids)) = done {
            finish_rows(compacted, &prepared, &ids);
        }
        res
    }

    /// Atomically replace a session's messages (`active_only` spares soft-archived rows); with
    /// `reject_active_turn_lease` a live lease/lock refuses the rewrite.
    // ponytail: the destructive modes only (no `archive_dropped` kept-prefix rewind mode).
    pub fn replace_messages(
        &self,
        session_id: &str,
        messages: &mut [Record],
        active_only: bool,
        reject_active_turn_lease: bool,
    ) -> Result<()> {
        let mut done = None;
        let res = self.write_with(Patience::Transcript, |c| {
            if reject_active_turn_lease {
                check_mutation_guards(c, session_id)?;
            }
            let ended: Option<(Option<f64>, Option<String>)> = c
                .query_row(
                    "SELECT ended_at, end_reason FROM sessions WHERE id = ?",
                    [session_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if !reject_active_turn_lease
                && matches!(&ended, Some((Some(_), Some(r))) if r == "compression")
            {
                return Err(Error::CompressionClosed(session_id.to_string()));
            }
            let filter = if active_only { " AND active = 1" } else { "" };
            c.execute(
                &format!("DELETE FROM messages WHERE session_id = ?{filter}"),
                [session_id],
            )?;
            let prepared = prepare_rows(session_id, messages);
            let ids = insert_prepared(c, &prepared)?;
            c.execute(
                "UPDATE sessions SET message_count = ?, tool_call_count = ? WHERE id = ?",
                params![ids.len() as i64, prepared.tool_calls, session_id],
            )?;
            done = Some((prepared, ids));
            Ok(())
        });
        if let Some((prepared, ids)) = done {
            finish_rows(messages, &prepared, &ids);
        }
        res
    }

    /// Delete every row of a session and zero its counters.
    pub fn clear_messages(&self, session_id: &str) -> Result<()> {
        self.write(|c| {
            c.execute("DELETE FROM messages WHERE session_id = ?", [session_id])?;
            c.execute(
                "UPDATE sessions SET message_count = 0, tool_call_count = 0 WHERE id = ?",
                [session_id],
            )?;
            Ok(())
        })
    }

    /// Recompute `message_count`/`tool_call_count` from the active rows.
    pub fn recount_session(&self, session_id: &str) -> Result<(i64, i64)> {
        self.write(|c| {
            let counts = active_transcript_counts(c, session_id)?;
            c.execute(
                "UPDATE sessions SET message_count = ?, tool_call_count = ? WHERE id = ?",
                params![counts.0, counts.1, session_id],
            )?;
            Ok(counts)
        })
    }
}

/// `_carry_parent_timestamps`: carried handoff rows without a timestamp adopt their parent original's.
fn carry_parent_timestamps(c: &Connection, parent_id: &str, messages: &mut [Record]) -> Result<()> {
    let missing: Vec<usize> = (0..messages.len())
        .filter(|i| {
            messages[*i]
                .get("timestamp")
                .and_then(Value::as_f64)
                .is_none_or(|t| !(0.0..=4.2e9).contains(&t))
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let donors = query_records(
        c,
        "SELECT role, content, timestamp, tool_call_id, tool_calls, tool_name FROM messages \
         WHERE session_id = ? AND active = 1 ORDER BY id",
        [parent_id],
    )?;
    let mut used = vec![false; donors.len()];
    for i in missing {
        let msg = &messages[i];
        let content = match crate::messages::encode_content(msg.get("content")) {
            rusqlite::types::Value::Text(t) => Value::String(t),
            rusqlite::types::Value::Integer(n) => n.into(),
            rusqlite::types::Value::Real(f) => f.into(),
            _ => Value::Null,
        };
        let tool_calls = match msg.get("tool_calls") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Array(Vec::new())),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let tc_text = if truthy(&tool_calls) {
            Value::String(pyfmt::json_dumps(&tool_calls, false))
        } else {
            Value::Null
        };
        let null = &Value::Null;
        let key = |d: &Record| {
            d.get("role").and_then(Value::as_str)
                == Some(msg.get("role").and_then(Value::as_str).unwrap_or("unknown"))
                && d.get("content").unwrap_or(null) == &content
                && d.get("tool_call_id").unwrap_or(null) == msg.get("tool_call_id").unwrap_or(null)
                && d.get("tool_calls").unwrap_or(null) == &tc_text
                && d.get("tool_name").unwrap_or(null) == msg.get("tool_name").unwrap_or(null)
        };
        if let Some(j) = (0..donors.len()).find(|j| !used[*j] && key(&donors[*j])) {
            used[j] = true;
            if let Some(ts) = donors[j].get("timestamp").cloned() {
                messages[i].insert("timestamp".into(), ts);
            }
        }
    }
    Ok(())
}
