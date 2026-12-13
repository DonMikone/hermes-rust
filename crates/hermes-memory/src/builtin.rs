//! Builtin memory: bounded `§`-delimited `MEMORY.md` / `USER.md`, byte-compatible port of
//! upstream `tools/memory_tool_store.py` (`MemoryStore`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use crate::Target;
use crate::fsutil::{self, FileLock};
use crate::threat::{self, Scope};
use hermes_core::fsutil::{Mode, atomic_write};
use hermes_core::group_thousands;

/// Block header titles; `agent/conversation_compression.py` matches them — keep in lockstep.
pub const MEMORY_HEADER: &str = "MEMORY (your personal notes)";
pub const USER_HEADER: &str = "USER PROFILE (who the user is)";
pub const ENTRY_DELIMITER: &str = "\n§\n";
const BACKUP_FAILED: &str = " (BACKUP FAILED — file unchanged on disk)";
pub const PATCH_DROP_HINT: &str = "To drop text inside an entry, patch a longer span that contains it; 'remove' deletes the whole entry.";
/// Failed consolidations allowed per turn before a terminal "stop retrying" result (#42405).
pub const MAX_CONSOLIDATION_FAILURES_PER_TURN: u32 = 3;

/// Upstream `_scan_memory_content`: strict-scope threat scan of a memory write.
pub fn scan_memory_content(content: &str) -> Option<String> {
    threat::first_threat_message(content, Scope::Strict)
}

/// Header title for `target`'s prompt block.
pub fn header(target: Target) -> &'static str {
    match target {
        Target::Memory => MEMORY_HEADER,
        Target::User => USER_HEADER,
    }
}

/// `"{pct}% — {used:,}/{limit:,} chars"`.
pub fn usage_pct(current: usize, limit: usize) -> String {
    let pct = if limit > 0 {
        ((current as f64 / limit as f64) * 100.0).min(100.0) as i64
    } else {
        0
    };
    format!(
        "{pct}% — {}/{} chars",
        group_thousands(current),
        group_thousands(limit)
    )
}

/// Prompt block: `═`×46 rule, title with usage, rule, content.
pub fn render_block(target: Target, content: &str, limit: usize) -> String {
    let sep = "═".repeat(46);
    format!(
        "{sep}\n{} [{}]\n{sep}\n{content}",
        header(target),
        usage_pct(chars(content), limit)
    )
}

pub(crate) fn chars(s: &str) -> usize {
    s.chars().count()
}

fn joined_len(entries: &[String]) -> usize {
    entries.iter().map(|e| chars(e)).sum::<usize>() + 3 * entries.len().saturating_sub(1)
}

/// Stripped, non-empty entries; splits on the full delimiter so a bare `§` survives.
pub fn parse_entries(raw: &str) -> Vec<String> {
    raw.split(ENTRY_DELIMITER)
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Order-preserving dedupe (first occurrence wins).
pub fn dedupe(entries: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter(|e| seen.insert(e.clone()))
        .collect()
}

/// File name of `target`'s store.
pub fn file_name(target: Target) -> &'static str {
    match target {
        Target::Memory => "MEMORY.md",
        Target::User => "USER.md",
    }
}

const QUOTES: &str = "\"`\u{2018}\u{2019}\u{201a}\u{201b}\u{201c}\u{201d}\u{201e}\u{201f}";
const DASHES: &str = "\u{2010}\u{2011}\u{2012}\u{2013}\u{2014}\u{2015}\u{2212}";

