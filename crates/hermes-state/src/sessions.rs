//! Session rows: create (keep-existing upsert), end/reopen, metadata and model config, usage accounting,
//! lifecycle flags, listing with compression-tip projection, and delete (`conversation/_store/sessions.py`).

use crate::store::Patience;
use crate::upstream_sql as sql;
use crate::{
    Error, Record, Result, Store, escape_like, lineage, now, placeholders, pyfmt, query_records,
    rec_str,
};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// End reasons that start a separate conversation (`_RESET_END_REASONS`).
pub const RESET_END_REASONS: [&str; 6] = [
    "session_reset",
    "session_switch",
    "idle",
    "daily",
    "suspended",
    "resume_pending_expired",
];
/// Accidental end reasons recovery treats as resumable (`_RECOVERABLE_END_REASONS`).
pub const RECOVERABLE_END_REASONS: [&str; 4] = [
    "agent_close",
    "ws_orphan_reap",
    "superseded_by_resume",
    "startup_orphan_reap",
];
/// `state_meta` key prefix of a deleted session's tombstone (`retirement.py`).
pub const RETIRED_PREFIX: &str = "gateway.retired_session.v1.";
/// The canonical Bot Chat title (its name is its identity).
pub const CANONICAL_BOT_CHAT_TITLE: &str = "Bot Chat";
const PREVIEW_MAX_CHARS: usize = 60;
const SKILL_EXCERPT_JOINT: char = '\u{1e}';

/// Arguments of `create_session` (upstream keyword names). Unset fields never overwrite an existing row.
#[derive(Clone, Debug, Default)]
pub struct NewSession {
    /// Session id.
    pub id: String,
    /// Surface (`cli`, `telegram`, `api_server`, `subagent`, ...).
    pub source: String,
    /// Model name.
    pub model: Option<String>,
    /// `model_config` JSON object (lineage markers `_branched_from`/`_delegate_from`/`_reset_from` live here).
    pub model_config: Option<Record>,
    /// Full system prompt (stored content-addressed in `system_prompts`).
    pub system_prompt: Option<String>,
    /// Platform user id.
    pub user_id: Option<String>,
    /// Gateway routing key.
    pub session_key: Option<String>,
    /// Platform chat id.
    pub chat_id: Option<String>,
    /// Platform chat type.
    pub chat_type: Option<String>,
    /// Platform thread id.
    pub thread_id: Option<String>,
    /// Parent session (compression, delegate, branch).
    pub parent_session_id: Option<String>,
    /// Working directory.
    pub cwd: Option<String>,
    /// Owning profile; defaults to the store's [`crate::OpenOptions::profile_name`].
    pub profile_name: Option<String>,
    /// Git repository root.
    pub git_repo_root: Option<String>,
    /// Gateway origin JSON text.
    pub origin_json: Option<String>,
    /// Display name.
    pub display_name: Option<String>,
    /// Transport profile.
    pub transport_profile: Option<String>,
}

/// One usage report for `update_token_counts`.
#[derive(Clone, Debug, Default)]
pub struct TokenUsage {
    /// Prompt tokens.
    pub input_tokens: i64,
    /// Completion tokens.
    pub output_tokens: i64,
    /// Cache-read tokens.
    pub cache_read_tokens: i64,
    /// Cache-write tokens.
    pub cache_write_tokens: i64,
    /// Reasoning tokens.
    pub reasoning_tokens: i64,
    /// Model that served the call.
    pub model: Option<String>,
    /// Estimated cost (USD).
    pub estimated_cost_usd: Option<f64>,
    /// Actual billed cost (USD).
    pub actual_cost_usd: Option<f64>,
    /// Cost status label.
    pub cost_status: Option<String>,
    /// Cost source label.
    pub cost_source: Option<String>,
    /// Pricing table version.
    pub pricing_version: Option<String>,
    /// Billing provider.
    pub billing_provider: Option<String>,
    /// Billing base URL.
    pub billing_base_url: Option<String>,
    /// Billing mode.
    pub billing_mode: Option<String>,
    /// API calls in this report.
    pub api_call_count: i64,
    /// Set the counters (cumulative totals) instead of adding.
    pub absolute: bool,
    /// Per-turn route name (`''` = main loop).
    pub task: String,
    /// Latest prompt-cache event JSON.
    pub prompt_cache_clock: Option<String>,
}

/// Filters of `list_sessions_rich` (upstream keyword names; defaults match upstream).
#[derive(Clone, Debug)]
pub struct ListOptions {
    /// Exactly this source.
    pub source: Option<String>,
    /// Any of these sources.
    pub sources: Vec<String>,
    /// None of these sources.
    pub exclude_sources: Vec<String>,
    /// Working directory prefix.
    pub cwd_prefix: Option<String>,
    /// Gateway routing key.
    pub session_key: Option<String>,
    /// Page size (default 20).
    pub limit: i64,
    /// Page offset.
    pub offset: i64,
    /// Also list subagent runs and compression continuations.
    pub include_children: bool,
    /// With `!include_children`: re-admit subagent runs (`sessions.show_subagents`).
    pub include_subagents: bool,
    /// Minimum message count across the compression lineage.
    pub min_message_count: i64,
    /// Project compression roots onto their live tips (default true).
    pub project_compression_tips: bool,
    /// Order by lineage activity instead of `started_at`.
    pub order_by_last_active: bool,
    /// Keep archived rows.
    pub include_archived: bool,
    /// Only archived rows.
    pub archived_only: bool,
    /// Id substring over the forward chain (implies last-active order).
    pub id_query: Option<String>,
    /// Title/id substring over the forward chain (implies last-active order).
    pub search_query: Option<String>,
    /// Back-fill pinned rows the page missed.
    pub include_pinned: bool,
    /// Keep hidden rows.
    pub include_hidden: bool,
    /// Compute previews.
    pub include_preview: bool,
}

impl Default for ListOptions {
    fn default() -> Self {
        ListOptions {
            source: None,
            sources: Vec::new(),
            exclude_sources: Vec::new(),
            cwd_prefix: None,
            session_key: None,
            limit: 20,
            offset: 0,
            include_children: false,
            include_subagents: false,
            min_message_count: 0,
            project_compression_tips: true,
            order_by_last_active: false,
            include_archived: false,
            archived_only: false,
            id_query: None,
            search_query: None,
            include_pinned: false,
            include_hidden: false,
            include_preview: true,
        }
    }
}

const INSERT_SESSION_HEAD: &str = "INSERT INTO sessions (
           id, source, created_source, user_id, session_key, chat_id, chat_type, thread_id,
           model, model_config, system_prompt, system_prompt_hash,
           parent_session_id, cwd, profile_name, transport_profile, git_repo_root,
           origin_json, display_name, started_at
        )
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(id) DO UPDATE SET
               source = CASE
                   WHEN sessions.source = 'unknown'
                   THEN COALESCE(excluded.source, 'unknown')
                   ELSE sessions.source
               END,
               model = COALESCE(sessions.model, excluded.model),
               model_config = CASE
                   WHEN excluded.model_config IS NOT NULL
                        AND json_type(sessions.model_config, '$._reset_from') IS NOT NULL
                        AND json_remove(sessions.model_config, '$._reset_from') = '{}'
                   THEN json_set(
                       json_remove(excluded.model_config, '$._delegate_from'),
                       '$._reset_from',
                       json_extract(sessions.model_config, '$._reset_from')
                   )
                   ELSE COALESCE(sessions.model_config, excluded.model_config)
               END,
               system_prompt_hash = COALESCE(sessions.system_prompt_hash, excluded.system_prompt_hash),
               system_prompt = CASE
                   WHEN sessions.system_prompt_hash IS NULL AND excluded.system_prompt_hash IS NOT NULL
                   THEN NULL
                   ELSE sessions.system_prompt
               END,
