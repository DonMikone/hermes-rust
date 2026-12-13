//! Article memory (backends `okf` and `sqlite`): unlimited storage, an index of the agent notes
//! plus the user facts in the prompt (bounded by `memory.memory_char_limit` /
//! `memory.user_char_limit`), and a `memory` tool with read/search/list.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::builtin::{self, ENTRY_DELIMITER, PATCH_DROP_HINT, chars, obj, render_block, usage_pct};
use crate::fsutil::FileLock;
use crate::okf::Okf;
use crate::sqlite::Db;
use crate::threat::{self, Scope};
use crate::tool::bound_error_text;
use crate::{Backend, GateDecision, MemoryConfig, MemoryError, Target, WriteGate, mirror};
use hermes_core::config::truthy;
use hermes_core::group_thousands;
use hermes_core::pyjson::{Style, dumps, py_str};

/// Max chars of an article description (one line).
pub const DESCRIPTION_MAX: usize = 160;
const LIST_DEFAULT: usize = 20;
const SEARCH_DEFAULT: usize = 10;
const PAGE_MAX: usize = 100;
const NOTE: &str = "Write saved. This update is complete — do not repeat it.";

/// One memory article.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Article {
    /// OKF slug or SQLite row id.
    pub id: String,
    pub target: Target,
    pub title: String,
    pub description: String,
    pub body: String,
    pub tags: Vec<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub last_used_at: Option<String>,
    pub uses: i64,
}

impl Article {
    /// The memory-index line `- [<id>] <title> — <description>`.
    pub fn index_line(&self) -> String {
        format!("- {}", self.mirror_entry())
    }

    /// The index line as mirrored into `MEMORY.md` (without the list dash).
    pub fn mirror_entry(&self) -> String {
        if self.description.is_empty() {
            format!("[{}] {}", self.id, self.title)
        } else {
            format!("[{}] {} — {}", self.id, self.title, self.description)
        }
    }

    fn summary(&self) -> Value {
        json!({"id": self.id, "target": self.target.as_str(), "title": self.title, "description": self.description, "tags": self.tags, "updated_at": self.updated_at})
    }
}

/// Epoch millis of an RFC 3339 date-time or a date-only value (start of that day, UTC).
fn ts(s: Option<&str>) -> Option<i64> {
    let s = s?.trim();
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp_millis())
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
                .map(|d| d.and_utc().timestamp_millis())
        })
}

fn cmp_id(a: &str, b: &str) -> Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

/// Index order: last used (newest first), then last updated (newest first), then id.
pub fn sort_index(v: &mut [Article]) {
    v.sort_by(|a, b| {
        ts(b.last_used_at.as_deref())
            .cmp(&ts(a.last_used_at.as_deref()))
            .then(ts(b.updated_at.as_deref()).cmp(&ts(a.updated_at.as_deref())))
            .then(cmp_id(&a.id, &b.id))
    });
}

/// USER order: last updated (newest first), then id.
pub fn sort_updated(v: &mut [Article]) {
    v.sort_by(|a, b| {
        ts(b.updated_at.as_deref())
            .cmp(&ts(a.updated_at.as_deref()))
            .then(cmp_id(&a.id, &b.id))
    });
}

/// Largest prefix of `items` (joined by `sep`) that fits `budget` chars together with the
/// overflow line for the rest.
fn fit(items: &[String], sep: &str, overflow: impl Fn(usize) -> String, budget: usize) -> String {
    let n = items.len();
    let sep_len = chars(sep);
    let mut joined = 0;
    let mut best = None;
    for k in 0..=n {
        if k > 0 {
            joined += chars(&items[k - 1]) + if k > 1 { sep_len } else { 0 };
        }
        if joined > budget {
            break;
        }
        let total = if k == n {
            joined
        } else {
            joined + usize::from(k > 0) + chars(&overflow(n - k))
        };
        if total <= budget {
            best = Some(k);
        }
    }
    let k = best.unwrap_or(0);
    let mut out = items[..k].join(sep);
    if k < n {
        if k > 0 {
            out.push('\n');
        }
        out.push_str(&overflow(n - k));
    }
    out
}

