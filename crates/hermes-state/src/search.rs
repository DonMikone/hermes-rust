//! Message search: FTS5 query sanitizing and routing — unicode61 index, trigram index (CJK and Latin
//! misses), OR-relaxed retry, LIKE scans for tool rows and stale indexes (`conversation/_store/search.py`).

use crate::messages::decode_content;
use crate::sessions::json_param;
use crate::upstream_sql as sql;
use crate::{Error, Record, Result, Store, escape_like, placeholders, query_records};
use regex::Regex;
use rusqlite::{ErrorCode, params_from_iter};
use serde_json::{Value, json};
use std::sync::LazyLock;

/// Cap on user query input before sanitizing (`MAX_FTS5_QUERY_CHARS`).
pub const MAX_FTS5_QUERY_CHARS: usize = 2048;
/// Sources the trigram index excludes.
pub const FTS_TRIGRAM_EXCLUDED_SOURCES: [&str; 2] = ["cron", "subagent"];

static QUOTED_PHRASE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]*""#).unwrap());
static SPECIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[+{}():"^@/#&|~\[\]<>,;!?$=\\']"#).unwrap());
static STARS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*+").unwrap());
static LEADING_STAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|\s)\*").unwrap());
static LEADING_OP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(AND|OR|NOT)\b\s*").unwrap());
static TRAILING_OP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+(AND|OR|NOT)\s*$").unwrap());
static COMPOUND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\w+(?:[._-]\w+)+)\b").unwrap());
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]+"|\S+"#).unwrap());

const SELECT_TAIL: &str =
    "m.timestamp, m.tool_name, s.source, s.model, s.started_at AS session_started";
const LIKE_SNIPPET: &str = "substr(m.content, max(1, instr(m.content, ?) - 40), 120) AS snippet";
const LIKE_ANY_COLUMN: &str = "(m.content LIKE ? ESCAPE '\\' OR m.tool_name LIKE ? ESCAPE '\\' OR m.tool_calls LIKE ? ESCAPE '\\')";
const LIKE_COALESCED_COLUMN: &str = "(COALESCE(m.content, '') LIKE ? ESCAPE '\\' OR \
    COALESCE(m.tool_name, '') LIKE ? ESCAPE '\\' OR COALESCE(m.tool_calls, '') LIKE ? ESCAPE '\\')";

/// A `search_messages` call (upstream keyword names; defaults match upstream).
#[derive(Clone, Debug)]
pub struct SearchQuery {
    /// User query (keywords, `"phrases"`, AND/OR/NOT, `prefix*`).
    pub query: String,
    /// Only these sources.
    pub source_filter: Option<Vec<String>>,
    /// Not these sources.
    pub exclude_sources: Option<Vec<String>>,
    /// Only these roles (`tool` routes to a full-content LIKE scan).
    pub role_filter: Option<Vec<String>>,
    /// Page size (default 20).
    pub limit: i64,
    /// Page offset.
    pub offset: i64,
    /// None = BM25 rank; `newest`/`oldest` = timestamp then rank.
    pub sort: Option<String>,
    /// Include rewound rows.
    pub include_inactive: bool,
    /// Sessions started at or after (unix seconds).
    pub after_ts: Option<i64>,
    /// Sessions started before (unix seconds).
    pub before_ts: Option<i64>,
    /// Only inside these sessions.
    pub session_ids: Option<Vec<String>>,
    /// Only this session's rows that left its live transcript (archived + superseded originals).
    pub compacted_in_session: Option<String>,
    /// Attach ±1 neighbour context (`context` field).
    pub with_context: bool,
}

impl Default for SearchQuery {
    fn default() -> Self {
        SearchQuery {
            query: String::new(),
            source_filter: None,
            exclude_sources: None,
            role_filter: None,
            limit: 20,
            offset: 0,
            sort: None,
            include_inactive: false,
            after_ts: None,
            before_ts: None,
            session_ids: None,
            compacted_in_session: None,
            with_context: true,
        }
    }
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF | 0x3000..=0x303F | 0x3040..=0x309F
        | 0x30A0..=0x30FF | 0xAC00..=0xD7AF)
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(is_cjk)
}