/// Quote/dash/whitespace-folded form for tolerant `old_text` matching.
fn normalize_for_match(text: &str) -> String {
    let folded: String = text
        .replace("\\n", " ")
        .chars()
        .map(|c| {
            if QUOTES.contains(c) {
                '\''
            } else if DASHES.contains(c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Indices of entries containing `old_text`: byte-exact first, else typography-folded.
fn substring_matches(entries: &[String], old_text: &str) -> Vec<usize> {
    let exact: Vec<usize> = (0..entries.len())
        .filter(|&i| entries[i].contains(old_text))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let needle = normalize_for_match(old_text);
    if !needle.chars().any(char::is_alphanumeric) {
        return Vec::new();
    }
    (0..entries.len())
        .filter(|&i| normalize_for_match(&entries[i]).contains(&needle))
        .collect()
}

/// `(index, ambiguous)`; a whole-entry exact match wins over substring matches.
fn find_unique_match(entries: &[String], old_text: &str) -> (Option<usize>, bool) {
    let exact: Vec<usize> = (0..entries.len())
        .filter(|&i| entries[i] == old_text)
        .collect();
    let matches = if exact.is_empty() {
        substring_matches(entries, old_text)
    } else {
        exact
    };
    let distinct: HashSet<&str> = matches.iter().map(|&i| entries[i].as_str()).collect();
    if distinct.len() > 1 {
        return (None, true);
    }
    (matches.first().copied(), false)
}

static WORD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\w+").unwrap());

fn words(text: &str) -> HashSet<String> {
    WORD.find_iter(&text.to_lowercase())
        .map(|m| m.as_str().to_owned())
        .collect()
}

/// `(message, closest_entries)` of the zero-match error.
fn no_match(entries: &[String], old_text: &str, verb: &str) -> (String, Vec<String>) {
    let w = words(old_text);
    let mut scored: Vec<(f64, usize)> = if w.is_empty() {
        Vec::new()
    } else {
        entries
            .iter()
            .enumerate()
            .map(|(i, e)| (w.intersection(&words(e)).count() as f64 / w.len() as f64, i))
            .collect()
    };
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let closest: Vec<String> = scored
        .iter()
        .take(3)
        .filter(|(s, _)| *s >= 0.3)
        .map(|&(_, i)| entries[i].clone())
        .collect();
    let hint = if old_text.contains('§') {
        " old_text must come from ONE entry ('§' separates entries); use one op per entry."
    } else {
        ""
    };
    let tail = if closest.is_empty() {
        "."
    } else {
        " (closest_entries below)."
    };
    (
        format!(
            "No entry matched '{old_text}'.{hint} Retry the {verb} with old_text copied verbatim from the intended entry{tail}"
        ),
        closest,
    )
}

fn over_limit(new_total: usize, limit: usize) -> String {
    format!(
        "would put memory at {}/{} chars: free at least {} chars",
        group_thousands(new_total),
        group_thousands(limit),
        group_thousands(new_total.saturating_sub(limit))
    )
}

fn repeated_span_message(old_text: &str, count: usize) -> String {
    format!(
        "'{old_text}' appears {count} times in the matched entry, and patch edits one span. Include more surrounding text so old_text occurs once."
    )
}

/// Occurrences of `span` in `text`, overlapping ones included.
fn span_occurrences(text: &str, span: &str) -> usize {
    text.char_indices()
        .filter(|&(i, _)| text[i..].starts_with(span))
        .count()
}

/// Patched entry, or `(error, failure class)`.
pub(crate) fn patch_entry(
    entry: &str,
    old_text: &str,
    new_text: &str,
) -> Result<String, (String, &'static str)> {
    let count = span_occurrences(entry, old_text);
    if count > 1 {
        return Err((repeated_span_message(old_text, count), "ambiguous"));
    }
    let patched = entry.replacen(old_text, new_text, 1);
    if patched == entry {
        return Err((
            format!("Patch is a no-op: '{old_text}' -> '{new_text}' leaves the entry unchanged."),
            "invalid_args",
        ));
    }
    if let Some(e) = scan_memory_content(&patched) {
        return Err((e, "scan_blocked"));
    }
    Ok(patched)
}

fn stale_entry_message(entry: &str) -> String {
    format!(
        "Entry changed since it was staged, so this write was not applied: '{entry}' is no longer in memory as reviewed. Recreate the change against the current entry or reject it; the pending record has been preserved."
    )
}

/// Result of a `_mutate` closure: a dict passed through verbatim, or entries to persist.
enum Outcome {
    Dict(Map<String, Value>),
    Write(Vec<String>, String, Map<String, Value>),
}

/// One batch op's outcome.
enum OpResult {
    Err {
        msg: String,
        class: &'static str,
        closest: Vec<String>,
    },
    Ok {
        previous: Option<String>,
        patched: Option<String>,
    },
}

pub(crate) fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Bounded curated memory with file persistence; one instance per agent. The prompt snapshot is
/// frozen at [`MemoryStore::load_from_disk`]; the entry lists are live state persisted to disk.
pub struct MemoryStore {
    dir: PathBuf,
    pub memory_entries: Vec<String>,
    pub user_entries: Vec<String>,
    pub memory_char_limit: usize,
    pub user_char_limit: usize,
    pub memory_enabled: bool,
    pub user_profile_enabled: bool,
    snapshot: [String; 2],
    consolidation_failures: u32,
    /// Why the last refusal happened (upstream `FAILURE_CLASS`, metrics only plus one guard).
    pub failure_class: &'static str,
    /// Epoch seconds for drift-backup names.
    pub(crate) clock: fn() -> i64,
}

impl MemoryStore {
    /// Store over `<memories_dir>/{MEMORY,USER}.md` (nothing is read until `load_from_disk`).
    pub fn new(
        memories_dir: impl Into<PathBuf>,
        memory_char_limit: usize,
        user_char_limit: usize,
    ) -> Self {
        MemoryStore {
            dir: memories_dir.into(),
            memory_entries: Vec::new(),
            user_entries: Vec::new(),
            memory_char_limit,
            user_char_limit,
            memory_enabled: true,
            user_profile_enabled: true,
            snapshot: [String::new(), String::new()],
            consolidation_failures: 0,
            failure_class: "other",
            clock: || hermes_core::now() as i64,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, target: Target) -> PathBuf {
        self.dir.join(file_name(target))
    }

    pub fn target_enabled(&self, target: Target) -> bool {
        match target {
            Target::User => self.user_profile_enabled,
            Target::Memory => self.memory_enabled,
        }
    }

    /// Call at turn start.
    pub fn reset_consolidation_failures(&mut self) {
        self.consolidation_failures = 0;
    }

    pub fn consolidation_failures(&self) -> u32 {
        self.consolidation_failures
    }

    pub fn entries(&self, target: Target) -> &[String] {
        match target {
            Target::User => &self.user_entries,
            Target::Memory => &self.memory_entries,
        }
    }

    fn set_entries(&mut self, target: Target, entries: Vec<String>) {
        match target {
            Target::User => self.user_entries = entries,
            Target::Memory => self.memory_entries = entries,
        }
    }

    pub fn char_limit(&self, target: Target) -> usize {
        match target {
            Target::User => self.user_char_limit,
            Target::Memory => self.memory_char_limit,
        }
    }

    fn char_count(&self, target: Target) -> usize {
        joined_len(self.entries(target))
    }

    /// `"{used:,}/{limit:,}"`.
    pub fn usage(&self, target: Target) -> String {
        format!(
            "{}/{}",
            group_thousands(self.char_count(target)),
            group_thousands(self.char_limit(target))
        )
    }

    fn error(
        &mut self,
        message: impl Into<String>,
        class: &'static str,
        extra: Map<String, Value>,
    ) -> Map<String, Value> {
        self.failure_class = class;
        let mut m = Map::new();
        m.insert("success".into(), false.into());
        m.insert("error".into(), message.into().into());
        m.extend(extra);
        m
    }

    fn consolidation_failure(&mut self, response: Map<String, Value>) -> Map<String, Value> {
        self.consolidation_failures += 1;
        if self.consolidation_failures <= MAX_CONSOLIDATION_FAILURES_PER_TURN {
            return response;
        }
        self.failure_class = "retry_cap";
        obj(json!({"success": false, "done": true, "error": format!(
            "Memory consolidation failed {} times this turn. Stop retrying memory calls — leave memory unchanged for now and continue with your reply to the user. The fact can be saved in a later turn.",
            self.consolidation_failures)}))
    }

    /// Load both files and capture the frozen prompt snapshot. Threat hits are replaced by a
    /// `[BLOCKED: …]` placeholder in the snapshot only; live lists keep the raw text.
    pub fn load_from_disk(&mut self) {
        for target in [Target::Memory, Target::User] {
            let path = self.path_for(target);
            let _ = hermes_core::home::mkdir_under_process_home(&self.dir);
            let entries = dedupe(read_file(&path));
            let name = file_name(target);
            self.set_entries(target, entries);
            let (count, limit) = (self.char_count(target), self.char_limit(target));
            if count > limit {
                tracing::warn!(
                    "{name} exceeds its char limit on load: {count}/{limit} chars. Entries stay loaded; further additions are blocked until it is back under the limit."
                );
            }
            let sanitized: Vec<String> = self
                .entries(target)
                .iter()
                .map(|e| sanitize(e, name, target))
                .collect();
            self.snapshot[target as usize] = if sanitized.is_empty() {
                String::new()
            } else {
                render_block(target, &sanitized.join(ENTRY_DELIMITER), limit)
            };
        }
    }

    /// Frozen load-time snapshot block for `target` (`None` when empty).
    pub fn format_for_system_prompt(&self, target: Target) -> Option<&str> {
        let s = &self.snapshot[target as usize];
        (!s.is_empty()).then_some(s.as_str())
    }

    fn success_response(
        &mut self,
        target: Target,
        message: Option<&str>,
        extra: Map<String, Value>,
    ) -> Map<String, Value> {
        self.consolidation_failures = 0;
        let mut m = Map::new();
        m.insert("success".into(), true.into());
        m.insert("done".into(), true.into());
        m.insert("target".into(), target.as_str().into());
        m.insert(
            "usage".into(),
            usage_pct(self.char_count(target), self.char_limit(target)).into(),
        );
        m.insert("entry_count".into(), self.entries(target).len().into());
        if let Some(msg) = message.filter(|m| !m.is_empty()) {
            m.insert("message".into(), msg.into());
        }
        m.extend(extra);
        m.insert(
            "note".into(),
            "Write saved. This update is complete — do not repeat it.".into(),
        );
        m
    }

    fn failure_with_entries(&mut self, target: Target, message: String) -> Map<String, Value> {
        let extra =
            obj(json!({"current_entries": self.entries(target), "usage": self.usage(target)}));
        let e = self.error(message, "over_budget", extra);
        self.consolidation_failure(e)
    }

    fn add_overflow(&mut self, target: Target, content: &str, limit: usize) -> Map<String, Value> {
        let current = self.char_count(target);
        let mut with = self.entries(target).to_vec();
        with.push(content.to_owned());
        let over_s = group_thousands(joined_len(&with).saturating_sub(limit));
        self.failure_with_entries(target, format!(
            "Memory at {}/{} chars; adding this entry ({} chars) would exceed the limit by {over_s} chars. Retry as ONE 'operations' batch that removes or shortens (patch) stale entries from current_entries below to free at least {over_s} chars AND adds this entry — the limit is checked only on the batch result.",
            group_thousands(current), group_thousands(limit), chars(content)))
    }

    fn batch_failure(
        &mut self,
        target: Target,
        message: String,
        class: &'static str,
        closest: Vec<String>,
    ) -> Map<String, Value> {
        let mut extra = Map::new();
        extra.insert("usage".into(), self.usage(target).into());
        if !closest.is_empty() {
            extra.insert("closest_entries".into(), closest.into());
        }
        let e = self.error(
            format!("{message} No operations were applied (batch is all-or-nothing)."),
            class,
            extra,
        );
        self.consolidation_failure(e)
    }

    fn read_failed_error(&mut self, path: &Path) -> Map<String, Value> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.error(format!(
            "Refusing to write {name}: the file exists on disk but could not be read right now (temporarily locked by another program, a permission change, invalid/corrupt text encoding, or a filesystem error). Treating an unreadable file as empty and saving would wipe existing memory, so the write is refused. Nothing was changed — retry in a moment."
        ), "read_failed", Map::new())
    }

    fn drift_error(&mut self, target: Target, bak_path: String) -> Map<String, Value> {
        let name = file_name(target);
        let extra = obj(json!({"drift_backup": bak_path, "remediation": format!(
            "Open the .bak file, integrate the missing entries into the memory tool with one add op per entry via memory(target='{}', operations=[{{action: 'add', content: ...}}]), then remove or rewrite the original file to a clean state.",
            target.as_str())}));
        self.error(format!(
            "Refusing to write {name}: it holds an entry larger than the whole store's char limit, i.e. free-form text written without § delimiters (the patch tool, a shell append, a manual edit). Rewriting it would lose that text. A snapshot was saved to {bak_path}. Resolve the drift first — either rewrite the file as a clean §-delimited list of entries, or move the extra content out — then retry. This guard exists to prevent silent data loss (issue #26045)."
        ), "drift", extra)
    }

    /// `.bak.<ts>[.<n>]` snapshot of `raw`, created exclusively.
    fn drift_backup(&self, target: Target, raw: &str) -> String {
        let stem = format!(".bak.{}", (self.clock)());
        let path = self.path_for(target);
        let mut n = 0;
        loop {
            let suffix = if n == 0 {
                stem.clone()
            } else {
                format!("{stem}.{n}")
            };
            let bak = fsutil::with_suffix(&path, &suffix);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&bak)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    return match f.write_all(raw.as_bytes()) {
                        Ok(()) => bak.display().to_string(),
                        Err(_) => format!("{}{BACKUP_FAILED}", bak.display()),
                    };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(_) => return format!("{}{BACKUP_FAILED}", bak.display()),
            }
        }
    }

    fn has_oversized_entry(&self, target: Target, raw: &str) -> bool {
        parse_entries(raw)
            .iter()
            .map(|e| chars(e))
            .max()
            .unwrap_or(0)
            > self.char_limit(target)
    }

    /// Lock, re-read from disk, run `mutate`, then persist and return the success response.
    fn mutate(
        &mut self,
        target: Target,
        skip_drift: bool,
        mutate: impl FnOnce(&mut Self, Vec<String>, usize) -> Outcome,
    ) -> Map<String, Value> {
        let path = self.path_for(target);
        let _lock = match FileLock::acquire(&path) {
            Ok(l) => l,
            Err(e) => {
                return self.error(
                    format!("Failed to lock memory file {}: {e}", path.display()),
                    "other",
                    Map::new(),
                );
            }
        };
        let raw = match fsutil::read_utf8_sig(&path) {
            Ok(r) => r.unwrap_or_default(),
            Err(_) => return self.read_failed_error(&path),
        };
        let oversized = !skip_drift && self.has_oversized_entry(target, &raw);
        let before = dedupe(parse_entries(&raw));
        self.set_entries(target, before.clone());
        self.failure_class = "other";
        let limit = self.char_limit(target);
        match mutate(self, before.clone(), limit) {
            Outcome::Dict(d) => {
                if oversized
                    && d.get("success") == Some(&Value::Bool(false))
                    && self.failure_class == "over_budget"
                {
                    let bak = self.drift_backup(target, &raw);
                    return self.drift_error(target, bak);
                }
                d
            }
            Outcome::Write(new, message, mut extra) => {
                if oversized {
                    let before_set: HashSet<&String> = before.iter().collect();
                    if !new.iter().all(|e| before_set.contains(e)) {
                        let bak = self.drift_backup(target, &raw);
                        return self.drift_error(target, bak);
                    }
                    if before.iter().any(|e| chars(e) > limit && !new.contains(e)) {
                        let bak = self.drift_backup(target, &raw);
                        if bak.ends_with(BACKUP_FAILED) {
                            return self.drift_error(target, bak);
                        }
                        extra.insert("drift_backup".into(), bak.into());
                    }
                }
                if let Err(e) = atomic_write(
                    &path,
                    new.join(ENTRY_DELIMITER).as_bytes(),
                    Mode::OverwriteAs(0o600),
                ) {
                    return self.error(
                        format!("Failed to write memory file {}: {e}", path.display()),
                        "other",
                        Map::new(),
                    );
                }
                self.set_entries(target, new);
                self.success_response(target, Some(&message), extra)
            }
        }
    }

    /// Append a new entry.
    pub fn add(&mut self, target: Target, content: &str) -> Map<String, Value> {
        let content = content.trim().to_owned();
        if content.is_empty() {
            return self.error("Content cannot be empty.", "missing_content", Map::new());
        }
        if let Some(e) = scan_memory_content(&content) {
            return self.error(e, "scan_blocked", Map::new());
        }
        // Append-only: skips the drift guard, still refuses a failed read.
        self.mutate(target, true, move |s, mut entries, limit| {
            if entries.contains(&content) {
                return Outcome::Dict(s.success_response(
                    target,
                    Some("Entry already exists (no duplicate added)."),
                    Map::new(),
                ));
            }
            entries.push(content);
            if joined_len(&entries) > limit {
                let content = entries.pop().unwrap_or_default();
                return Outcome::Dict(s.add_overflow(target, &content, limit));
            }
            Outcome::Write(entries, "Entry added.".into(), Map::new())
        })
    }

    /// Replace the WHOLE entry `old_text` selects with `new_content` (staged-write replay only).
    pub fn replace(
        &mut self,
        target: Target,
        old_text: &str,
        new_content: &str,
        matched: Option<&str>,
    ) -> Map<String, Value> {
        let new_content = new_content.trim();
        if old_text.trim().is_empty() {
            return self.error("old_text cannot be empty.", "missing_old_text", Map::new());
        }
        if new_content.is_empty() {
            return self.error(
                "new_content cannot be empty. Use 'remove' to delete entries.",
                "missing_content",
                Map::new(),
            );
        }
        if let Some(e) = scan_memory_content(new_content) {
            return self.error(e, "scan_blocked", Map::new());
        }
        self.edit(target, old_text.trim(), Some(new_content), matched)
    }

    /// Replace one span inside the entry `old_text` selects; the rest is kept verbatim.
    pub fn patch(
        &mut self,
        target: Target,
        old_text: &str,
        new_text: Option<&str>,
        matched: Option<&str>,
    ) -> Map<String, Value> {
        if old_text.trim().is_empty() {
            return self.error("old_text cannot be empty.", "missing_old_text", Map::new());
        }
        let Some(new_text) = new_text.filter(|t| !t.trim().is_empty()) else {
            return self.error(
                format!("new_text cannot be empty. {PATCH_DROP_HINT}"),
                "missing_content",
                Map::new(),
            );
        };
        let (old_text, new_text) = (old_text.to_owned(), new_text.to_owned());
        let matched = matched.map(str::to_owned);
        self.mutate(target, false, move |s, entries, limit| {
            let idx = match s.locate(&entries, &old_text, "patch", matched.as_deref()) {
                Ok(i) => i,
                Err(d) => return Outcome::Dict(d),
            };
            let before = entries[idx].clone();
            let after = match patch_entry(&before, &old_text, &new_text) {
                Ok(a) => a,
                Err((msg, class)) => return Outcome::Dict(s.error(msg, class, Map::new())),
            };
            let mut patched = entries;
            patched[idx] = after.clone();
            let new_total = joined_len(&patched);
            if new_total > limit {
                return Outcome::Dict(s.failure_with_entries(target, format!(
                    "Patch would put memory at {}/{} chars. Shorten the new text, or 'remove' other stale or less important entries to make room (see current_entries below), then retry — all in this turn.",
                    group_thousands(new_total), group_thousands(limit))));
            }
            Outcome::Write(patched, "Entry patched.".into(), obj(json!({"patched_entry_before": before, "patched_entry_after": after})))
        })
    }

    /// Remove the entry containing `old_text`.
    pub fn remove(
        &mut self,
        target: Target,
        old_text: &str,
        matched: Option<&str>,
    ) -> Map<String, Value> {
        if old_text.trim().is_empty() {
            return self.error("old_text cannot be empty.", "missing_old_text", Map::new());
        }
        self.edit(target, old_text.trim(), None, matched)
    }

    fn locate(
        &mut self,
        entries: &[String],
        old_text: &str,
        verb: &str,
        matched: Option<&str>,
    ) -> Result<usize, Map<String, Value>> {
        if let Some(m) = matched {
            return entries
                .iter()
                .position(|e| e == m)
                .ok_or_else(|| self.error(stale_entry_message(m), "stale_entry", Map::new()));
        }
        let (idx, ambiguous) = find_unique_match(entries, old_text);
        if ambiguous {
            let matches: Vec<String> = substring_matches(entries, old_text)
                .into_iter()
                .map(|i| {
                    let e = &entries[i];
                    if chars(e) > 80 {
                        format!("{}...", e.chars().take(80).collect::<String>())
                    } else {
                        e.clone()
                    }
                })
                .collect();
            return Err(self.error(
                format!("Multiple entries matched '{old_text}'. Be more specific."),
                "ambiguous",
                obj(json!({"matches": matches})),
            ));
        }
        match idx {
            Some(i) => Ok(i),
            None => {
                let (msg, closest) = no_match(entries, old_text, verb);
                let mut extra = Map::new();
                if !closest.is_empty() {
                    extra.insert("closest_entries".into(), closest.into());
                }
                extra.insert("current_entries".into(), entries.into());
                let e = self.error(msg, "no_match", extra);
                Err(self.consolidation_failure(e))
            }
        }
    }

    /// `{"success": true, "matched_entry": …}` for the entry `old_text` selects now.
    pub fn resolve_entry(
        &mut self,
        target: Target,
        old_text: &str,
        verb: &str,
    ) -> Map<String, Value> {
        let (old_text, verb) = (old_text.trim().to_owned(), verb.to_owned());
        self.mutate(target, true, move |s, entries, _| {
            match s.locate(&entries, &old_text, &verb, None) {
                Ok(i) => Outcome::Dict(obj(json!({"success": true, "matched_entry": entries[i]}))),
                Err(d) => Outcome::Dict(d),
            }
        })
    }

    fn edit(
        &mut self,
        target: Target,
        old_text: &str,
        new_content: Option<&str>,
        matched: Option<&str>,
    ) -> Map<String, Value> {
        let (old_text, new_content, matched) = (
            old_text.to_owned(),
            new_content.map(str::to_owned),
            matched.map(str::to_owned),
        );
        self.mutate(target, false, move |s, entries, limit| {
            let verb = if new_content.is_some() { "replace" } else { "remove" };
            let idx = match s.locate(&entries, &old_text, verb, matched.as_deref()) {
                Ok(i) => i,
                Err(d) => return Outcome::Dict(d),
            };
            let mut replaced = entries;
            let previous = replaced[idx].clone();
            let Some(content) = new_content else {
                replaced.remove(idx);
                return Outcome::Write(replaced, "Entry removed.".into(), obj(json!({"removed_entry": previous})));
            };
            replaced[idx] = content;
            let new_total = joined_len(&replaced);
            if new_total > limit {
                return Outcome::Dict(s.failure_with_entries(target, format!(
                    "Replacement {}. Shorten the new content, or retry as ONE 'operations' batch with this replace plus removes/shortenings of other stale entries (see current_entries below) — the limit is checked only on the batch result.",
                    over_limit(new_total, limit))));
            }
            Outcome::Write(replaced, "Entry replaced.".into(), obj(json!({"replaced_entry": previous})))
        })
    }

    fn apply_batch_op(
        working: &mut Vec<String>,
        act: &str,
        content: &str,
        old_text: &str,
        pos: &str,
        matched: Option<&str>,
    ) -> OpResult {
        let err = |msg: String, class: &'static str| OpResult::Err {
            msg,
            class,
            closest: Vec::new(),
        };
        if act == "add" {
            if content.is_empty() {
                return err(format!("{pos}: content is required."), "missing_content");
            }
            if !working.iter().any(|e| e == content) {
                working.push(content.to_owned());
            }
            return OpResult::Ok {
                previous: None,
                patched: None,
            };
        }
        if !matches!(act, "replace" | "remove" | "patch") {
            return err(
                format!("{pos}: unknown action. Use add, patch, or remove."),
                "invalid_args",
            );
        }
        if old_text.trim().is_empty() {
            return err(format!("{pos}: old_text is required."), "missing_old_text");
        }
        if act == "replace" && content.is_empty() {
            return err(
                format!(
                    "{pos}: content is required — set this operation object's own 'content' to the COMPLETE new entry (or use action='remove' to delete)."
                ),
                "missing_content",
            );
        }
        if act == "patch" && content.trim().is_empty() {
            return err(
                format!(
                    "{pos}: content is required — set this operation object's own 'content' to the new text for the old_text span. {PATCH_DROP_HINT}"
                ),
                "missing_content",
            );
        }
        let idx = if let Some(m) = matched {
            match working.iter().position(|e| e == m) {
                Some(i) => i,
                None => return err(format!("{pos}: {}", stale_entry_message(m)), "stale_entry"),
            }
        } else {
            match find_unique_match(working, old_text) {
                (_, true) => {
                    return err(
                        format!(
                            "{pos}: '{old_text}' matched multiple distinct entries -- be more specific."
                        ),
                        "ambiguous",
                    );
                }
                (None, _) => {
                    let (msg, closest) = no_match(working, old_text, act);
                    return OpResult::Err {
                        msg: format!("{pos}: {msg}"),
                        class: "no_match",
                        closest,
                    };
                }
                (Some(i), _) => i,
            }
        };
        let previous = working[idx].clone();
        match act {
            "replace" => working[idx] = content.to_owned(),
            "remove" => {
                working.remove(idx);
            }
            _ => match patch_entry(&previous, old_text, content) {
                Ok(p) => {
                    working[idx] = p.clone();
                    return OpResult::Ok {
                        previous: Some(previous),
                        patched: Some(p),
                    };
                }
                Err((msg, class)) => return err(format!("{pos}: {msg}"), class),
            },
        }
        OpResult::Ok {
            previous: Some(previous),
            patched: None,
        }
    }

    /// Apply add/patch/remove(/replace) ops atomically against the FINAL budget.
    pub fn apply_batch(&mut self, target: Target, operations: &[Value]) -> Map<String, Value> {
        self.batch(target, operations, true)
    }

    /// Dry-run `apply_batch` under the lock: `{"success": true, "matched_entries": [...]}`.
    pub fn resolve_batch_entries(
        &mut self,
        target: Target,
        operations: &[Value],
    ) -> Map<String, Value> {
        self.batch(target, operations, false)
    }

    fn batch(&mut self, target: Target, operations: &[Value], commit: bool) -> Map<String, Value> {
        let ops_value = Value::Array(operations.to_vec());
        if let Some(e) =
            crate::tool::target_error(self, Some(&Value::from(target.as_str())), Some(&ops_value))
        {
            return e;
        }
        if operations.is_empty() {
            return self.error("operations list is empty.", "invalid_args", Map::new());
        }
        let empty = Map::new();
        let ops: Vec<&Map<String, Value>> = operations
            .iter()
            .map(|op| op.as_object().unwrap_or(&empty))
            .collect();
        for (i, op) in ops.iter().enumerate() {
            let act = op.get("action").and_then(Value::as_str);
            if let (Some("add" | "replace"), Some(Value::String(c))) = (act, op.get("content"))
                && !c.is_empty()
                && let Some(e) = scan_memory_content(c)
            {
                return self.error(
                    format!("Operation {}: {e}", i + 1),
                    "scan_blocked",
                    Map::new(),
                );
            }
        }
        let owned: Vec<Map<String, Value>> = ops.iter().map(|m| (*m).clone()).collect();
        let total_ops = operations.len();
        self.mutate(target, !commit, move |s, entries, limit| {
            let mut working = entries.clone();
            let mut matched: Vec<Option<String>> = Vec::new();
            let mut produced = Map::new();
            for (i, op) in owned.iter().enumerate() {
                let act = match op.get("action") {
                    v if !v.is_some_and(hermes_core::config::truthy) => String::new(),
                    Some(v) => hermes_core::pyjson::py_str(v),
                    None => String::new(),
                };
                let text = |v: Option<&Value>| match v {
                    Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                };
                let mut content = text(op.get("content")).or_else(|| text(op.get("new_text"))).unwrap_or_default();
                let mut old_text = text(op.get("old_text")).unwrap_or_default();
                if act != "patch" {
                    content = content.trim().to_owned();
                    old_text = old_text.trim().to_owned();
                }
                let pos = format!("Operation {} ({})", i + 1, if act.is_empty() { "unknown" } else { &act });
                let pinned = op.get("matched_entry").and_then(Value::as_str);
                match Self::apply_batch_op(&mut working, &act, &content, &old_text, &pos, pinned) {
                    OpResult::Err { msg, class, closest } => return Outcome::Dict(s.batch_failure(target, msg, class, closest)),
                    OpResult::Ok { previous, patched } => {
                        matched.push(previous);
                        if let Some(p) = patched {
                            produced.insert((i + 1).to_string(), p.into());
                        }
                    }
                }
            }
            let action_is = |op: &Map<String, Value>, a: &str| op.get("action").and_then(Value::as_str) == Some(a);
            if !entries.is_empty() && working.is_empty() && !(owned.len() == 1 && action_is(&owned[0], "remove")) {
                let label = file_name(target);
                return Outcome::Dict(s.batch_failure(target, format!(
                    "Refusing to empty {label}: this batch would remove every entry from a previously non-empty store. Keep at least one entry — merge overlapping entries into a shorter one instead of removing the last one. To delete the final entry deliberately, remove it alone in a one-item batch."),
                    "would_empty", Vec::new()));
            }
            let new_total = joined_len(&working);
            let grows = !(owned.iter().all(|op| action_is(op, "remove")) || (owned.len() == 1 && working == entries));
            if grows && new_total > limit {
                if owned.len() == 1 && action_is(&owned[0], "add") {
                    let text = |k: &str| owned[0].get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
                    let c = text("content").or_else(|| text("new_text")).unwrap_or("").trim().to_owned();
                    return Outcome::Dict(s.add_overflow(target, &c, limit));
                }
                return Outcome::Dict(s.batch_failure(target, format!(
                    "Applying all {total_ops} operations {} more. Add removes or shortening patches of other stale entries to the same batch, then retry.",
                    over_limit(new_total, limit)), "over_budget", Vec::new()));
            }
            if !commit {
                return Outcome::Dict(obj(json!({"success": true, "matched_entries": matched})));
            }
            let (mut replaced, mut removed, mut patched) = (Map::new(), Map::new(), Map::new());
            for (i, (op, previous)) in owned.iter().zip(&matched).enumerate() {
                let Some(prev) = previous else { continue };
                let map = match op.get("action").and_then(Value::as_str) {
                    Some("replace") => &mut replaced,
                    Some("patch") => &mut patched,
                    Some("remove") => &mut removed,
                    _ => continue,
                };
                map.insert((i + 1).to_string(), prev.clone().into());
            }
            let mut extra = Map::new();
            if !replaced.is_empty() {
                extra.insert("replaced_entries".into(), replaced.into());
            }
            if !patched.is_empty() {
                extra.insert("patched_entries".into(), patched.into());
                extra.insert("patched_entries_after".into(), produced.into());
            }
            if !removed.is_empty() {
                extra.insert("removed_entries".into(), removed.into());
            }
            Outcome::Write(working, format!("Applied {total_ops} operation(s)."), extra)
        })
    }
}

/// Snapshot form of one entry: threat hits become a `[BLOCKED: …]` placeholder.
fn sanitize(entry: &str, file: &str, target: Target) -> String {
    if entry.is_empty() || entry.starts_with("[BLOCKED:") {
        return entry.to_owned();
    }
    let findings = threat::scan_for_threats(entry, Scope::Strict);
    if findings.is_empty() {
        return entry.to_owned();
    }
    tracing::warn!(
        "Memory entry from {file} blocked at load time: {}",
        findings.join(", ")
    );
    format!(
        "[BLOCKED: {file} entry contained threat pattern(s): {}. Removed from system prompt; use memory(action=remove, target='{}') to delete the original.]",
        findings.join(", "),
        target.as_str()
    )
}

/// Entries of a memory file (`[]` on any error); read-only callers only.
pub fn read_file(path: &Path) -> Vec<String> {
    fsutil::read_utf8_sig(path)
        .ok()
        .flatten()
        .map(|raw| parse_entries(&raw))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