";

/// Store `prompt` content-addressed; returns its sha256 hex (`_store_system_prompt`).
pub(crate) fn store_system_prompt(
    conn: &Connection,
    prompt: Option<&str>,
) -> Result<Option<String>> {
    let Some(prompt) = prompt else {
        return Ok(None);
    };
    let hash =
        Sha256::digest(prompt.as_bytes())
            .iter()
            .fold(String::with_capacity(64), |mut s, b| {
                let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{b:02x}"));
                s
            });
    conn.execute(
        "INSERT OR IGNORE INTO system_prompts (hash, prompt) VALUES (?, ?)",
        params![hash, prompt],
    )?;
    Ok(Some(hash))
}

pub(crate) fn delete_unreferenced_system_prompts(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM system_prompts WHERE NOT EXISTS (SELECT 1 FROM sessions WHERE sessions.system_prompt_hash = \
         system_prompts.hash) AND NOT EXISTS (SELECT 1 FROM sessions WHERE sessions.tool_names = system_prompts.hash)",
        [],
    )?;
    Ok(())
}

/// Merge `patch` into a stored `model_config` (a null value removes the key); None when the result is empty.
pub(crate) fn merge_model_config(raw: Option<&str>, patch: &Record) -> Option<String> {
    let mut cfg = parse_model_config(raw);
    for (k, v) in patch {
        if v.is_null() {
            cfg.shift_remove(k);
        } else {
            cfg.insert(k.clone(), v.clone());
        }
    }
    (!cfg.is_empty()).then(|| pyfmt::json_dumps(&Value::Object(cfg), false))
}

/// `SELECT` head of a listing row: resolved prompt plus the preview source (or NULL).
fn list_select_head(include_preview: bool) -> String {
    let preview = if include_preview {
        sql::PREVIEW_RAW
    } else {
        "NULL AS _preview_raw"
    };
    format!(
        "SELECT s.*, COALESCE(sp.prompt, s.system_prompt) AS _system_prompt_resolved, {preview}, "
    )
}