fn count_cjk(s: &str) -> usize {
    s.chars().filter(|c| is_cjk(*c)).count()
}

fn is_operator(t: &str) -> bool {
    matches!(t.to_uppercase().as_str(), "AND" | "OR" | "NOT")
}

/// Strip surrounding `"` characters like Python `str.strip('"')`.
fn strip_quotes(s: &str) -> &str {
    s.trim_matches('"')
}

/// `_sanitize_fts5_query`: keep balanced quoted phrases, strip FTS5 specials, quote dotted/hyphenated terms.
pub fn sanitize_fts5_query(query: &str) -> String {
    let query: String = query.chars().take(MAX_FTS5_QUERY_CHARS).collect();
    let mut held: Vec<String> = Vec::new();
    let s = QUOTED_PHRASE_RE
        .replace_all(&query, |m: &regex::Captures| {
            held.push(m[0].to_string());
            format!("\u{0}Q{}\u{0}", held.len() - 1)
        })
        .replace('"', " ");
    let mut s = SPECIAL_RE.replace_all(&s, " ").into_owned();
    if s.contains('%') && !contains_cjk(&s) {
        s = s.replace('%', " ");
    }
    let s = STARS_RE.replace_all(&s, "*");
    let s = LEADING_STAR_RE.replace_all(&s, "$1");
    let s = LEADING_OP_RE.replace(s.trim(), "").into_owned();
    let s = TRAILING_OP_RE.replace(s.trim(), "").into_owned();
    let mut s = COMPOUND_RE.replace_all(&s, "\"$1\"").into_owned();
    for (i, q) in held.iter().enumerate() {
        s = s.replace(&format!("\u{0}Q{i}\u{0}"), q);
    }
    s.trim().to_string()
}

/// `_or_relaxed_query`: an implicit-AND query rewritten to match any term; None when it does not apply.
pub fn or_relaxed_query(query: &str) -> Option<String> {
    let mut units = Vec::new();
    for tok in TOKEN_RE.find_iter(query).map(|m| m.as_str()) {
        match tok.to_uppercase().as_str() {
            "OR" | "NOT" => return None,
            "AND" => {}
            _ => units.push(tok),
        }
    }
    (units.len() >= 2).then(|| units.join(" OR "))
}