fn header_budget(target: Target, limit: usize) -> usize {
    let sep = "═".repeat(46);
    let header = format!(
        "{sep}\n{} [{}]\n{sep}\n",
        builtin::header(target),
        usage_pct(limit, limit)
    );
    limit.saturating_sub(chars(&header))
}

fn blocked(id: &str, text: &str) -> Option<String> {
    let findings = threat::scan_for_threats(text, Scope::Strict);
    (!findings.is_empty()).then(|| {
        format!(
            "[BLOCKED: article contained threat pattern(s): {}. Removed from system prompt; use memory(action=\"remove\", id=\"{id}\") to delete the original.]",
            findings.join(", ")
        )
    })
}

/// MEMORY prompt block: index lines of `articles` (already in index order), the whole block
/// within `limit` chars, ending in an overflow line when articles were left out.
pub fn render_index_block(articles: &[Article], limit: usize) -> Option<String> {
    if articles.is_empty() {
        return None;
    }
    let lines: Vec<String> = articles
        .iter()
        .map(
            |a| match blocked(&a.id, &format!("{}\n{}", a.title, a.description)) {
                Some(b) => format!("- [{}] {b}", a.id),
                None => a.index_line(),
            },
        )
        .collect();
    let content = fit(
        &lines,
        "\n",
        |n| format!("… {n} more articles — use memory(action=\"list\"|\"search\")"),
        header_budget(Target::Memory, limit),
    );
    Some(render_block(Target::Memory, &content, limit))
}

/// USER prompt block: full bodies of `articles` (already newest first), the whole block within
/// `limit` chars, ending in an overflow line when facts were left out.
pub fn render_user_block(articles: &[Article], limit: usize) -> Option<String> {
    if articles.is_empty() {
        return None;
    }
    let bodies: Vec<String> = articles
        .iter()
        .map(|a| blocked(&a.id, &a.body).unwrap_or_else(|| a.body.clone()))
        .collect();
    let content = fit(
        &bodies,
        ENTRY_DELIMITER,
        |n| format!("… {n} more user facts — use memory(action=\"list\", target=\"user\")"),
        header_budget(Target::User, limit),
    );
    Some(render_block(Target::User, &content, limit))
}

/// Short title for imported free text: its first line, cut at a word boundary near 60 chars.
pub(crate) fn derive_title(text: &str) -> String {
    cut(first_line(text), 60)
}

