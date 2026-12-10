//! Compression lineage: chain walks root→tip, tips, resume targets and the turn-lease conversation key
//! (`conversation/_store/compression.py`, `messages.py`).

use crate::sessions::get_session_on;
use crate::upstream_sql as sql;
use crate::{Record, Result, Store, rec_str};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

/// Defensive bound of every chain walk (`_CHAIN_CAP`).
pub const CHAIN_CAP: i64 = 1000;

/// Root-first chain from `session_id` through its live tip, one `_CHAIN_STEP_SQL` hop at a time.
pub(crate) fn compression_chain_on(c: &Connection, session_id: &str) -> Result<Vec<String>> {
    if session_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut chain = vec![session_id.to_string()];
    let mut current = session_id.to_string();
    for _ in 0..CHAIN_CAP {
        let next: Option<String> = c
            .query_row(sql::CHAIN_STEP, [&current], |r| r.get(0))
            .optional()?;
        match next {
            Some(child) if !child.is_empty() && !chain.contains(&child) => {
                chain.push(child.clone());
                current = child;
            }
            _ => break,
        }
    }
    Ok(chain)
}

/// `_is_explicit_fork_child_row`: a branch, delegate or tool child (with `include_reset`, a reset fork too).
/// Markers only count when they name `parent_session_id`.
pub fn is_explicit_fork_child_row(session: &Record, include_reset: bool) -> bool {
    if rec_str(session, "source") == Some("tool") {
        return true;
    }
    let cfg = match session.get("model_config") {
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(m)) => m,
            _ => return false,
        },
        Some(Value::Object(m)) => m.clone(),
        _ => return false,
    };
    let mut keys = vec!["_branched_from", "_delegate_from"];
    if include_reset {
        keys.push("_reset_from");
    }
    let markers: Vec<&Value> = keys.iter().filter_map(|k| cfg.get(*k)).collect();
    match session.get("parent_session_id").filter(|v| !v.is_null()) {
        Some(parent) => markers.contains(&parent),
        None => markers.iter().any(|m| !m.is_null()),
    }
}

fn is_compression_child_row(c: &Connection, child: &Record) -> Result<bool> {
    let Some(parent) = rec_str(child, "parent_session_id").filter(|p| !p.is_empty()) else {
        return Ok(false);
    };
    if is_explicit_fork_child_row(child, true) {
        return Ok(false);
    }
    Ok(
        get_session_on(c, parent)?
            .is_some_and(|p| rec_str(&p, "end_reason") == Some("compression")),
    )
}

/// `_resume_lineage_ids`: the verified compression lineage root→`session_id`, else just the session.
pub(crate) fn resume_lineage_ids_on(c: &Connection, session_id: &str) -> Result<Vec<String>> {
    let Some(mut current) = get_session_on(c, session_id)? else {
        return Ok(vec![session_id.to_string()]);
    };
    if session_id.is_empty() || is_explicit_fork_child_row(&current, false) {
        return Ok(vec![session_id.to_string()]);
    }
    let mut chain = vec![session_id.to_string()];
    while chain.len() < 100 && is_compression_child_row(c, &current)? {
        let parent_id = rec_str(&current, "parent_session_id")
            .unwrap_or_default()
            .to_string();
        let Some(parent) = get_session_on(c, &parent_id)? else {
            break;
        };
        if chain.contains(&parent_id) {
            break;
        }
        chain.push(parent_id);
        current = parent;
    }
    chain.reverse();
    Ok(chain)
}

/// `_session_turn_lease_key_on_conn`: walk compression parents to the conversation's lease key.
pub(crate) fn turn_lease_key(c: &Connection, session_id: &str) -> Result<String> {
    let row = |id: &str| -> Result<Option<Record>> {
        Ok(crate::query_records(
            c,
            "SELECT id, parent_session_id, source, model_config, end_reason FROM sessions WHERE id = ?",
            [id],
        )?
        .into_iter()
        .next())
    };
    let mut current = row(session_id)?;
    let mut seen = vec![session_id.to_string()];
    while let Some(cur) = &current {
        let Some(parent_id) = rec_str(cur, "parent_session_id").filter(|p| !p.is_empty()) else {
            break;
        };
        if seen.iter().any(|s| s == parent_id) || is_explicit_fork_child_row(cur, true) {
            break;
        }
        let parent = row(parent_id)?;
        if parent
            .as_ref()
            .is_none_or(|p| rec_str(p, "end_reason") != Some("compression"))
        {
            break;
        }
        seen.push(parent_id.to_string());
        current = parent;
    }
    Ok(current
        .and_then(|c| rec_str(&c, "id").map(str::to_string))
        .unwrap_or_else(|| session_id.to_string()))
}