/// `_quote_fts_tokens`: quote each non-operator token, keep AND/OR/NOT.
fn quote_fts_tokens(raw: &str) -> String {
    raw.split_whitespace()
        .map(|t| {
            if is_operator(t) {
                t.to_string()
            } else {
                format!("\"{}\"", t.replace('"', "\"\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn non_operator_tokens(raw: &str) -> Vec<&str> {
    raw.split_whitespace().filter(|t| !is_operator(t)).collect()
}

fn trigram_eligible_tokens(query: &str) -> bool {
    let toks = non_operator_tokens(strip_quotes(query).trim());
    !toks.is_empty() && toks.iter().all(|t| t.chars().count() >= 3)
}

fn strip_cjk_wildcards(raw: &str) -> String {
    if !raw.contains('*') {
        return raw.to_string();
    }
    let out = raw
        .split_whitespace()
        .map(|t| {
            if is_operator(t) {
                t
            } else {
                let s = t.trim_end_matches('*');
                if s.is_empty() { t } else { s }
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if out.is_empty() { raw.to_string() } else { out }
}

fn like_params(term: &str) -> [Value; 3] {
    let p = Value::String(format!("%{}%", escape_like(term)));
    [p.clone(), p.clone(), p]
}

fn flatten_text(decoded: &Value) -> String {
    match decoded {
        Value::Array(parts) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
                .filter(|t| !t.is_empty())
                .collect();
            let joined = texts.join(" ").trim().to_string();
            if joined.is_empty() {
                "[multimodal content]".into()
            } else {
                joined
            }
        }
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

fn select_sql(
    snippet: &str,
    from: &str,
    wheres: &[String],
    order_by: &str,
    limit_sql: &str,
) -> String {
    format!(
        "SELECT m.id, m.session_id, m.role, {snippet}, {SELECT_TAIL} FROM {from} JOIN sessions s ON s.id = m.session_id \
         WHERE {} {order_by} {limit_sql}",
        wheres.join(" AND ")
    )
}

impl SearchQuery {
    /// `_search_filter_clauses`.
    fn filters(&self, wheres: &mut Vec<String>, params: &mut Vec<Value>) {
        if let Some(sid) = &self.compacted_in_session {
            wheres.push(format!(
                "m.session_id = ? AND (m.compacted = 1 OR {})",
                sql::SUPERSEDED_ORIGINAL
            ));
            params.push(sid.as_str().into());
        } else if !self.include_inactive {
            wheres.push("(m.active = 1 OR m.compacted = 1)".into());
        }
        wheres.push("COALESCE(m.display_kind, '') <> 'hidden'".into());
        let mut list =
            |col: &str, neg: &str, vals: &Option<Vec<String>>, wheres: &mut Vec<String>| {
                if let Some(v) = vals {
                    wheres.push(format!("{col} {neg}IN ({})", placeholders(v.len())));
                    params.extend(v.iter().map(|s| Value::from(s.as_str())));
                }
            };
        list("s.source", "", &self.source_filter, wheres);
        list("s.source", "NOT ", &self.exclude_sources, wheres);
        if let Some(roles) = self.role_filter.as_ref().filter(|r| !r.is_empty()) {
            wheres.push(format!("m.role IN ({})", placeholders(roles.len())));
            params.extend(roles.iter().map(|s| Value::from(s.as_str())));
        }
        if let Some(a) = self.after_ts {
            wheres.push("s.started_at >= ?".into());
            params.push(a.into());
        }
        if let Some(b) = self.before_ts {
            wheres.push("s.started_at < ?".into());
            params.push(b.into());
        }
        if let Some(ids) = &self.session_ids {
            let ph = if ids.is_empty() {
                "NULL".into()
            } else {
                placeholders(ids.len())
            };
            wheres.push(format!("m.session_id IN ({ph})"));
            params.extend(ids.iter().map(|s| Value::from(s.as_str())));
        }
    }

    fn wants_tool_rows(&self) -> bool {
        self.role_filter
            .as_ref()
            .is_some_and(|r| r.iter().any(|x| x == "tool"))
    }

    fn order_by(&self) -> &'static str {
        match self
            .sort
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .as_deref()
        {
            Some("newest") => "ORDER BY m.timestamp DESC, rank",
            Some("oldest") => "ORDER BY m.timestamp ASC, rank",
            _ => "ORDER BY rank",
        }
    }
}

enum MatchErr {
    Operational,
    Corrupt(Error),
}

impl Store {
    fn run_rows(&self, q: &str, params: &[Value]) -> Result<Vec<Record>> {
        self.read(|c| query_records(c, q, params_from_iter(params.iter().map(json_param))))
    }

    fn fts_match(
        &self,
        table: &str,
        match_q: &str,
        sq: &SearchQuery,
    ) -> std::result::Result<Vec<Record>, MatchErr> {
        let mut wheres = vec![format!("{table} MATCH ?")];
        let mut params: Vec<Value> = vec![match_q.into()];
        sq.filters(&mut wheres, &mut params);
        params.extend([sq.limit.into(), sq.offset.into()]);
        let q = select_sql(
            &format!("snippet({table}, -1, '>>>', '<<<', '...', 40) AS snippet"),
            &format!("{table} JOIN messages m ON m.id = {table}.rowid"),
            &wheres,
            sq.order_by(),
            "LIMIT ? OFFSET ?",
        );
        self.run_rows(&q, &params).map_err(|e| match &e {
            Error::Sqlite(rusqlite::Error::SqliteFailure(f, _))
                if matches!(f.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) =>
            {
                MatchErr::Corrupt(e)
            }
            _ => MatchErr::Operational,
        })
    }

    /// `_match_rows` with fail-open: None when the query cannot run or the index is corrupt.
    fn match_rows(&self, table: &str, match_q: &str, sq: &SearchQuery) -> Option<Vec<Record>> {
        match self.fts_match(table, match_q, sq) {
            Ok(rows) => Some(rows),
            Err(MatchErr::Operational) => None,
            Err(MatchErr::Corrupt(e)) => {
                tracing::warn!(
                    "{table} search hit a corruption error ({e}); falling back to canonical LIKE."
                );
                self.mark_fts_stale();
                None
            }
        }
    }

    fn like_rows(
        &self,
        wheres: &[String],
        params: &[Value],
        order_by: &str,
        limit_sql: &str,
    ) -> Result<Vec<Record>> {
        self.run_rows(
            &select_sql(LIKE_SNIPPET, "messages m", wheres, order_by, limit_sql),
            params,
        )
    }

    /// `_search_messages_like_fallback`: the FTS boolean subset compiled to LIKE predicates.
    fn like_fallback(&self, query: &str, sq: &SearchQuery) -> Result<Vec<Record>> {
        let mut groups: Vec<Vec<(String, bool)>> = vec![Vec::new()];
        let mut negate = false;
        for tok in TOKEN_RE.find_iter(query).map(|m| m.as_str()) {
            match tok.to_uppercase().as_str() {
                "OR" => {
                    if !groups.last().is_some_and(Vec::is_empty) {
                        groups.push(Vec::new());
                    }
                    negate = false;
                }
                "AND" | "NEAR" => {}
                "NOT" => negate = true,
                _ => {
                    let term = strip_quotes(tok).trim_matches('*').trim();
                    if !term.is_empty() {
                        groups
                            .last_mut()
                            .expect("one group")
                            .push((term.to_string(), negate));
                        negate = false;
                    }
                }
            }
        }
        let mut compiled = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        let mut snippet_term: Option<String> = None;
        for group in groups.iter().filter(|g| g.iter().any(|(_, n)| !n)) {
            let mut clauses = Vec::new();
            for (term, neg) in group {
                clauses.push(if *neg {
                    format!("NOT {LIKE_COALESCED_COLUMN}")
                } else {
                    LIKE_COALESCED_COLUMN.into()
                });
                params.extend(like_params(term));
                if snippet_term.is_none() && !neg {
                    snippet_term = Some(term.clone());
                }
            }
            compiled.push(format!("({})", clauses.join(" AND ")));
        }
        let Some(snippet_term) = snippet_term else {
            return Ok(Vec::new());
        };
        let mut wheres = vec![format!("({})", compiled.join(" OR "))];
        sq.filters(&mut wheres, &mut params);
        let order = if sq
            .sort
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .as_deref()
            == Some("oldest")
        {
            "ASC"
        } else {
            "DESC"
        };
        let mut all = vec![Value::from(snippet_term)];
        all.extend(params);
        all.extend([sq.limit.into(), sq.offset.into()]);
        self.like_rows(
            &wheres,
            &all,
            &format!("ORDER BY m.timestamp {order}, m.id {order}"),
            "LIMIT ? OFFSET ?",
        )
    }

    fn search_stale(&self, query: &str, sq: &SearchQuery) -> Result<Vec<Record>> {
        let mut matches = self.like_fallback(query, sq)?;
        if matches.is_empty()
            && !contains_cjk(query)
            && let Some(relaxed) = or_relaxed_query(query)
        {
            matches = self.like_fallback(&relaxed, sq)?;
        }
        self.finalize(matches, sq)
    }

    /// `_search_cjk`: trigram for >=3 CJK chars per token, else a LIKE substring scan.
    fn search_cjk(
        &self,
        query: &str,
        wants_unindexed: bool,
        sq: &SearchQuery,
    ) -> Result<Vec<Record>> {
        let stripped = strip_cjk_wildcards(query);
        let raw = strip_quotes(&stripped).trim();
        let route_ok = count_cjk(raw) >= 3
            && !non_operator_tokens(raw)
                .iter()
                .any(|t| contains_cjk(t) && count_cjk(t) < 3)
            && self.trigram_available();
        if route_ok
            && !wants_unindexed
            && let Some(rows) = self.match_rows("messages_fts_trigram", &quote_fts_tokens(raw), sq)
        {
            return Ok(rows);
        }
        let toks = non_operator_tokens(raw);
        let toks = if toks.is_empty() { vec![raw] } else { toks };
        let mut params: Vec<Value> = toks.iter().flat_map(|t| like_params(t)).collect();
        let mut wheres = vec![format!(
            "({})",
            vec![LIKE_ANY_COLUMN; toks.len()].join(" OR ")
        )];
        sq.filters(&mut wheres, &mut params);
        let mut all = vec![Value::from(toks[0])];
        all.extend(params);
        all.extend([sq.limit.into(), sq.offset.into()]);
        self.like_rows(
            &wheres,
            &all,
            "ORDER BY m.timestamp DESC",
            "LIMIT ? OFFSET ?",
        )
    }

    /// Deferred-rebuild progress `(indexed, total)` or None.
    fn fts_rebuild_status(&self) -> Result<Option<(i64, i64)>> {
        let hw = self
            .get_meta("fts_rebuild_high_water")?
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|v| *v > 0);
        let Some(total) = hw else { return Ok(None) };
        let progress = self
            .get_meta("fts_rebuild_progress")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Ok(Some((progress, total)))
    }

    fn search_gap(&self, fts_query: &str, limit: i64, sq: &SearchQuery) -> Result<Vec<Record>> {
        let Some((indexed, total)) = self.fts_rebuild_status()? else {
            return Ok(Vec::new());
        };
        let terms: Vec<String> = TOKEN_RE
            .find_iter(fts_query)
            .map(|m| {
                strip_quotes(m.as_str())
                    .trim_matches('*')
                    .trim()
                    .to_string()
            })
            .filter(|t| {
                !t.is_empty() && !matches!(t.to_uppercase().as_str(), "AND" | "OR" | "NOT" | "NEAR")
            })
            .collect();
        if terms.is_empty() || limit <= 0 {
            return Ok(Vec::new());
        }
        let mut wheres = vec!["m.id > ? AND m.id <= ?".to_string()];
        wheres.extend(std::iter::repeat_n(
            LIKE_ANY_COLUMN.to_string(),
            terms.len(),
        ));
        let mut params: Vec<Value> = vec![indexed.into(), total.into()];
        params.extend(terms.iter().flat_map(|t| like_params(t)));
        sq.filters(&mut wheres, &mut params);
        let mut all = vec![Value::from(terms[0].as_str())];
        all.extend(params);
        all.push(limit.into());
        self.like_rows(&wheres, &all, "ORDER BY m.timestamp DESC", "LIMIT ?")
    }

    /// Attach ±1 neighbour context (200 chars each) when requested.
    fn finalize(&self, mut matches: Vec<Record>, sq: &SearchQuery) -> Result<Vec<Record>> {
        if sq.with_context {
            for batch in matches.chunks_mut(500) {
                let ids: Vec<Value> = batch.iter().filter_map(|m| m.get("id").cloned()).collect();
                let q = sql::CONTEXT_WINDOW.replace("{ids}", &placeholders(ids.len()));
                let rows = self.run_rows(&q, &ids).unwrap_or_default();
                for m in batch.iter_mut() {
                    let ctx: Vec<Value> = rows
                        .iter()
                        .filter(|r| r.get("match_id") == m.get("id"))
                        .map(|r| {
                            let text: String = flatten_text(&decode_content(r.get("content").unwrap_or(&Value::Null)))
                                .chars()
                                .take(200)
                                .collect();
                            json!({"role": r.get("role").cloned().unwrap_or(Value::Null), "content": text})
                        })
                        .collect();
                    m.insert("context".into(), Value::Array(ctx));
                }
            }
        }
        Ok(matches)
    }

    /// FTS5 search across session messages (`search_messages`): snippet, session metadata and context per hit.
    pub fn search_messages(&self, sq: &SearchQuery) -> Result<Vec<Record>> {
        if sq.query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let query = sanitize_fts5_query(&sq.query);
        if query.is_empty() {
            return Ok(Vec::new());
        }
        if sq.wants_tool_rows() {
            let rows = self.like_fallback(&query, sq)?;
            return self.finalize(rows, sq);
        }
        if !self.fts_stale() && self.fts_enabled() && self.get_meta("fts_stale")?.is_some() {
            self.mark_fts_stale();
        }
        if self.fts_stale() {
            return self.search_stale(&query, sq);
        }
        if !self.fts_enabled() {
            return Ok(Vec::new());
        }
        let wants_unindexed = sq.source_filter.as_ref().is_some_and(|s| {
            s.iter()
                .any(|x| FTS_TRIGRAM_EXCLUDED_SOURCES.contains(&x.as_str()))
        });
        let cjk = contains_cjk(&query);
        let mut matches = if cjk {
            self.search_cjk(&query, wants_unindexed, sq)?
        } else {
            match self.fts_match("messages_fts", &query, sq) {
                Ok(rows) => rows,
                Err(MatchErr::Operational) => return Ok(Vec::new()),
                Err(MatchErr::Corrupt(e)) => {
                    tracing::warn!(
                        "messages_fts search hit a corruption error ({e}); falling back to canonical LIKE."
                    );
                    self.mark_fts_stale();
                    return self.search_stale(&query, sq);
                }
            }
        };
        if (matches.len() as i64) < sq.limit
            && self.fts_rebuild_status()?.is_some()
            && let Ok(gap) = self.search_gap(&query, sq.limit - matches.len() as i64, sq)
        {
            for g in gap {
                if !matches.iter().any(|m| m.get("id") == g.get("id")) {
                    matches.push(g);
                }
            }
        }
        if matches.is_empty() && !cjk && self.trigram_available() && trigram_eligible_tokens(&query)
        {
            let fb = quote_fts_tokens(strip_quotes(&query).trim());
            if let Some(rows) = self.match_rows("messages_fts_trigram", &fb, sq) {
                matches = rows;
            }
        }
        if matches.is_empty()
            && !cjk
            && !self.fts_stale()
            && let Some(relaxed) = or_relaxed_query(&query)
            && let Some(rows) = self.match_rows("messages_fts", &relaxed, sq)
        {
            matches = rows;
        }
        if matches.is_empty() && self.fts_stale() {
            return self.search_stale(&query, sq);
        }
        self.finalize(matches, sq)
    }

    /// Surfaced sessions whose own id or chain id matches `query` (exact, then prefix, then substring).
    pub fn search_sessions_by_id(
        &self,
        query: &str,
        limit: i64,
        include_archived: bool,
    ) -> Result<Vec<Record>> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() || limit <= 0 {
            return Ok(Vec::new());
        }
        let mut candidates = self.list_sessions_rich(&crate::ListOptions {
            limit: (limit * 4).max(limit),
            include_archived,
            order_by_last_active: true,
            id_query: Some(needle.clone()),
            ..Default::default()
        })?;
        let score = |row: &Record| {
            let vals: Vec<String> = ["id", "_lineage_root_id"]
                .iter()
                .filter_map(|k| row.get(*k).and_then(Value::as_str))
                .filter(|v| !v.is_empty())
                .map(str::to_lowercase)
                .collect();
            if vals.contains(&needle) {
                0
            } else if vals.iter().any(|v| v.starts_with(&needle)) {
                1
            } else {
                2
            }
        };
        candidates.sort_by_key(score);
        candidates.truncate(limit as usize);
        Ok(candidates)
    }

    /// Whether FTS was detached (`fts_stale`) and search answers from LIKE scans.
    pub fn search_is_stale(&self) -> Result<bool> {
        Ok(self.fts_stale() || self.get_meta("fts_stale")?.is_some())
    }
}