/// One-line description for imported free text (≤ 160 chars).
pub(crate) fn derive_description(text: &str) -> String {
    cut(first_line(text), DESCRIPTION_MAX)
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

fn cut(line: &str, max: usize) -> String {
    if chars(line) <= max {
        return line.to_owned();
    }
    let head: String = line.chars().take(max - 1).collect();
    let head = match head.rfind(char::is_whitespace) {
        Some(i) if i > 0 => head[..i].trim_end().to_owned(),
        _ => head,
    };
    format!("{head}…")
}

/// Storage of an article backend.
pub(crate) enum Store {
    Okf(Okf),
    Sqlite(Db),
}

impl Store {
    pub(crate) fn open(dir: &Path, backend: Backend) -> Result<Store, MemoryError> {
        Ok(match backend {
            Backend::Okf => Store::Okf(Okf::open(&dir.join("wiki"))?),
            Backend::Sqlite => Store::Sqlite(Db::open(&dir.join("memory.db"))?),
            Backend::Builtin => {
                return Err(MemoryError::Other(
                    "builtin is not an article backend".into(),
                ));
            }
        })
    }

    pub(crate) fn all(&self) -> Result<Vec<Article>, MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.all()),
            Store::Sqlite(d) => d.all(),
        }
    }

    pub(crate) fn get(&self, id: &str) -> Result<Option<Article>, MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.get(id)),
            Store::Sqlite(d) => d.get(id),
        }
    }

    pub(crate) fn insert(&mut self, a: &Article, now: &str) -> Result<String, MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.insert(a, now)?),
            Store::Sqlite(d) => d.insert(a, now),
        }
    }

    pub(crate) fn update(&mut self, a: &Article, now: &str) -> Result<(), MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.update(a, now)?),
            Store::Sqlite(d) => d.update(a, now),
        }
    }

    fn delete(&mut self, id: &str, now: &str) -> Result<Option<Article>, MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.delete(id, now)?),
            Store::Sqlite(d) => d.delete(id),
        }
    }

    fn touch(&mut self, id: &str, now: &str) -> Result<(), MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.touch(id, now)?),
            Store::Sqlite(d) => d.touch(id, now),
        }
    }

    fn search(
        &self,
        query: &str,
        target: Option<Target>,
        limit: usize,
    ) -> Result<Vec<Article>, MemoryError> {
        match self {
            Store::Okf(o) => Ok(o.search(query, target, limit)),
            Store::Sqlite(d) => d.search(query, target, limit),
        }
    }

    /// Articles of `target` in prompt order (index order for MEMORY, newest first for USER).
    pub(crate) fn sorted(&self, target: Target) -> Result<Vec<Article>, MemoryError> {
        let mut v: Vec<Article> = self
            .all()?
            .into_iter()
            .filter(|a| a.target == target)
            .collect();
        match target {
            Target::Memory => sort_index(&mut v),
            Target::User => sort_updated(&mut v),
        }
        Ok(v)
    }
}

pub(crate) fn fmt_ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn fail(message: impl AsRef<str>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("success".into(), false.into());
    m.insert("error".into(), bound_error_text(message.as_ref()).into());
    m
}

/// Validated write of one tool call.
enum Write {
    Add(Article),
    Replace { old: Article, new: Article },
    Patch { old: Article, new: Article },
    Remove(Article),
}

/// Article memory over the `okf` or `sqlite` store.
pub struct ArticleMemory {
    dir: PathBuf,
    backend: Backend,
    store: Store,
    cfg: MemoryConfig,
    snapshot: [String; 2],
    pub(crate) clock: fn() -> DateTime<Utc>,
}

impl ArticleMemory {
    /// Open the store under `memories_dir`, import drift from `MEMORY.md`/`USER.md`, re-mirror
    /// and capture the prompt snapshot.
    pub fn open(
        memories_dir: &Path,
        backend: Backend,
        cfg: MemoryConfig,
    ) -> Result<ArticleMemory, MemoryError> {
        let mut m = ArticleMemory {
            dir: memories_dir.to_path_buf(),
            backend,
            store: Store::open(memories_dir, backend)?,
            cfg,
            snapshot: [String::new(), String::new()],
            clock: Utc::now,
        };
        m.load()?;
        Ok(m)
    }