impl Store {
    /// Compression chain root-first through the live tip (`[session_id]` without continuation).
    pub fn get_compression_chain(&self, session_id: &str) -> Result<Vec<String>> {
        self.read(|c| compression_chain_on(c, session_id))
    }

    /// Live tip of the compression chain (the input id when none).
    pub fn get_compression_tip(&self, session_id: &str) -> Result<String> {
        Ok(self
            .get_compression_chain(session_id)?
            .pop()
            .unwrap_or_else(|| session_id.to_string()))
    }

    /// Compression ancestors through tip, chronologically; only when the session itself was compacted
    /// (`get_compression_lineage`).
    pub fn get_compression_lineage(&self, session_id: &str) -> Result<Vec<String>> {
        self.read(|c| {
            let Some(session) = get_session_on(c, session_id)? else {
                return Ok(Vec::new());
            };
            if is_explicit_fork_child_row(&session, false) {
                return Ok(vec![session_id.to_string()]);
            }
            let mut root = session;
            let mut ancestors = vec![rec_str(&root, "id").unwrap_or_default().to_string()];
            while is_compression_child_row(c, &root)? {
                let pid = rec_str(&root, "parent_session_id")
                    .unwrap_or_default()
                    .to_string();
                let Some(parent) = get_session_on(c, &pid)? else {
                    break;
                };
                if ancestors.contains(&pid) {
                    break;
                }
                ancestors.push(pid);
                root = parent;
            }
            let mut lineage = vec![rec_str(&root, "id").unwrap_or_default().to_string()];
            let mut current = root;
            while rec_str(&current, "end_reason") == Some("compression") {
                let children = crate::query_records(
                    c,
                    "SELECT * FROM sessions WHERE parent_session_id = ? ORDER BY started_at ASC",
                    [rec_str(&current, "id").unwrap_or_default()],
                )?;
                let mut next = None;
                for child in children {
                    if is_compression_child_row(c, &child)? {
                        next = Some(child);
                        break;
                    }
                }
                let Some(next) = next else { break };
                let id = rec_str(&next, "id").unwrap_or_default().to_string();
                if lineage.contains(&id) {
                    break;
                }
                lineage.push(id);
                current = next;
            }
            Ok(if lineage.iter().any(|s| s == session_id) {
                lineage
            } else {
                vec![session_id.to_string()]
            })
        })
    }

    /// Session ids a display resume materializes: the verified compression lineage root→session.
    pub fn resume_lineage_ids(&self, session_id: &str) -> Result<Vec<String>> {
        self.read(|c| resume_lineage_ids_on(c, session_id))
    }

    /// Redirect a resume target to the descendant holding the messages (`resolve_resume_session_id`).
    pub fn resolve_resume_session_id(&self, session_id: &str) -> Result<String> {
        if session_id.is_empty() {
            return Ok(String::new());
        }
        let tip = self.get_compression_tip(session_id)?;
        self.read(|c| {
            let mut current = tip.clone();
            let mut seen = vec![current.clone()];
            let mut best = None;
            for _ in 0..32 {
                if c.query_row(
                    "SELECT 1 FROM messages WHERE session_id = ? LIMIT 1",
                    [&current],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
                {
                    best = Some(current.clone());
                }
                let child: Option<String> = c
                    .query_row(sql::RESUME_CHILD, [&current], |r| r.get(0))
                    .optional()?;
                match child {
                    Some(ch) if !ch.is_empty() && !seen.contains(&ch) => {
                        seen.push(ch.clone());
                        current = ch;
                    }
                    _ => break,
                }
            }
            Ok(best.unwrap_or(tip))
        })
    }

    /// Root id of the raw parent chain (stable conversation id across segments and delegates).
    pub fn get_conversation_root(&self, session_id: &str) -> Result<String> {
        self.read(|c| {
            let mut chain: Vec<String> = Vec::new();
            let mut current = Some(session_id.to_string());
            while let Some(cur) = current.filter(|c| !c.is_empty() && !chain.contains(c)) {
                if chain.len() >= 100 {
                    break;
                }
                chain.push(cur.clone());
                current = c
                    .query_row(
                        "SELECT parent_session_id FROM sessions WHERE id = ?",
                        [&cur],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten();
            }
            Ok(chain.pop().unwrap_or_else(|| session_id.to_string()))
        })
    }
}