/// The keep-existing constructor upsert inside a write transaction (`insert_session_row_in_transaction`).
pub(crate) fn insert_session_row(
    conn: &Connection,
    s: &NewSession,
    own_profile: Option<&str>,
) -> Result<()> {
    let prior: Option<Option<String>> = conn
        .query_row(
            "SELECT parent_session_id FROM sessions WHERE id=?",
            [&s.id],
            |r| r.get(0),
        )
        .optional()?;
    if prior.is_none()
        && conn
            .query_row(
                "SELECT 1 FROM state_meta WHERE key=?",
                [format!("{RETIRED_PREFIX}{}", s.id)],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
    {
        return Err(Error::Refused("not_found"));
    }
    let profile = s
        .profile_name
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .or(own_profile);
    let mut config = s.model_config.clone();
    if let Some(cfg) = config.as_mut()
        && s.session_key.as_deref().is_some_and(|k| !k.is_empty())
        && cfg.get("_reset_from").is_some_and(|v| !v.is_null())
        && cfg.get("_delegate_from").is_some_and(|v| !v.is_null())
    {
        cfg.shift_remove("_delegate_from");
    }
    let config_json = config
        .filter(|c| !c.is_empty())
        .map(|c| pyfmt::json_dumps(&Value::Object(c), false));
    let prompt_hash = store_system_prompt(conn, s.system_prompt.as_deref())?;
    conn.execute(
        &format!("{INSERT_SESSION_HEAD}{}", sql::UPSERT_KEEP_EXISTING),
        params![
            s.id,
            s.source,
            s.source,
            s.user_id,
            s.session_key,
            s.chat_id,
            s.chat_type,
            s.thread_id,
            s.model,
            config_json,
            prompt_hash,
            s.parent_session_id,
            s.cwd,
            profile,
            s.transport_profile,
            s.git_repo_root,
            s.origin_json,
            s.display_name,
            now()
        ],
    )?;
    if prompt_hash.is_some() {
        delete_unreferenced_system_prompts(conn)?;
    }
    if s.parent_session_id
        .as_deref()
        .is_some_and(|p| !p.is_empty())
    {
        conn.execute(sql::INHERIT_PARENT_META, [&s.id])?;
        if matches!(prior, None | Some(None)) {
            conn.execute(sql::INHERIT_PARENT_PROJECT, [&s.id])?;
        }
        conn.execute(sql::INHERIT_PARENT_ROUTING, [&s.id])?;
    }
    stamp_compression_ancestors(conn, &s.id)
}

const UNSET_CREATED: [&str; 3] = ["", "unknown", "local"];

/// Copy a session's `created_source` onto compression ancestors that have none (`stamp_compression_ancestors`).
fn stamp_compression_ancestors(conn: &Connection, session_id: &str) -> Result<()> {
    let created_row = |id: &str| -> Result<Option<(Option<String>, Option<String>)>> {
        Ok(conn
            .query_row(
                "SELECT parent_session_id, created_source FROM sessions WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    };
    let Some((mut parent_id, Some(surface))) = created_row(session_id)? else {
        return Ok(());
    };
    if UNSET_CREATED.contains(&surface.as_str()) {
        return Ok(());
    }
    if conn
        .query_row(
            sql::UNSET_ANCESTOR,
            params![session_id, surface, lineage::CHAIN_CAP],
            |_| Ok(()),
        )
        .optional()?
        .is_none()
    {
        return Ok(());
    }
    let mut current = session_id.to_string();
    for _ in 0..lineage::CHAIN_CAP {
        let Some(pid) = parent_id.filter(|p| !p.is_empty()) else {
            return Ok(());
        };
        let Some((grand, created)) = created_row(&pid)? else {
            return Ok(());
        };
        let created = created.unwrap_or_default();
        if !(UNSET_CREATED.contains(&created.as_str()) || created == surface) {
            return Ok(());
        }
        let step: Option<String> = conn
            .query_row(sql::CHAIN_STEP, [&pid], |r| r.get(0))
            .optional()?;
        if step.as_deref() != Some(current.as_str()) {
            return Ok(());
        }
        if created != surface {
            conn.execute(
                "UPDATE sessions SET created_source = ? WHERE id = ?",
                params![surface, pid],
            )?;
        }
        current = pid;
        parent_id = grand;
    }
    Ok(())
}

/// `_bump_conversation_generation`: a reset boundary advances the peer's conversation generation.
fn bump_conversation_generation(conn: &Connection, session_id: &str, reason: &str) -> Result<()> {
    if !RESET_END_REASONS.contains(&reason) {
        return Ok(());
    }
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT source, session_key FROM sessions WHERE id = ?",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((source, key)) = row {
        let (source, key) = (source.unwrap_or_default(), key.unwrap_or_default());
        let (source, key) = (source.trim(), key.trim());
        if !source.is_empty() && !key.is_empty() {
            conn.execute(
                "INSERT INTO conversation_generations (source, session_key, generation) VALUES (?, ?, 1) \
                 ON CONFLICT(source, session_key) DO UPDATE SET generation = conversation_generations.generation + 1",
                params![source, key],
            )?;
        }
    }
    Ok(())
}

/// `_session_row_dict`: resolve content-addressed prompt/tool pins and lift lineage markers.
pub(crate) fn session_row_dict(mut rec: Record) -> Record {
    for col in ["system_prompt", "tool_names"] {
        if let Some(resolved) = rec.shift_remove(&format!("_{col}_resolved"))
            && rec.contains_key(col)
        {
            rec.insert(col.to_string(), resolved);
        }
    }
    let cfg = match rec.get("model_config") {
        Some(Value::String(raw)) if !raw.is_empty() => serde_json::from_str::<Value>(raw).ok(),
        _ => None,
    };
    if let Some(Value::Object(cfg)) = cfg {
        for key in ["_reset_from", "_branched_from"] {
            if rec.get(key).is_none_or(|v| !truthy(v))
                && let Some(Value::String(v)) = cfg.get(key)
                && !v.trim().is_empty()
            {
                rec.insert(key.to_string(), Value::String(v.trim().to_string()));
            }
        }
        if rec.get("fork_after_row_id").is_none_or(Value::is_null)
            && let Some(id) = cfg
                .get("_fork_after_row_id")
                .and_then(Value::as_i64)
                .filter(|i| *i >= 0)
        {
            rec.insert("fork_after_row_id".into(), Value::from(id));
        }
    }
    rec
}

/// Python truthiness of a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Tolerant `model_config` decode (`_parse_model_config`).
pub fn parse_model_config(raw: Option<&str>) -> Record {
    match raw
        .filter(|r| !r.trim().is_empty())
        .and_then(|r| serde_json::from_str(r).ok())
    {
        Some(Value::Object(m)) => m,
        _ => Record::new(),
    }
}

/// `_shape_preview`: the short preview shown for an untitled session.
// ponytail: no `/skill` invocation rewrite (describe_skill_invocation); the scaffold excerpt is cut at its joint.
pub fn shape_preview(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    let text = text.replace(['\n', '\r'], " ");
    let text = text.split(SKILL_EXCERPT_JOINT).next().unwrap_or("");
    match text.char_indices().nth(PREVIEW_MAX_CHARS) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// Unread = activity postdates the `last_read_at` watermark (NULL = read).
pub fn session_unread(row: &Record) -> bool {
    let Some(last_read) = row.get("last_read_at").and_then(Value::as_f64) else {
        return false;
    };
    let last_active = row
        .get("last_active")
        .filter(|v| truthy(v))
        .or_else(|| row.get("started_at"));
    last_active.and_then(Value::as_f64).unwrap_or(0.0) > last_read
}

fn list_row(rec: Record) -> Record {
    let mut s = session_row_dict(rec);
    let raw = s.shift_remove("_preview_raw");
    s.insert(
        "preview".into(),
        Value::String(shape_preview(
            raw.as_ref().and_then(Value::as_str).unwrap_or(""),
        )),
    );
    s.shift_remove("_effective_last_active");
    s
}

fn filter_where(
    o: &ListOptions,
    archived_only: bool,
    include_archived: bool,
) -> (Vec<String>, Vec<Value>) {
    let mut w = Vec::new();
    let mut p: Vec<Value> = Vec::new();
    let exclude_children = !o.include_children;
    if exclude_children && o.include_subagents {
        w.push(format!(
            "({} OR {} IS NOT NULL)",
            sql::LISTABLE_CHILD,
            sql::DELEGATE_FROM_S
        ));
    } else if exclude_children {
        w.push(sql::LISTABLE_CHILD.to_string());
        w.push(format!("{} IS NULL", sql::DELEGATE_FROM_S));
    }
    let sources: Vec<&String> = match &o.source {
        Some(s) => vec![s],
        None => o.sources.iter().collect(),
    };
    if !sources.is_empty() {
        w.push(format!("s.source IN ({})", placeholders(sources.len())));
        p.extend(sources.into_iter().map(|s| Value::from(s.as_str())));
    }
    if let Some(key) = o.session_key.as_deref().filter(|k| !k.is_empty()) {
        w.push("s.session_key = ?".into());
        p.push(key.into());
    }
    if !o.exclude_sources.is_empty() {
        w.push(format!(
            "s.source NOT IN ({})",
            placeholders(o.exclude_sources.len())
        ));
        p.extend(o.exclude_sources.iter().map(|s| Value::from(s.as_str())));
    }
    if let Some(prefix) = o.cwd_prefix.as_deref().filter(|c| !c.is_empty()) {
        let trimmed = prefix.trim_end_matches(['/', '\\']);
        let prefix = if trimmed.is_empty() { prefix } else { trimmed };
        let esc = escape_like(prefix);
        w.push("(s.cwd = ? OR s.cwd LIKE ? ESCAPE '\\' OR s.cwd LIKE ? ESCAPE '\\')".into());
        p.extend([
            prefix.into(),
            format!("{esc}/%").into(),
            format!("{esc}\\\\%").into(),
        ]);
    }
    if o.min_message_count > 0 {
        w.push(sql::LINEAGE_MESSAGE_FLOOR.to_string());
        p.extend([o.min_message_count.into(), o.min_message_count.into()]);
    }
    if archived_only {
        w.push("s.archived = 1".into());
    } else if !include_archived {
        w.push("s.archived = 0".into());
    }
    if !o.include_hidden && !o.archived_only {
        w.push("s.hidden = 0".into());
    }
    (w, p)
}

fn where_sql(clauses: &[String]) -> String {
    if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    }
}

fn chain_search_where(
    where_sql: &str,
    id_needle: &str,
    search_needle: &str,
) -> (String, Vec<Value>) {
    let like = |n: &str| Value::String(format!("%{}%", escape_like(n)));
    let mut clauses = Vec::new();
    let mut params = Vec::new();
    if !id_needle.is_empty() {
        clauses.push(
            "EXISTS (SELECT 1 FROM chain cq WHERE cq.root_id = s.id AND LOWER(cq.cur_id) LIKE ? ESCAPE '\\')"
                .to_string(),
        );
        params.push(like(id_needle));
    }
    if !search_needle.is_empty() {
        let compact: String = search_needle
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        let mut clause = "EXISTS (SELECT 1 FROM chain cq JOIN sessions cs ON cs.id = cq.cur_id WHERE cq.root_id = s.id \
                          AND (LOWER(COALESCE(cs.title, '')) LIKE ? ESCAPE '\\' OR LOWER(cq.cur_id) LIKE ? ESCAPE '\\'"
            .to_string();
        params.extend([like(search_needle), like(search_needle)]);
        if !compact.is_empty() {
            clause.push_str(
                " OR REPLACE(REPLACE(REPLACE(REPLACE(LOWER(COALESCE(cs.title, '')), '-', ''), '_', ''), '.', ''), ' ', '') \
                 LIKE ? ESCAPE '\\'",
            );
            params.push(like(&compact));
        }
        clauses.push(clause + "))");
    }
    if clauses.is_empty() {
        return (where_sql.to_string(), params);
    }
    let combined = clauses.join(" AND ");
    let w = if where_sql.is_empty() {
        format!("WHERE {combined}")
    } else {
        format!("{where_sql} AND {combined}")
    };
    (w, params)
}

impl Store {
    /// Create (upsert) a session row; never overwrites what an earlier writer set.
    pub fn create_session(&self, s: &NewSession) -> Result<()> {
        self.write_with(Patience::Transcript, |c| {
            insert_session_row(c, s, self.profile_name.as_deref())
        })
    }

    /// Create a new session and its user title in one transaction (the API server's create-with-title):
    /// refused with `session_exists` for a live id, `session_deleted` for a retired one; a taken or invalid
    /// title writes nothing.
    pub fn create_session_with_title(&self, s: &NewSession, title: Option<&str>) -> Result<()> {
        self.write_with(Patience::Transcript, |c| {
            if c.query_row("SELECT 1 FROM sessions WHERE id=?", [&s.id], |_| Ok(()))
                .optional()?
                .is_some()
            {
                return Err(Error::Refused("session_exists"));
            }
            if c.query_row(
                "SELECT 1 FROM state_meta WHERE key=?",
                [format!("{RETIRED_PREFIX}{}", s.id)],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
            {
                return Err(Error::Refused("session_deleted"));
            }
            let clean = crate::titles::sanitize_title(title)?;
            insert_session_row(c, s, self.profile_name.as_deref())?;
            if let Some(t) = clean {
                crate::titles::set_title_on(c, &s.id, Some(&t), crate::titles::TITLE_SOURCE_USER)?;
            }
            Ok(())
        })
    }

    /// Mark a session ended; the first end reason wins.
    pub fn end_session(&self, session_id: &str, end_reason: &str) -> Result<()> {
        self.write(|c| {
            let changed = c.execute(
                "UPDATE sessions SET ended_at = ?, end_reason = ? WHERE id = ? AND ended_at IS NULL",
                params![now(), end_reason, session_id],
            )?;
            if changed > 0 {
                bump_conversation_generation(c, session_id, end_reason)?;
            }
            Ok(())
        })
    }

    /// Clear `ended_at`/`end_reason` so a session can be resumed (freezes legacy reset children first).
    pub fn reopen_session(&self, session_id: &str) -> Result<()> {
        self.write(|c| {
            c.execute(sql::RETIRE_QUEUED_ROWS, [session_id])?;
            let mut p: Vec<&str> = vec![session_id];
            p.extend(RESET_END_REASONS);
            c.execute(sql::REOPEN_RESET_CHILDREN, params_from_iter(p))?;
            c.execute(
                "UPDATE sessions SET ended_at = NULL, end_reason = NULL WHERE id = ?",
                [session_id],
            )?;
            unarchive_auto_archived_lineage(c, session_id)?;
            Ok(())
        })
    }

    /// Store the full assembled system prompt snapshot.
    pub fn update_system_prompt(
        &self,
        session_id: &str,
        system_prompt: Option<&str>,
    ) -> Result<()> {
        self.write(|c| {
            let hash = store_system_prompt(c, system_prompt)?;
            c.execute(
                "UPDATE sessions SET system_prompt_hash = ?, system_prompt = NULL WHERE id = ?",
                params![hash, session_id],
            )?;
            delete_unreferenced_system_prompts(c)
        })
    }

    /// Persist the session's `tools[]` pin (content-addressed like a prompt); None clears.
    pub fn update_session_tool_names(&self, session_id: &str, pin: Option<&Value>) -> Result<()> {
        let payload = pin.map(|p| pyfmt::json_dumps(p, false));
        self.write(|c| {
            let hash = store_system_prompt(c, payload.as_deref())?;
            c.execute(
                "UPDATE sessions SET tool_names = ? WHERE id = ?",
                params![hash, session_id],
            )?;
            delete_unreferenced_system_prompts(c)
        })
    }

    /// Set `model_config` (raw JSON) and, when given, the model.
    pub fn update_session_meta(
        &self,
        session_id: &str,
        model_config_json: &str,
        model: Option<&str>,
    ) -> Result<()> {
        self.write(|c| {
            c.execute(
                "UPDATE sessions SET model_config = ?, model = COALESCE(?, model) WHERE id = ?",
                params![model_config_json, model, session_id],
            )?;
            Ok(())
        })
    }

    fn write_model_config_patch(
        &self,
        session_id: &str,
        patch: &Record,
        update: &str,
        bind: impl Fn(Option<String>) -> Vec<Value>,
    ) -> Result<()> {
        self.write(|c| {
            let Some(raw) = c
                .query_row(
                    "SELECT model_config FROM sessions WHERE id = ?",
                    [session_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
            else {
                return Ok(());
            };
            let merged = merge_model_config(raw.as_deref(), patch);
            c.execute(
                update,
                params_from_iter(bind(merged).iter().map(json_param)),
            )?;
            Ok(())
        })
    }

    /// Merge `patch` into `model_config` atomically (a null value removes the key).
    pub fn patch_session_model_config(&self, session_id: &str, patch: &Record) -> Result<()> {
        if session_id.is_empty() || patch.is_empty() {
            return Ok(());
        }
        let id = session_id.to_string();
        self.write_model_config_patch(
            session_id,
            patch,
            "UPDATE sessions SET model_config = ? WHERE id = ?",
            |m| vec![m.into(), id.clone().into()],
        )
    }

    /// One key of the session's `model_config`.
    pub fn get_session_model_config_value(
        &self,
        session_id: &str,
        key: &str,
    ) -> Result<Option<Value>> {
        let session = self.get_session(session_id)?;
        Ok(
            parse_model_config(session.as_ref().and_then(|s| rec_str(s, "model_config")))
                .get(key)
                .cloned(),
        )
    }

    /// Set the model after a mid-session `/model` switch and drop any runtime lock; with a provider the
    /// whole route is written (top-level keys and `gateway_runtime`).
    pub fn update_session_model(
        &self,
        session_id: &str,
        model: &str,
        provider: Option<&str>,
        base_url: Option<&str>,
        api_mode: Option<&str>,
    ) -> Result<()> {
        let mut patch = Record::new();
        patch.insert("browser_model_lock".into(), Value::Null);
        if !model.is_empty() {
            patch.insert("model".into(), model.into());
        }
        if let Some(provider) = provider.filter(|p| !p.is_empty()) {
            let opt =
                |v: Option<&str>| v.filter(|s| !s.is_empty()).map_or(Value::Null, Value::from);
            let route = [
                ("provider", Value::from(provider)),
                ("base_url", opt(base_url)),
                ("api_mode", opt(api_mode)),
            ];
            let mut runtime: Record = route
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            runtime.insert("model".into(), opt(Some(model)));
            // A None route value (no base_url/api_mode) removes the previous provider's key in the merge.
            patch.extend(route.map(|(k, v)| (k.to_string(), v)));
            patch.insert("gateway_runtime".into(), Value::Object(runtime));
        }
        let (id, model) = (session_id.to_string(), model.to_string());
        self.write_model_config_patch(
            session_id,
            &patch,
            "UPDATE sessions SET model = ?, model_config = ? WHERE id = ?",
            |m| vec![model.clone().into(), m.into(), id.clone().into()],
        )
    }

    /// Persist a Browser/API-client runtime lock into `model_config` (lineage markers survive).
    pub fn update_session_runtime_lock(
        &self,
        session_id: &str,
        model: Option<&str>,
        provider: Option<&str>,
        model_options: Option<&Record>,
        route_source: Option<&str>,
        confirmed: bool,
    ) -> Result<()> {
        let lock = json!({
            "provider": provider.unwrap_or(""), "model": model.unwrap_or(""),
            "model_options": Value::Object(model_options.cloned().unwrap_or_default()),
            "route_source": route_source.unwrap_or(""), "confirmed": confirmed, "updated_at": now(),
        });
        let mut patch = Record::new();
        patch.insert("browser_model_lock".into(), lock);
        let (id, model) = (session_id.to_string(), model.map(str::to_string));
        self.write_model_config_patch(
            session_id,
            &patch,
            "UPDATE sessions SET model_config = ?, model = COALESCE(?, model) WHERE id = ?",
            |m| {
                vec![
                    m.into(),
                    model.clone().map_or(Value::Null, Value::from),
                    id.clone().into(),
                ]
            },
        )
    }

    /// Persist the per-session YOLO flag.
    pub fn set_session_yolo(&self, session_id: &str, enabled: bool) -> Result<()> {
        let mut patch = Record::new();
        patch.insert("yolo_mode".into(), enabled.into());
        self.patch_session_model_config(session_id, &patch)
    }

    /// Set the session's working directory.
    pub fn update_session_cwd(&self, session_id: &str, cwd: &str) -> Result<()> {
        self.write(|c| {
            c.execute(
                "UPDATE sessions SET cwd = ? WHERE id = ?",
                params![cwd, session_id],
            )?;
            Ok(())
        })
    }

    /// Add (or, with `absolute`, set) token/cost counters; creates a placeholder row when missing.
    pub fn update_token_counts(
        &self,
        session_id: &str,
        u: &TokenUsage,
        source: Option<&str>,
    ) -> Result<()> {
        let placeholder = NewSession {
            id: session_id.to_string(),
            source: source.unwrap_or("unknown").to_string(),
            model: u.model.clone(),
            ..Default::default()
        };
        self.write_with(Patience::Transcript, |c| {
            insert_session_row(c, &placeholder, self.profile_name.as_deref())
        })?;
        self.write(|c| update_token_counts_tx(c, session_id, u))
    }

    /// Record an auxiliary call's usage (vision, compression, title generation, ...) per task, without
    /// touching the session totals.
    pub fn record_auxiliary_usage(
        &self,
        session_id: &str,
        task: &str,
        u: &TokenUsage,
    ) -> Result<()> {
        if session_id.is_empty() || task.is_empty() {
            return Ok(());
        }
        let own = self.profile_name.as_deref();
        self.write_with(Patience::Transcript, |c| {
            if c.query_row(
                "SELECT 1 FROM sessions WHERE id=?",
                [session_id],
                |_| Ok(()),
            )
            .optional()?
            .is_none()
            {
                let row = NewSession {
                    id: session_id.into(),
                    source: "unknown".into(),
                    ..Default::default()
                };
                insert_session_row(c, &row, own)?;
            } else if let Some(own) = own {
                c.execute(
                    "UPDATE sessions SET profile_name=? WHERE id=? AND profile_name IS NULL",
                    params![own, session_id],
                )?;
            }
            record_model_usage(c, session_id, task, u)
        })
    }

    /// Get a session with its resolved system prompt and tool pin, or None.
    pub fn get_session(&self, session_id: &str) -> Result<Option<Record>> {
        self.read(|c| get_session_on(c, session_id))
    }

    /// Resolve an exact id or a unique id prefix.
    pub fn resolve_session_id(&self, id_or_prefix: &str) -> Result<Option<String>> {
        self.read(|c| {
            if c.query_row("SELECT 1 FROM sessions WHERE id = ?", [id_or_prefix], |_| Ok(())).optional()?.is_some() {
                return Ok(Some(id_or_prefix.to_string()));
            }
            let mut stmt = c.prepare("SELECT id FROM sessions WHERE id LIKE ? ESCAPE '\\' ORDER BY started_at DESC LIMIT 2")?;
            let ids: Vec<String> = stmt
                .query_map([format!("{}%", escape_like(id_or_prefix))], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(if ids.len() == 1 { ids.into_iter().next() } else { None })
        })
    }

    /// List sessions with preview and `last_active`, projecting compression roots onto their tips.
    pub fn list_sessions_rich(&self, o: &ListOptions) -> Result<Vec<Record>> {
        let (clauses, mut params) = filter_where(o, o.archived_only, o.include_archived);
        let wsql = where_sql(&clauses);
        let select_head = list_select_head(o.include_preview);
        let prompt_join = "LEFT JOIN system_prompts sp ON sp.hash = s.system_prompt_hash";
        let id_needle = o.id_query.as_deref().unwrap_or("").trim().to_lowercase();
        let search_needle = o
            .search_query
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let query = if o.order_by_last_active || !id_needle.is_empty() || !search_needle.is_empty()
        {
            let seed_where = if id_needle.is_empty() && search_needle.is_empty() {
                let mut seed = clauses.clone();
                seed.push("EXISTS (SELECT 1 FROM sessions _seed_c WHERE _seed_c.parent_session_id = s.id)".into());
                where_sql(&seed)
            } else {
                wsql.clone()
            };
            let (outer_where, id_params) = chain_search_where(&wsql, &id_needle, &search_needle);
            let q = format!(
                "WITH RECURSIVE chain(root_id, cur_id) AS (
                    SELECT s.id, s.id FROM sessions s {seed_where}
                    UNION ALL
                    SELECT c.root_id, child.id FROM chain c
                    JOIN sessions parent ON parent.id = c.cur_id
                    JOIN sessions child ON child.parent_session_id = c.cur_id
                    WHERE parent.end_reason = 'compression' AND {filter}
                ),
                chain_max AS (
                    SELECT root_id, MAX({by_id}) AS effective_last_active FROM chain GROUP BY root_id
                ),
                page AS (
                    SELECT s.id AS page_id,
                        COALESCE(cm.effective_last_active, {last_active}, {in_window}) AS effective_last_active
                    FROM sessions s LEFT JOIN chain_max cm ON cm.root_id = s.id
                    {outer_where}
                    ORDER BY effective_last_active DESC, s.started_at DESC, s.id DESC
                    LIMIT ? OFFSET ?
                )
                {select_head}{last_active} AS last_active, page.effective_last_active AS _effective_last_active
                FROM page JOIN sessions s ON s.id = page.page_id {prompt_join}
                ORDER BY _effective_last_active DESC, s.started_at DESC, s.id DESC",
                filter = sql::CHAIN_CHILD_FILTER,
                by_id = sql::LAST_ACTIVE_BY_CUR_ID,
                last_active = sql::LAST_ACTIVE_S,
                in_window = sql::IN_WINDOW_STARTED,
            );
            let mut all = params.clone();
            all.extend(params.iter().cloned());
            all.extend(id_params);
            all.extend([o.limit.into(), o.offset.into()]);
            params = all;
            q
        } else {
            params.extend([o.limit.into(), o.offset.into()]);
            format!(
                "{select_head}{} AS last_active FROM sessions s {prompt_join} {wsql} ORDER BY s.started_at DESC LIMIT ? OFFSET ?",
                sql::LAST_ACTIVE_S
            )
        };
        let mut sessions: Vec<Record> = self
            .read(|c| query_records(c, &query, params_from_iter(params.iter().map(json_param))))?
            .into_iter()
            .map(list_row)
            .collect();
        if o.include_pinned {
            let (mut pc, pp) = filter_where(o, false, true);
            pc.push("s.pinned = 1".into());
            let q = format!(
                "{select_head}{} AS last_active FROM sessions s {prompt_join} {} ORDER BY s.started_at DESC",
                sql::LAST_ACTIVE_S,
                where_sql(&pc)
            );
            let pinned =
                self.read(|c| query_records(c, &q, params_from_iter(pp.iter().map(json_param))))?;
            for row in pinned.into_iter().map(list_row) {
                if !sessions.iter().any(|s| s.get("id") == row.get("id")) {
                    sessions.push(row);
                }
            }
        }
        if o.project_compression_tips && !o.include_children {
            sessions = self.project_compression_tips(sessions, o.include_preview)?;
        }
        for s in &mut sessions {
            let unread = session_unread(s);
            s.insert("unread".into(), unread.into());
        }
        Ok(sessions)
    }

    /// Replace each compression root's surfaced fields with its live tip's (`project_compression_tips`).
    fn project_compression_tips(
        &self,
        sessions: Vec<Record>,
        include_preview: bool,
    ) -> Result<Vec<Record>> {
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            if rec_str(&s, "end_reason") != Some("compression") {
                out.push(s);
                continue;
            }
            let id = rec_str(&s, "id").unwrap_or_default().to_string();
            let chain = self.get_compression_chain(&id)?;
            let Some(tip_id) = chain.last().filter(|t| **t != id) else {
                out.push(s);
                continue;
            };
            let q = format!(
                "{}{} AS last_active FROM sessions s LEFT JOIN system_prompts sp ON sp.hash = s.system_prompt_hash \
                 WHERE s.id = ?",
                list_select_head(include_preview),
                sql::LAST_ACTIVE_S
            );
            let Some(tip) = self
                .read(|c| query_records(c, &q, [tip_id]))?
                .into_iter()
                .next()
                .map(list_row)
            else {
                out.push(s);
                continue;
            };
            let mut merged = s.clone();
            for key in [
                "id",
                "ended_at",
                "end_reason",
                "message_count",
                "tool_call_count",
                "title",
                "last_active",
                "preview",
                "model",
                "system_prompt",
                "cwd",
                "git_branch",
                "git_repo_root",
            ] {
                if let Some(v) = tip.get(key) {
                    merged.insert(key.into(), v.clone());
                }
            }
            if merged.get("title").is_none_or(Value::is_null) {
                let mut title = s.get("title").cloned().unwrap_or(Value::Null);
                for mid in chain[..chain.len() - 1].iter().rev() {
                    let t: Option<String> = self.read(|c| {
                        Ok(c.query_row(
                            "SELECT title FROM sessions WHERE id = ? AND title IS NOT NULL",
                            [mid],
                            |r| r.get(0),
                        )
                        .optional()?)
                    })?;
                    if let Some(t) = t.filter(|t| !t.is_empty()) {
                        title = t.into();
                        break;
                    }
                }
                merged.insert("title".into(), title);
            }
            merged.insert("_lineage_root_id".into(), id.into());
            merged.insert("_lineage_ids".into(), Value::from(chain));
            merged.insert("continuation_kind".into(), "compression".into());
            out.push(merged);
        }
        Ok(out)
    }

    /// Count sessions matching the list filters (no paging).
    pub fn session_count(&self, o: &ListOptions) -> Result<i64> {
        let (clauses, params) = filter_where(o, o.archived_only, o.include_archived);
        let q = format!("SELECT COUNT(*) FROM sessions s {}", where_sql(&clauses));
        self.read(|c| {
            Ok(
                c.query_row(&q, params_from_iter(params.iter().map(json_param)), |r| {
                    r.get(0)
                })?,
            )
        })
    }

    /// Archive (deliberately) or unarchive a session and its compression lineage.
    pub fn set_session_archived(&self, session_id: &str, archived: bool) -> Result<bool> {
        self.write(|c| {
            let ids = set_lineage_column(
                c,
                "archived",
                session_id,
                archived.into(),
                ", auto_archived = 0",
            )?;
            if archived && !ids.is_empty() {
                crate::titles::retire_canonical_bot_chat(c, session_id)?;
            }
            Ok(!ids.is_empty())
        })
    }

    /// Pin/unpin a session and its lineage; pinning also unhides (except the canonical Bot Chat).
    pub fn set_session_pinned(&self, session_id: &str, pinned: bool) -> Result<bool> {
        let changed = self.write(|c| {
            Ok(!set_lineage_column(c, "pinned", session_id, pinned.into(), "")?.is_empty())
        })?;
        if pinned {
            let row = self.get_session(session_id)?;
            let canonical = row.as_ref().is_some_and(|r| {
                r.get("hidden").is_some_and(truthy)
                    && rec_str(r, "title") == Some(CANONICAL_BOT_CHAT_TITLE)
            });
            if !canonical {
                self.write(|c| {
                    set_lineage_column(c, "hidden", session_id, 0.into(), "").map(|_| ())
                })?;
            }
        }
        Ok(changed)
    }

    /// Hide/unhide a session and its lineage from the default listing.
    pub fn set_session_hidden(&self, session_id: &str, hidden: bool) -> Result<bool> {
        self.write(|c| {
            Ok(!set_lineage_column(c, "hidden", session_id, hidden.into(), "")?.is_empty())
        })
    }

    /// Mark read (`last_read_at` = now) or unread (0) across the lineage.
    pub fn set_session_read(&self, session_id: &str, read: bool) -> Result<bool> {
        let v: Value = if read { now().into() } else { 0.0.into() };
        self.write(|c| {
            Ok(!set_lineage_column(c, "last_read_at", session_id, v.clone(), "")?.is_empty())
        })
    }

    /// Delete a session (delegate children cascade, other children are orphaned); with
    /// `include_compression_chain` the whole compression chain goes. Returns the removed ids.
    pub fn delete_session(
        &self,
        session_id: &str,
        include_compression_chain: bool,
    ) -> Result<Vec<String>> {
        Ok(self
            .delete_sessions(&[session_id.to_string()], include_compression_chain, false)?
            .1)
    }

    /// Bulk delete in one transaction; returns (requested rows deleted, removed ids, skipped guarded ids).
    pub fn delete_sessions(
        &self,
        session_ids: &[String],
        include_compression_chain: bool,
        exclude_active_write_guards: bool,
    ) -> Result<(usize, Vec<String>, Vec<String>)> {
        let mut unique: Vec<String> = Vec::new();
        for id in session_ids.iter().filter(|s| !s.is_empty()) {
            if !unique.contains(id) {
                unique.push(id.clone());
            }
        }
        if unique.is_empty() {
            return Ok((0, Vec::new(), Vec::new()));
        }
        self.write(|c| {
            let mut existing: Vec<String> = Vec::new();
            for id in &unique {
                if c.query_row("SELECT 1 FROM sessions WHERE id = ?", [id], |_| Ok(()))
                    .optional()?
                    .is_some()
                {
                    existing.push(id.clone());
                }
            }
            if existing.is_empty() {
                return Ok((0, Vec::new(), Vec::new()));
            }
            let expand = |ids: &[String]| -> Result<Vec<String>> {
                if include_compression_chain {
                    expand_compression_lineage(c, ids)
                } else {
                    Ok(ids.to_vec())
                }
            };
            let mut skipped = Vec::new();
            if exclude_active_write_guards {
                let mut keep = Vec::new();
                for sid in &existing {
                    let mut members = expand(std::slice::from_ref(sid))?;
                    members.extend(collect_delegate_child_ids(c, &members)?);
                    let mut busy = false;
                    for m in &members {
                        if crate::messages::write_guards_reject(c, m)? || live_ledger(c, m)? {
                            busy = true;
                            break;
                        }
                    }
                    if busy {
                        skipped.push(sid.clone())
                    } else {
                        keep.push(sid.clone())
                    }
                }
                skipped.sort();
                existing = keep;
                if existing.is_empty() {
                    return Ok((0, Vec::new(), skipped));
                }
            }
            let expanded = expand(&existing)?;
            retire_sessions(c, &expanded, false)?;
            let delegates = delete_delegate_children(c, &expanded)?;
            for id in &expanded {
                c.execute(
                    "UPDATE sessions SET parent_session_id = NULL WHERE parent_session_id = ?",
                    [id],
                )?;
                c.execute("DELETE FROM messages WHERE session_id = ?", [id])?;
                c.execute("DELETE FROM sessions WHERE id = ?", [id])?;
            }
            delete_unreferenced_system_prompts(c)?;
            let removed = expanded.into_iter().chain(delegates).collect();
            Ok((existing.len(), removed, skipped))
        })
    }

    /// Delete a session only if it has no messages, no title and no children (and no live guard).
    pub fn delete_session_if_empty(&self, session_id: &str) -> Result<bool> {
        self.write(|c| {
            if crate::messages::write_guards_reject(c, session_id)? {
                return Ok(false);
            }
            let eligible = c
                .query_row(
                    "SELECT 1 FROM sessions WHERE id = ? AND title IS NULL \
                     AND NOT EXISTS (SELECT 1 FROM messages WHERE messages.session_id = sessions.id) \
                     AND NOT EXISTS (SELECT 1 FROM sessions child WHERE child.parent_session_id = sessions.id)",
                    [session_id],
                    |_| Ok(()),
                )
                .optional()?;
            if eligible.is_none() {
                return Ok(false);
            }
            retire_sessions(c, &[session_id.to_string()], true)?;
            c.execute("DELETE FROM sessions WHERE id = ?", [session_id])?;
            delete_unreferenced_system_prompts(c)?;
            Ok(true)
        })
    }
}

pub(crate) fn get_session_on(c: &Connection, session_id: &str) -> Result<Option<Record>> {
    Ok(query_records(
        c,
        "SELECT s.*, COALESCE(sp.prompt, s.system_prompt) AS _system_prompt_resolved, \
         COALESCE(tp.prompt, s.tool_names) AS _tool_names_resolved \
         FROM sessions s LEFT JOIN system_prompts sp ON sp.hash = s.system_prompt_hash \
         LEFT JOIN system_prompts tp ON tp.hash = s.tool_names WHERE s.id = ?",
        [session_id],
    )?
    .into_iter()
    .next()
    .map(session_row_dict))
}

/// Bind a JSON scalar as a SQL parameter.
pub(crate) fn json_param(v: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| V::Real(n.as_f64().unwrap_or(0.0)), V::Integer),
        Value::String(s) => V::Text(s.clone()),
        other => V::Text(other.to_string()),
    }
}

/// Set one column across a compression lineage; returns affected ids (`_set_lineage_column_in_transaction`).
pub(crate) fn set_lineage_column(
    c: &Connection,
    column: &str,
    session_id: &str,
    value: Value,
    extra_set_sql: &str,
) -> Result<Vec<String>> {
    let q = format!(
        "{} UPDATE sessions SET {column} = ?{extra_set_sql} WHERE id IN (SELECT id FROM lineage) RETURNING id",
        sql::LINEAGE_CTE
    );
    let mut stmt = c.prepare(&q)?;
    let ids = stmt
        .query_map(params![session_id, session_id, json_param(&value)], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

fn unarchive_auto_archived_lineage(c: &Connection, session_id: &str) -> Result<bool> {
    let manual = c
        .query_row(
            &format!(
                "{} SELECT 1 FROM sessions WHERE id IN (SELECT id FROM lineage) AND archived <> 0 \
                 AND COALESCE(auto_archived, 0) = 0 LIMIT 1",
                sql::LINEAGE_CTE
            ),
            [session_id, session_id],
            |_| Ok(()),
        )
        .optional()?;
    if manual.is_some() {
        return Ok(false);
    }
    Ok(c.execute(
        &format!(
            "{} UPDATE sessions SET archived = 0, auto_archived = 0 WHERE id IN (SELECT id FROM lineage) AND archived <> 0",
            sql::LINEAGE_CTE
        ),
        [session_id, session_id],
    )? > 0)
}

fn update_token_counts_tx(c: &Connection, session_id: &str, u: &TokenUsage) -> Result<()> {
    let has_usage = u.input_tokens != 0
        || u.output_tokens != 0
        || u.cache_read_tokens != 0
        || u.cache_write_tokens != 0
        || u.reasoning_tokens != 0
        || u.api_call_count != 0
        || u.estimated_cost_usd.is_some_and(|c| c != 0.0);
    let accounted = has_usage || u.actual_cost_usd.is_some_and(|c| c != 0.0);
    let gate = |v: &Option<String>| if accounted { v.clone() } else { None };
    let existing: Option<(Option<String>, Option<String>, Option<i64>)> = c
        .query_row(
            "SELECT model, billing_provider, api_call_count FROM sessions WHERE id = ?",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (cur_model, cur_provider, calls) = existing.unwrap_or_default();
    let model = u.model.as_deref().filter(|m| !m.is_empty());
    let provider = u.billing_provider.as_deref().filter(|p| !p.is_empty());
    if u.task.is_empty()
        && calls.unwrap_or(0) == 0
        && accounted
        && let (Some(model), Some(provider)) = (model, provider)
        && (cur_model.as_deref() != Some(model) || cur_provider.as_deref() != Some(provider))
    {
        c.execute(
            "UPDATE sessions SET model = ?, billing_provider = ?, billing_base_url = ?, billing_mode = ? WHERE id = ?",
            params![model, provider, u.billing_base_url, u.billing_mode, session_id],
        )?;
    }
    c.execute(
        if u.absolute {
            sql::TOKEN_UPDATE_ABSOLUTE
        } else {
            sql::TOKEN_UPDATE_DELTA
        },
        params![
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens,
            u.reasoning_tokens,
            u.estimated_cost_usd,
            u.actual_cost_usd,
            u.actual_cost_usd,
            u.cost_status,
            u.cost_source,
            u.pricing_version,
            gate(&u.billing_provider),
            gate(&u.billing_base_url),
            gate(&u.billing_mode),
            gate(&u.model),
            u.api_call_count,
            session_id
        ],
    )?;
    if let Some(clock) = &u.prompt_cache_clock {
        c.execute(
            "UPDATE sessions SET prompt_cache_clock = ? WHERE id = ?",
            params![clock, session_id],
        )?;
    }
    if !u.absolute && has_usage {
        record_model_usage(c, session_id, &u.task, u)?;
    }
    Ok(())
}

fn record_model_usage(c: &Connection, session_id: &str, task: &str, u: &TokenUsage) -> Result<()> {
    let sess: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = if task.is_empty() {
        c.query_row(
            "SELECT model, billing_provider, billing_base_url, billing_mode FROM sessions WHERE id = ?",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .unwrap_or_default()
    } else {
        Default::default()
    };
    let pick = |v: &Option<String>, fallback: Option<String>, default: &str| {
        v.clone()
            .filter(|s| !s.is_empty())
            .or(fallback.filter(|s| !s.is_empty()))
            .unwrap_or_else(|| default.into())
    };
    let t = now();
    c.execute(
        sql::MODEL_USAGE_UPSERT,
        params![
            session_id,
            pick(&u.model, sess.0, "unknown"),
            pick(&u.billing_provider, sess.1, ""),
            pick(&u.billing_base_url, sess.2, ""),
            pick(&u.billing_mode, sess.3, ""),
            task,
            u.api_call_count,
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens,
            u.reasoning_tokens,
            u.estimated_cost_usd.unwrap_or(0.0),
            u.actual_cost_usd.unwrap_or(0.0),
            u.cost_status,
            u.cost_source,
            t,
            t
        ],
    )?;
    Ok(())
}

/// Delegate-subagent ids (`_delegate_from` marker, recursive) to cascade-delete with `parents`.
pub(crate) fn collect_delegate_child_ids(
    c: &Connection,
    parents: &[String],
) -> Result<Vec<String>> {
    let mut found: Vec<String> = parents.iter().filter(|p| !p.is_empty()).cloned().collect();
    let seeds = found.len();
    let mut frontier = found.clone();
    let q = |n: usize| {
        let ph = placeholders(n);
        format!(
            "SELECT id FROM sessions WHERE {df} IN ({ph}) OR (parent_session_id IN ({ph}) AND {df} IS NOT NULL)",
            df = sql::DELEGATE_FROM
        )
    };
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for chunk in frontier.chunks(450) {
            let mut stmt = c.prepare(&q(chunk.len()))?;
            let ids: Vec<String> = stmt
                .query_map(params_from_iter(chunk.iter().chain(chunk)), |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in ids {
                if !found.contains(&id) {
                    found.push(id.clone());
                    next.push(id);
                }
            }
        }
        frontier = next;
    }
    Ok(found.split_off(seeds))
}

fn delete_delegate_children(c: &Connection, parents: &[String]) -> Result<Vec<String>> {
    let mut ids = collect_delegate_child_ids(c, parents)?;
    retire_sessions(c, &ids, false)?;
    for id in &ids {
        c.execute("DELETE FROM messages WHERE session_id = ?", [id])?;
        c.execute(
            "UPDATE sessions SET parent_session_id = NULL WHERE parent_session_id = ?",
            [id],
        )?;
        c.execute("DELETE FROM sessions WHERE id = ?", [id])?;
    }
    ids.sort();
    Ok(ids)
}

fn live_ledger(c: &Connection, id: &str) -> Result<bool> {
    Ok(c
        .query_row(
            "SELECT 1 FROM session_admissions WHERE target_session_id=? AND status IN ('queued','started','unknown') \
             UNION ALL SELECT 1 FROM worker_executions WHERE session_id=? AND status IN ('registered','running','unknown') LIMIT 1",
            [id, id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The deletion fence for ids deleted in this transaction (`retire_sessions`): refuse live ledger work,
/// drop the settled ledger rows (`ON DELETE RESTRICT`), and publish the retired-id tombstone.
// ponytail: settled admission/worker receipts are dropped, not archived into state_meta for exact retries,
// and media/spillover/local receipts are not retired; the gateway crate owns those verbs.
fn retire_sessions(c: &Connection, ids: &[String], expiring: bool) -> Result<()> {
    for sid in ids {
        let states: Vec<String> = {
            let mut stmt = c.prepare(
                "SELECT status FROM session_admissions WHERE target_session_id=? \
                 UNION ALL SELECT status FROM worker_executions WHERE session_id=?",
            )?;
            stmt.query_map([sid, sid], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        if let Some(live) = states.iter().find(|s| *s != "terminal") {
            return Err(Error::Refused(if live == "unknown" {
                "unknown_execution"
            } else {
                "session_busy"
            }));
        }
        c.execute(
            "DELETE FROM worker_receipts WHERE execution_id IN (SELECT execution_id FROM worker_executions WHERE session_id=?)",
            [sid],
        )?;
        c.execute("DELETE FROM worker_executions WHERE session_id=?", [sid])?;
        c.execute(
            "DELETE FROM session_admissions WHERE target_session_id=?",
            [sid],
        )?;
        let key = format!("{RETIRED_PREFIX}{sid}");
        if expiring {
            let value = pyfmt::json_dumps(
                &json!({"retired_at": now(), "own": true, "expires": true}),
                false,
            );
            c.execute(
                "INSERT INTO state_meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value \
                 WHERE json_valid(state_meta.value) AND json_extract(state_meta.value, '$.expires')",
                params![key, value],
            )?;
        } else {
            let value = pyfmt::json_dumps(&json!({"retired_at": now(), "own": true}), false);
            c.execute(
                "INSERT INTO state_meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=CASE \
                 WHEN NOT json_valid(state_meta.value) THEN json_remove(excluded.value, '$.own') \
                 WHEN json_extract(state_meta.value, '$.own') IS NOT NULL \
                 OR json_extract(state_meta.value, '$.expires') THEN excluded.value \
                 ELSE json_remove(excluded.value, '$.own') END",
                params![key, value],
            )?;
        }
        c.execute(
            "DELETE FROM state_meta WHERE key=?",
            [format!("gateway.api.settings.v1.{sid}")],
        )?;
        c.execute(
            "DELETE FROM state_meta WHERE key=?",
            [format!("gateway.viewer_close.v1:{sid}")],
        )?;
    }
    if !ids.is_empty() {
        c.execute(
            "DELETE FROM gateway_routing WHERE json_valid(entry_json) \
             AND json_extract(entry_json, '$.session_id') IN (SELECT value FROM json_each(?))",
            [serde_json::to_string(ids).unwrap_or_default()],
        )?;
    }
    Ok(())
}

/// Every member of the compression chains of `ids`, both directions (`_expand_compression_lineage`).
fn expand_compression_lineage(c: &Connection, ids: &[String]) -> Result<Vec<String>> {
    let mut seen: Vec<String> = ids.to_vec();
    let mut frontier = ids.to_vec();
    for _ in 0..lineage::CHAIN_CAP {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for sid in &frontier {
            for q in [
                format!(
                    "SELECT child.id FROM sessions parent JOIN sessions child ON child.parent_session_id = parent.id \
                     WHERE parent.id = ? AND parent.end_reason = 'compression' AND {}",
                    sql::CHAIN_CHILD_FILTER
                ),
                format!(
                    "SELECT parent.id FROM sessions child JOIN sessions parent ON parent.id = child.parent_session_id \
                     WHERE child.id = ? AND parent.end_reason = 'compression' AND {}",
                    sql::CHAIN_CHILD_FILTER
                ),
            ] {
                let mut stmt = c.prepare(&q)?;
                for id in stmt.query_map([sid], |r| r.get::<_, String>(0))? {
                    let id = id?;
                    if !seen.contains(&id) {
                        seen.push(id.clone());
                        next.push(id);
                    }
                }
            }
        }
        frontier = next;
    }
    Ok(seen)
}