    pub fn config(&self) -> &MemoryConfig {
        &self.cfg
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    fn now(&self) -> String {
        fmt_ts((self.clock)())
    }

    fn lock(&self) -> Result<FileLock, MemoryError> {
        Ok(FileLock::acquire(&self.dir.join(".articles"))?)
    }

    /// Sync the mirror (importing Python-side changes) and re-capture the prompt snapshot.
    pub fn load(&mut self) -> Result<(), MemoryError> {
        {
            let _lock = self.lock()?;
            let now = self.now();
            mirror::sync(&self.dir, &mut self.store, &self.cfg, &now, true)?;
        }
        for t in [Target::Memory, Target::User] {
            let articles = self.store.sorted(t)?;
            let limit = self.cfg.char_limit(t);
            let block = if !self.cfg.target_enabled(t) {
                None
            } else if t == Target::Memory {
                render_index_block(&articles, limit)
            } else {
                render_user_block(&articles, limit)
            };
            self.snapshot[t as usize] = block.unwrap_or_default();
        }
        Ok(())
    }

    /// Frozen load-time prompt block for `target`.
    pub fn format_for_system_prompt(&self, target: Target) -> Option<&str> {
        let s = &self.snapshot[target as usize];
        (!s.is_empty()).then_some(s.as_str())
    }

    /// Every article (any order).
    pub fn articles(&self) -> Result<Vec<Article>, MemoryError> {
        self.store.all()
    }

    /// Run one `memory` tool call; returns the JSON result string.
    pub fn handle(&mut self, args: &Value, gate: &mut dyn WriteGate) -> String {
        dumps(
            &Value::Object(self.dispatch(args, Some(gate))),
            Style::UNICODE,
        )
    }

    /// Replay a staged write, bypassing the gate.
    pub fn apply_pending(&mut self, payload: &Value) -> Value {
        Value::Object(self.dispatch(payload, None))
    }

    fn dispatch(&mut self, args: &Value, gate: Option<&mut dyn WriteGate>) -> Map<String, Value> {
        let action = args
            .get("action")
            .filter(|v| truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let result = match action.as_str() {
            "" => Err(fail(
                "Missing required parameter: 'action' (add, patch, replace, remove, read, search or list).",
            )),
            "add" | "patch" | "replace" | "remove" => self
                .plan_write(&action, args)
                .and_then(|w| self.gated_write(&action, args, w, gate)),
            "read" => self.read(args),
            "search" => self.search(args),
            "list" => self.list(args),
            other => Err(fail(format!(
                "Unknown action '{other}'. Use: add, patch, replace, remove, read, search, list"
            ))),
        };
        result.unwrap_or_else(|e| e)
    }

    fn target_arg(
        &self,
        args: &Value,
        required: bool,
    ) -> Result<Option<Target>, Map<String, Value>> {
        let Some(v) = args.get("target").filter(|v| !v.is_null()) else {
            return if required {
                Err(fail(
                    "Missing required target. Retry with target='memory' or target='user'. Nothing was written.",
                ))
            } else {
                Ok(None)
            };
        };
        let t = v.as_str().and_then(Target::parse).ok_or_else(|| {
            fail(format!(
                "Invalid memory target '{}'. Use 'memory' or 'user'.",
                py_str(v)
            ))
        })?;
        self.check_enabled(t)?;
        Ok(Some(t))
    }

    fn check_enabled(&self, t: Target) -> Result<(), Map<String, Value>> {
        if self.cfg.target_enabled(t) {
            Ok(())
        } else {
            Err(fail(format!(
                "Memory target '{}' is disabled in memory config.",
                t.as_str()
            )))
        }
    }

    fn article_arg(&self, args: &Value, action: &str) -> Result<Article, Map<String, Value>> {
        let id = match args.get("id") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            _ => {
                return Err(fail(format!(
                    "id is required for '{action}': copy it from the memory index or from list/search results."
                )));
            }
        };
        let a = self
            .store
            .get(&id)
            .map_err(|e| fail(format!("memory store error: {e}")))?
            .ok_or_else(|| fail(format!("No article with id '{id}'. Use memory(action=\"list\") or memory(action=\"search\") to find it.")))?;
        self.check_enabled(a.target)?;
        Ok(a)
    }

    fn validate_fields(
        &self,
        title: Option<&str>,
        description: Option<&str>,
        body: Option<&str>,
    ) -> Result<(), Map<String, Value>> {
        if let Some(t) = title {
            if t.is_empty() {
                return Err(fail("title cannot be empty: a short name for the article."));
            }
            if t.contains('\n') {
                return Err(fail("title must be one line."));
            }
        }
        if let Some(d) = description {
            if d.is_empty() {
                return Err(fail(
                    "description cannot be empty: one line (max 160 chars) summarizing the article; the memory index shows it.",
                ));
            }
            if d.contains('\n') {
                return Err(fail("description must be one line (max 160 chars)."));
            }
            if chars(d) > DESCRIPTION_MAX {
                return Err(fail(format!(
                    "description is {} chars; the limit is {DESCRIPTION_MAX} (one line).",
                    chars(d)
                )));
            }
        }
        if let Some(b) = body {
            if b.is_empty() {
                return Err(fail(format!("content cannot be empty. {PATCH_DROP_HINT}")));
            }
            let limit = self.cfg.article_char_limit;
            if chars(b) > limit {
                return Err(fail(format!(
                    "Article body is {} chars; the limit is {} chars (hermes_rs.memory.article_char_limit). Split it into several articles or shorten it.",
                    group_thousands(chars(b)),
                    group_thousands(limit)
                )));
            }
        }
        Ok(())
    }

    fn plan_write(&self, action: &str, args: &Value) -> Result<Write, Map<String, Value>> {
        let text = |k: &str| match args.get(k) {
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(v) if !v.is_null() => Some(py_str(v).trim().to_owned()),
            _ => None,
        };
        let tags = match args.get("tags") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) if items.iter().all(Value::is_string) => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            ),
            Some(_) => return Err(fail("tags must be a list of strings.")),
        };
        let content = text("content")
            .or_else(|| text("new_text"))
            .filter(|c| !c.is_empty());
        let (title, description) = (text("title"), text("description"));
        let w = match action {
            "add" => {
                let target = self.target_arg(args, true)?.unwrap_or_default();
                let Some(title) = title.filter(|t| !t.is_empty()) else {
                    return Err(fail(
                        "title is required for 'add': a short name for the article.",
                    ));
                };
                let Some(description) = description.filter(|d| !d.is_empty()) else {
                    return Err(fail(
                        "description is required for 'add': one line (max 160 chars) summarizing the article; the memory index shows it.",
                    ));
                };
                let Some(body) = content else {
                    return Err(fail("content is required for 'add': the article body."));
                };
                self.validate_fields(Some(&title), Some(&description), Some(&body))?;
                Write::Add(Article {
                    target,
                    title,
                    description,
                    body,
                    tags: tags.unwrap_or_default(),
                    ..Article::default()
                })
            }
            "replace" => {
                let old = self.article_arg(args, action)?;
                if title.is_none() && description.is_none() && tags.is_none() && content.is_none() {
                    return Err(fail(
                        "'replace' needs at least one of title, description, tags or content.",
                    ));
                }
                self.validate_fields(title.as_deref(), description.as_deref(), content.as_deref())?;
                let mut new = old.clone();
                new.title = title.unwrap_or(new.title);
                new.description = description.unwrap_or(new.description);
                new.tags = tags.unwrap_or(new.tags);
                new.body = content.unwrap_or(new.body);
                if new == old {
                    return Err(fail(
                        "Replace is a no-op: the article already has these values.",
                    ));
                }
                Write::Replace { old, new }
            }
            "patch" => {
                let old = self.article_arg(args, action)?;
                // The span keeps its whitespace: it is part of the text being replaced.
                let old_text = args.get("old_text").and_then(Value::as_str).unwrap_or("");
                if old_text.trim().is_empty() {
                    return Err(fail(
                        "old_text is required for 'patch': the exact span of the body to change.",
                    ));
                }
                let Some(new_text) = args
                    .get("content")
                    .or_else(|| args.get("new_text"))
                    .and_then(Value::as_str)
                    .filter(|c| !c.trim().is_empty())
                else {
                    return Err(fail(format!(
                        "content (the new text for the old_text span) is required for 'patch' action. {PATCH_DROP_HINT}"
                    )));
                };
                if !old.body.contains(old_text) {
                    return Err(fail(format!(
                        "old_text '{old_text}' does not occur in article {}. Read it first and copy the span verbatim.",
                        old.id
                    )));
                }
                let body = builtin::patch_entry(&old.body, old_text, new_text)
                    .map_err(|(m, _)| fail(m))?;
                self.validate_fields(None, None, Some(&body))?;
                let mut new = old.clone();
                new.body = body;
                Write::Patch { old, new }
            }
            _ => Write::Remove(self.article_arg(args, action)?),
        };
        if let Write::Add(a) | Write::Replace { new: a, .. } = &w {
            let scanned = format!(
                "{}\n{}\n{}\n{}",
                a.title,
                a.description,
                a.tags.join(" "),
                a.body
            );
            if let Some(e) = builtin::scan_memory_content(&scanned) {
                return Err(fail(e));
            }
        }
        Ok(w)
    }

    fn gated_write(
        &mut self,
        action: &str,
        args: &Value,
        w: Write,
        gate: Option<&mut dyn WriteGate>,
    ) -> Result<Map<String, Value>, Map<String, Value>> {
        if let Some(gate) = gate {
            let target = match &w {
                Write::Add(a)
                | Write::Remove(a)
                | Write::Replace { old: a, .. }
                | Write::Patch { old: a, .. } => a.target,
            };
            let label = crate::tool::label(target);
            let mut payload = args.clone();
            if let Some(o) = payload.as_object_mut() {
                o.insert("backend".into(), self.backend.as_str().into());
            }
            let (summary, detail) = match &w {
                Write::Add(a) => (
                    format!("add to {label}"),
                    format!("{}: {}", a.title, a.body),
                ),
                Write::Replace { old, new } => (
                    format!("replace in {label}"),
                    format!(
                        "article {} ({})\nbecomes: {} — {}\n{}",
                        old.id, old.title, new.title, new.description, new.body
                    ),
                ),
                Write::Patch { old, .. } => (
                    format!("patch in {label}"),
                    format!(
                        "article {} ({})\nspan '{}' becomes: {} (rest of the article is kept)",
                        old.id,
                        old.title,
                        py_str(args.get("old_text").unwrap_or(&Value::Null)),
                        py_str(
                            args.get("content")
                                .or_else(|| args.get("new_text"))
                                .unwrap_or(&Value::Null)
                        )
                    ),
                ),
                Write::Remove(a) => (
                    format!("remove from {label}"),
                    format!("article {}: {}", a.id, a.title),
                ),
            };
            if action != "add" && gate.unattended_review() {
                let summary: String = format!(
                    "background review consolidation ({action} on {}): {detail}",
                    target.as_str()
                )
                .chars()
                .take(200)
                .collect();
                return Err(match gate.stage(&payload, &summary) {
                    Ok(id) => obj(
                        json!({"success": true, "staged": true, "proposal_staged": true, "pending_id": id,
                        "message": format!("Background review may not delete memory entries unattended. The proposed {action} was staged for your approval — review it with /memory pending (approve to apply, discard to drop).")}),
                    ),
                    Err(_) => fail(
                        "Background review may not change or delete memory articles ('patch'/'replace'/'remove'); 'add' is still available.",
                    ),
                });
            }
            match gate.evaluate(&summary, &detail) {
                GateDecision::Allow => {}
                GateDecision::Blocked(m) => return Err(fail(m)),
                GateDecision::Staged(m) => {
                    let short: String = detail.chars().take(120).collect();
                    return Err(match gate.stage(&payload, &format!("{summary}: {short}")) {
                        Ok(id) => obj(
                            json!({"success": true, "staged": true, "pending_id": id, "message": m}),
                        ),
                        Err(e) => fail(e),
                    });
                }
            }
        }
        self.apply(w)
            .map_err(|e| fail(format!("memory store error: {e}")))
    }

    fn success(
        &self,
        target: Target,
        id: &str,
        message: &str,
        extra: Map<String, Value>,
    ) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("success".into(), true.into());
        m.insert("done".into(), true.into());
        m.insert("target".into(), target.as_str().into());
        m.insert("id".into(), id.into());
        m.insert("message".into(), message.into());
        m.extend(extra);
        m.insert("note".into(), NOTE.into());
        m
    }

    fn apply(&mut self, w: Write) -> Result<Map<String, Value>, MemoryError> {
        let _lock = self.lock()?;
        let now = self.now();
        let result = match w {
            Write::Add(a) => {
                if let Some(dup) = self
                    .store
                    .all()?
                    .into_iter()
                    .find(|x| x.target == a.target && x.body == a.body)
                {
                    return Ok(self.success(
                        a.target,
                        &dup.id,
                        "Article already exists (no duplicate added).",
                        Map::new(),
                    ));
                }
                let id = self.store.insert(&a, &now)?;
                self.success(a.target, &id, "Article added.", Map::new())
            }
            Write::Replace { old, new } => {
                self.store.update(&new, &now)?;
                let mut extra = Map::new();
                if old.body != new.body {
                    extra.insert("replaced_entry".into(), old.body.into());
                }
                self.success(new.target, &new.id, "Article replaced.", extra)
            }
            Write::Patch { new, .. } => {
                self.store.update(&new, &now)?;
                self.success(new.target, &new.id, "Article patched.", Map::new())
            }
            Write::Remove(a) => {
                self.store.delete(&a.id, &now)?;
                let extra = obj(
                    json!({"removed_article": {"title": a.title, "description": a.description}}),
                );
                self.success(a.target, &a.id, "Article removed.", extra)
            }
        };
        mirror::sync(&self.dir, &mut self.store, &self.cfg, &now, true)?;
        Ok(result)
    }

    fn read(&mut self, args: &Value) -> Result<Map<String, Value>, Map<String, Value>> {
        let a = self.article_arg(args, "read")?;
        let now = self.now();
        self.store
            .touch(&a.id, &now)
            .map_err(|e| fail(format!("memory store error: {e}")))?;
        Ok(obj(json!({"success": true, "article": {
            "id": a.id, "target": a.target.as_str(), "title": a.title, "description": a.description, "tags": a.tags,
            "body": a.body, "updated_at": a.updated_at, "last_used_at": now, "uses": a.uses + 1}})))
    }

    fn page(
        args: &Value,
        key: &str,
        default: usize,
        max: usize,
    ) -> Result<usize, Map<String, Value>> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(v) => v
                .as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .map(|n| (n as usize).min(max))
                .ok_or_else(|| fail(format!("{key} must be a non-negative integer."))),
        }
    }

    fn search(&self, args: &Value) -> Result<Map<String, Value>, Map<String, Value>> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if query.is_empty() {
            return Err(fail("query is required for 'search'."));
        }
        let target = self.target_arg(args, false)?;
        let limit = Self::page(args, "limit", SEARCH_DEFAULT, PAGE_MAX)?.max(1);
        let found: Vec<Article> = self
            .store
            .search(query, target, limit * 2)
            .map_err(|e| fail(format!("memory store error: {e}")))?
            .into_iter()
            .filter(|a| self.cfg.target_enabled(a.target))
            .take(limit)
            .collect();
        Ok(obj(
            json!({"success": true, "query": query, "count": found.len(), "results": found.iter().map(Article::summary).collect::<Vec<_>>()}),
        ))
    }

    fn list(&self, args: &Value) -> Result<Map<String, Value>, Map<String, Value>> {
        let target = self.target_arg(args, false)?;
        let tag = args
            .get("tag")
            .and_then(Value::as_str)
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty());
        let offset = Self::page(args, "offset", 0, usize::MAX)?;
        let limit = Self::page(args, "limit", LIST_DEFAULT, PAGE_MAX)?.max(1);
        let mut all: Vec<Article> = self
            .store
            .all()
            .map_err(|e| fail(format!("memory store error: {e}")))?
            .into_iter()
            .filter(|a| self.cfg.target_enabled(a.target) && target.is_none_or(|t| a.target == t))
            .filter(|a| {
                tag.as_ref()
                    .is_none_or(|t| a.tags.iter().any(|x| x.to_lowercase() == *t))
            })
            .collect();
        sort_index(&mut all);
        let page: Vec<Value> = all
            .iter()
            .skip(offset)
            .take(limit)
            .map(Article::summary)
            .collect();
        Ok(obj(
            json!({"success": true, "total": all.len(), "offset": offset, "limit": limit, "articles": page}),
        ))
    }
}

const DESCRIPTION: &str = "Save durable facts to persistent memory that survive across sessions. Memory is a set of articles, each with a title, a one-line description, optional tags and a body. Every future turn sees the index of your notes (one line per article: [id] title — description) and the user facts in full; read a note's body with action='read'.\n\nACTIONS: 'add' (target, title, description, content, tags?) creates an article; 'patch' (id, old_text, content) replaces one span of the body; 'replace' (id plus any of title, description, tags, content) rewrites those fields; 'remove' (id) deletes; 'read' (id) returns the full article; 'search' (query, target?, limit?) and 'list' (target?, tag?, offset?, limit?) find articles. One call makes one change.\n\nWHEN: only for facts that apply to EVERY session regardless of task: who the user is, stable environment facts, standing conventions with no task home. Anything learned while doing a task (procedures, pitfalls, and the user's preferences and corrections for that kind of work) belongs in the task's skill via skill_manage, where it loads only when relevant.\n\nTARGETS: 'user' = who the user is (name, role, preferences, style); user facts are shown in full, so keep them short. 'memory' = your notes (environment, conventions, tool quirks, lessons); only their index line is shown, so make the description say when the note matters.\n\nSKIP: trivial/obvious info, easily re-discovered facts, raw data dumps, task progress, completed-work logs, temporary TODO state (use session_search for those).";

/// `memory` tool schema for the article backends.
pub fn schema(cfg: &MemoryConfig) -> Value {
    let targets: Vec<&str> = [Target::Memory, Target::User]
        .into_iter()
        .filter(|&t| cfg.target_enabled(t))
        .map(Target::as_str)
        .collect();
    json!({
        "name": "memory",
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["add", "patch", "replace", "remove", "read", "search", "list"], "description": "What to do; see the tool description for the fields each action uses."},
                "target": {"type": "string", "enum": targets, "description": "Which store: 'memory' for your notes, 'user' for user facts. Required for 'add'; filters 'search' and 'list'."},
                "id": {"type": "string", "description": "Article id as shown in the memory index or in list/search results. Required for patch, replace, remove and read."},
                "title": {"type": "string", "description": "Short article name (one line). Required for 'add'."},
                "description": {"type": "string", "maxLength": DESCRIPTION_MAX, "description": "One line (max 160 chars) saying what the article holds and when it matters; the memory index shows it. Required for 'add'."},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional short labels for 'add' and 'replace'."},
                "content": {"type": "string", "description": format!("Article body (max {} chars) for 'add' and 'replace'; for 'patch', the text that replaces old_text.", group_thousands(cfg.article_char_limit))},
                "old_text": {"type": "string", "description": "'patch' only: the exact span of the body to change (it must occur once)."},
                "query": {"type": "string", "description": "Search terms for 'search'."},
                "tag": {"type": "string", "description": "'list' only: return articles carrying this tag."},
                "offset": {"type": "integer", "minimum": 0, "description": "'list' only: articles to skip (default 0)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": PAGE_MAX, "description": "Max results: 'search' default 10, 'list' default 20, at most 100."},
            },
            "required": ["action"],
        },
    })
}

#[cfg(test)]
mod tests;
