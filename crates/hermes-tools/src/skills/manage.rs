//! `skill_manage` (`tools/skill_manager_tool.py` + `_batch`, `_guards`, `_scan`) and the skill
//! write-approval helpers (`approval/write_approval.py::skill_gist`, `skill_pending_diff`).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use super::usage::{self, SkillLock, skill_file_lock};
use super::util::*;
use super::{guard, ledger, linter};
use crate::pyjson;

pub const MAX_NAME_LENGTH: usize = 64;
pub const MAX_DESCRIPTION_LENGTH: usize = 1024;
pub const MAX_SKILL_CONTENT_CHARS: usize = 100_000;
pub const MAX_SKILL_FILE_BYTES: usize = 1_048_576;
const ALLOWED_SUBDIRS: &[&str] = &["assets", "references", "scripts", "templates"];
const NAME_RULE: &str = "Use lowercase letters, numbers, hyphens, dots, and underscores.";
const BATCH_OP_ACTIONS: &[&str] = &["create", "patch", "remove_file", "write_file"];
const BATCH_MAX_OPS: usize = 20;
const PATCH_NEEDS_OLD_STRING: &str = "old_string is required for 'patch' and must be the EXACT text currently in the file. Read the target file first (read_file on the skill's SKILL.md, or the file named by file_path) and copy the snippet verbatim, then retry 'patch'. Do NOT fall back to action='write_file' — that rewrites the entire file and destroys unrelated content.";
const PATCH_NEEDS_NEW_STRING: &str =
    "new_string is required for 'patch'. Use an empty string to delete matched text.";
const PATCH_EITHER_OR: &str = "Pass EITHER content (full SKILL.md rewrite) OR old_string/new_string (targeted replacement), not both.";

type Res = Map<String, Value>;

fn refusal(msg: &str) -> Res {
    let mut m = Map::new();
    m.insert("success".into(), Value::Bool(false));
    m.insert("error".into(), Value::String(msg.to_owned()));
    m
}

fn refusal_with(msg: &str, k: &str, v: Value) -> Res {
    let mut m = refusal(msg);
    m.insert(k.into(), v);
    m
}

fn tool_err(msg: &str) -> String {
    let mut m = Map::new();
    m.insert("success".into(), Value::Bool(false));
    crate::registry::tool_error_with(msg, m)
}

fn dumps(m: &Res) -> String {
    pyjson::to_string(&Value::Object(m.clone()))
}

/// One flat-shape call (`skill_manage(action, name, ...)`).
#[derive(Clone, Debug, Default)]
pub struct Op {
    pub action: String,
    pub name: String,
    pub content: Option<String>,
    pub category: Option<String>,
    pub file_path: Option<String>,
    pub file_content: Option<String>,
    pub old_string: Option<String>,
    pub new_string: Option<String>,
    pub replace_all: bool,
    pub absorbed_into: Option<String>,
    /// `category` was given but is not a string (`_validate_category` refuses it).
    pub category_not_str: bool,
}

fn opt_str(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(py_str(other)),
    }
}

impl Op {
    pub fn from_value(v: &Value) -> Op {
        Op {
            action: opt_str(v, "action").unwrap_or_default(),
            name: opt_str(v, "name").unwrap_or_default(),
            content: opt_str(v, "content"),
            category: opt_str(v, "category"),
            file_path: opt_str(v, "file_path"),
            file_content: opt_str(v, "file_content"),
            old_string: opt_str(v, "old_string"),
            new_string: opt_str(v, "new_string"),
            replace_all: truthy(v.get("replace_all")),
            absorbed_into: opt_str(v, "absorbed_into"),
            category_not_str: v
                .get("category")
                .is_some_and(|c| !c.is_null() && !c.is_string()),
        }
    }

    fn get(&self, k: &str) -> Option<&str> {
        match k {
            "content" => self.content.as_deref(),
            "file_path" => self.file_path.as_deref(),
            "file_content" => self.file_content.as_deref(),
            "old_string" => self.old_string.as_deref(),
            "new_string" => self.new_string.as_deref(),
            _ => None,
        }
    }
}

fn nonempty(s: Option<&str>) -> bool {
    s.is_some_and(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------------------------
// Validation

fn check_identifier(v: &str, label: &str, invalid: String) -> Option<String> {
    if char_len(v) > MAX_NAME_LENGTH {
        return Some(format!("{label} exceeds {MAX_NAME_LENGTH} characters."));
    }
    let ok = v
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    (!ok).then_some(invalid)
}

pub fn validate_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Skill name is required.".into());
    }
    check_identifier(
        name,
        "Skill name",
        format!("Invalid skill name '{name}'. {NAME_RULE} Must start with a letter or digit."),
    )
}

pub fn validate_category(c: Option<&str>, not_str: bool) -> Option<String> {
    if not_str {
        return Some("Category must be a string.".into());
    }
    let c = c?.trim();
    if c.is_empty() {
        return None;
    }
    let invalid =
        format!("Invalid category '{c}'. {NAME_RULE} Categories must be a single directory name.");
    if c.contains('/') || c.contains('\\') {
        return Some(invalid);
    }
    check_identifier(c, "Category", invalid)
}

static FM_END: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\n---\s*\n").unwrap());

pub fn validate_frontmatter(content: &str) -> Option<String> {
    if content.trim().is_empty() {
        return Some("Content cannot be empty.".into());
    }
    let content = content.trim_start_matches('\u{feff}');
    if !content.starts_with("---") {
        return Some(
            "SKILL.md must start with YAML frontmatter (---). See existing skills for format."
                .into(),
        );
    }
    let Some(m) = FM_END.find(&content[3..]) else {
        return Some(
            "SKILL.md frontmatter is not closed. Ensure you have a closing '---' line.".into(),
        );
    };
    let parsed = match hermes_core::yaml11::parse(&content[3..m.start() + 3]) {
        Ok(v) => v,
        Err(e) => return Some(format!("YAML frontmatter parse error: {e}")),
    };
    let Value::Object(p) = parsed else {
        return Some("Frontmatter must be a YAML mapping (key: value pairs).".into());
    };
    for f in ["name", "description"] {
        if !p.contains_key(f) {
            return Some(format!("Frontmatter must include '{f}' field."));
        }
    }
    if char_len(&py_str(&p["description"])) > MAX_DESCRIPTION_LENGTH {
        return Some(format!(
            "Description exceeds {MAX_DESCRIPTION_LENGTH} characters."
        ));
    }
    if content[m.end() + 3..].trim().is_empty() {
        return Some(
            "SKILL.md must have content after the frontmatter (instructions, procedures, etc.)."
                .into(),
        );
    }
    None
}

fn description_of(content: &str) -> Option<String> {
    let (fm, _) = parse_frontmatter(content);
    fm.get("description").map(|d| {
        py_str(d)
            .trim()
            .trim_matches(|c| c == '\'' || c == '"')
            .to_owned()
    })
}

fn description_budget_error(env: &Env, content: &str, before: Option<&str>) -> Option<String> {
    let desc = description_of(content).unwrap_or_default();
    let limit = get_skill_desc_limit(env);
    if char_len(&desc) <= limit || before.is_some_and(|b| Some(&desc) == description_of(b).as_ref())
    {
        return None;
    }
    Some(format!(
        "Description is {} chars; a skill description must fit the {limit}-char skill index (one sentence, trigger first, ends with a period, without repeating the category name). The index clips anything longer. Move detail into the skill body.",
        char_len(&desc)
    ))
}

fn validate_content_size(content: &str, label: &str) -> Option<String> {
    let n = char_len(content);
    (n > MAX_SKILL_CONTENT_CHARS).then(|| format!(
        "{label} content is {} characters (limit: {}). Consider splitting into a smaller SKILL.md with supporting files in references/ or templates/.",
        thousands(n),
        thousands(MAX_SKILL_CONTENT_CHARS)
    ))
}

fn description_preview(content: &str) -> String {
    let Some(m) = FM_END.find(content.get(3..).unwrap_or("")) else {
        return String::new();
    };
    match hermes_core::yaml11::parse(&content[3..m.start() + 3]) {
        Ok(Value::Object(o)) => {
            char_prefix(&o.get("description").map(py_str).unwrap_or_default(), 120).to_owned()
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Lookup

fn read_frontmatter_name(skill_md: &Path) -> Option<String> {
    let text = read_skill_text(skill_md).ok()?;
    let (fm, _) = parse_frontmatter(char_prefix(&text, 4000));
    fm.get("name")
        .and_then(Value::as_str)
        .map(|n| char_prefix(n, MAX_NAME_LENGTH).to_owned())
}

fn iter_skill_dirs(root: &Path) -> Vec<PathBuf> {
    iter_skill_index_files(root, "SKILL.md")
        .into_iter()
        .filter(|p| !is_excluded_skill_path(p))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect()
}

/// `_find_skill`: dir name, categorized relative path, then a unique frontmatter name.
pub fn find_skill(env: &Env, name: &str) -> Option<PathBuf> {
    let local_root =
        (name.contains('/') || name.contains('\\')).then(|| resolve(&env.skills_dir()));
    let mut display: Vec<PathBuf> = Vec::new();
    let mut seen = HashSet::new();
    for dir in get_all_skills_dirs(env) {
        if !dir.exists() {
            continue;
        }
        let is_local = local_root.as_ref().is_some_and(|l| resolve(&dir) == *l);
        for sd in iter_skill_dirs(&dir) {
            if sd.file_name().is_some_and(|n| n.to_string_lossy() == name) {
                return Some(sd);
            }
            if let Some(l) = &local_root {
                let rel_local = is_local && sd.strip_prefix(&dir).map(posix).as_deref() == Ok(name);
                let r = resolve(&sd);
                let rel_res = r.strip_prefix(l).map(posix).as_deref() == Ok(name);
                if rel_local || rel_res {
                    return Some(sd);
                }
            }
            if read_frontmatter_name(&sd.join("SKILL.md")).as_deref() == Some(name)
                && seen.insert(resolve(&sd.join("SKILL.md")))
            {
                display.push(sd);
            }
        }
    }
    if display.len() == 1 {
        return display.pop();
    }
    if !display.is_empty() {
        let n = display.len();
        tracing::warn!(
            "Skill display name '{name}' is ambiguous ({n} skills claim it) — refusing to guess"
        );
    }
    None
}

fn active_profile_name(env: &Env) -> String {
    let root = resolve(&default_hermes_root().join("profiles"));
    match resolve(&env.home).strip_prefix(&root) {
        Ok(rel) => rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_else(|| "default".into()),
        Err(_) => "default".into(),
    }
}

fn find_in_other_profiles(env: &Env, name: &str) -> Vec<(String, PathBuf)> {
    let root = default_hermes_root();
    let active = resolve(&env.skills_dir());
    let mut cands: Vec<(String, PathBuf)> = Vec::new();
    if resolve(&root.join("skills")) != active {
        cands.push(("default".into(), root.join("skills")));
    }
    let mut profs: Vec<PathBuf> = fs::read_dir(root.join("profiles"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    profs.sort();
    for p in profs {
        if resolve(&p.join("skills")) != active {
            cands.push((
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                p.join("skills"),
            ));
        }
    }
    cands
        .into_iter()
        .filter(|(_, d)| d.is_dir())
        .filter_map(|(prof, d)| {
            iter_skill_dirs(&d)
                .into_iter()
                .find(|s| s.file_name().is_some_and(|n| n.to_string_lossy() == name))
                .map(|h| (prof, h))
        })
        .collect()
}

fn skill_not_found_error(env: &Env, name: &str, suffix: &str) -> String {
    let mut base = format!(
        "Skill '{name}' not found in active profile '{}'.",
        active_profile_name(env)
    );
    let others = find_in_other_profiles(env, name);
    match others.as_slice() {
        [(p, path)] => base.push_str(&format!(
            " A skill by that name exists in profile '{p}' ({}). To edit it, switch profiles (`hermes -p {p}`) or edit the file directly (file tools / terminal).",
            path.display()
        )),
        [] => base.push_str(" Use skills_list() to see available skills."),
        many => base.push_str(&format!(
            " Skills by that name exist in other profiles: {}. Switch profiles (`hermes -p <name>`) to edit there, or edit the files directly (file tools / terminal).",
            many.iter().map(|(p, _)| format!("'{p}'")).collect::<Vec<_>>().join(", ")
        )),
    }
    base + suffix
}

fn validate_file_path(fp: &str) -> Option<String> {
    if fp.is_empty() {
        return Some("file_path is required.".into());
    }
    if has_traversal_component(fp) {
        return Some("Path traversal ('..') is not allowed.".into());
    }
    let parts: Vec<&str> = Path::new(fp)
        .iter()
        .map(|c| c.to_str().unwrap_or(""))
        .collect();
    if parts.last() == Some(&"SKILL.md") && (parts.len() == 1 || parts.len() == 2) {
        return None;
    }
    if parts.is_empty() || !ALLOWED_SUBDIRS.contains(&parts[0]) {
        return Some(format!(
            "File must be under one of: {}. Got: '{fp}'",
            ALLOWED_SUBDIRS.join(", ")
        ));
    }
    if parts.len() < 2 {
        return Some(format!(
            "Provide a file path, not just a directory. Example: '{}/myfile.md'",
            parts[0]
        ));
    }
    None
}

fn resolve_supporting_file(skill_dir: &Path, fp: &str) -> Result<PathBuf, Res> {
    let target = skill_dir.join(fp);
    match validate_file_path(fp).or_else(|| validate_within_dir(&target, skill_dir)) {
        Some(e) => Err(refusal(&e)),
        None => Ok(target),
    }
}

// ---------------------------------------------------------------------------------------------
// Guards (background review)

type Marks = HashMap<String, HashSet<PathBuf>>;
static READ_MARKS: LazyLock<Mutex<Marks>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// `mark_background_review_skill_read`: the review fork may only patch what it loaded.
pub fn mark_background_review_read(env: &Env, path: &Path) {
    if env.background_review {
        READ_MARKS
            .lock()
            .unwrap()
            .entry(env.task_id.clone())
            .or_default()
            .insert(resolve(path));
    }
}

/// `_reset_background_review_read_marks`: a fresh read set for a new review run.
pub fn reset_background_review_read_marks(task_id: &str) {
    READ_MARKS.lock().unwrap().remove(task_id);
}

fn read_before_write_guard(
    env: &Env,
    name: &str,
    target: &Path,
    action: &str,
    label: &str,
) -> Option<Res> {
    if !env.background_review
        || READ_MARKS
            .lock()
            .unwrap()
            .get(&env.task_id)
            .is_some_and(|s| s.contains(&resolve(target)))
    {
        return None;
    }
    Some(refusal_with(
        &format!(
            "Refusing background curator {action} for skill '{name}': the current {label} content has not been loaded in this review turn. Call skill_view(name) for SKILL.md, or skill_view(name, file_path=...) for a supporting file, then retry the write using the content just returned."
        ),
        "_read_before_write_required",
        Value::Bool(true),
    ))
}

fn delete_guard(env: &Env, name: &str, skill_dir: &Path) -> Option<Res> {
    if !env.background_review {
        return None;
    }
    let refuse = "Refusing background curator delete for";
    if usage::is_pinned(env, name) == Some(true) {
        return Some(refusal(&format!(
            "{refuse} pinned skill '{name}': pinned skills are off-limits to autonomous maintenance. Ask the user to run `hermes curator unpin {name}` if they want it changed."
        )));
    }
    if is_external_skill_path(env, skill_dir) {
        return Some(refusal(&format!(
            "{refuse} skill '{name}': the skill lives in skills.external_dirs, which are externally owned and read-only to autonomous curation."
        )));
    }
    if usage::is_hub_installed(env, name) {
        return Some(refusal(&format!("{refuse} hub-installed skill '{name}'.")));
    }
    if usage::is_bundled(env, name) {
        return Some(refusal(&format!("{refuse} bundled skill '{name}'.")));
    }
    let data = usage::load_usage(env);
    let rec = data.get(name);
    if !usage::is_curator_managed_record(rec) {
        let detail = match rec {
            Some(r) => format!(
                "created_by={}",
                hermes_core::yaml11::py_repr(r.get("created_by").unwrap_or(&Value::Null))
            ),
            None => "no usage record".into(),
        };
        return Some(refusal(&format!(
            "{refuse} skill '{name}': the skill is not curator-managed ({detail}). Only curator-managed skills may be archived autonomously. Run `hermes curator adopt {name}` to opt it in."
        )));
    }
    None
}

fn locked_guard(env: &Env, name: &str, action: &str) -> Option<Res> {
    if action == "create" || name.is_empty() {
        return None;
    }
    let mut cands: Vec<String> = vec![name.to_owned()];
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    cands.push(base);
    if let Some(d) = find_skill(env, name) {
        cands.push(
            d.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        );
    }
    let mut locked = None;
    for c in &cands {
        match usage::is_locked(env, c) {
            Ok(true) => {
                locked = Some(c.clone());
                break;
            }
            Ok(false) => {}
            Err(_) => {
                if !env.background_review {
                    return None;
                }
                return Some(refusal_with(
                    &format!(
                        "Refusing {action} for skill '{name}': its lock state could not be verified because the skills/.usage.json sidecar is unreadable. Leave the skill alone and tell the user; they can repair the sidecar or move it aside."
                    ),
                    "_locked",
                    Value::Bool(true),
                ));
            }
        }
    }
    locked.map(|l| {
        refusal_with(
            &format!("Refusing {action}: Skill '{l}' is locked by the user (`hermes curator lock`); its content must not be changed. Ask the user to run `hermes curator unlock {l}` if the change is wanted."),
            "_locked",
            Value::Bool(true),
        )
    })
}

fn preflight(env: &Env, action: &str, name: &str) -> Option<Res> {
    if let Some(l) = locked_guard(env, name, action) {
        return Some(l);
    }
    if action != "delete" {
        return None;
    }
    find_skill(env, name).and_then(|d| delete_guard(env, name, &d))
}

fn consolidation_delete_guard(env: &Env, name: &str, absorbed: Option<&str>) -> Option<Res> {
    if !env.background_review || absorbed.is_some_and(|a| !a.trim().is_empty()) {
        return None;
    }
    Some(refusal_with(
        &format!(
            "Refusing background curator delete of skill '{name}': the consolidation pass may only archive a skill it has absorbed into an umbrella. Pass absorbed_into=<umbrella> (the umbrella must already exist) to record a verified consolidation. Pruning a skill with no forwarding target is not permitted here — the deterministic inactivity prune handles staleness archival separately. Keeping '{name}' active."
        ),
        "_fail_closed",
        Value::Bool(true),
    ))
}

fn pinned_guard(env: &Env, name: &str) -> Option<String> {
    if ESSENTIAL_SKILLS.contains(&name) {
        return Some(format!(
            "Skill '{name}' is essential to Hermes (the agent's own operating manual referenced by the system prompt) and cannot be deleted. Patches and edits are still allowed."
        ));
    }
    (usage::is_pinned(env, name) == Some(true)).then(|| format!(
        "Skill '{name}' is pinned and cannot be deleted by skill_manage. Ask the user to run `hermes curator unpin {name}` if they want to delete it. Patches and edits are allowed on pinned skills; only deletion is blocked."
    ))
}

fn is_redirect(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

fn containing_skills_root(env: &Env, p: &Path) -> PathBuf {
    let r = resolve(p);
    get_all_skills_dirs(env)
        .into_iter()
        .find(|root| r.starts_with(resolve(root)))
        .unwrap_or_else(|| env.skills_dir())
}

fn validate_delete_target(env: &Env, dir: &Path) -> Option<String> {
    if is_redirect(dir) {
        return Some(format!(
            "Refusing to delete '{}': the skill directory is a symlink/junction. Remove the link target manually if intended.",
            dir.display()
        ));
    }
    let r = resolve(dir);
    for root in get_all_skills_dirs(env) {
        let root = resolve(&root);
        if r == root {
            return Some(format!(
                "Refusing to delete '{}': resolves to the skills root itself, which would remove every installed skill.",
                dir.display()
            ));
        }
        if r.starts_with(&root) {
            return None;
        }
    }
    Some(format!(
        "Refusing to delete '{}': path does not resolve inside any known skills root.",
        dir.display()
    ))
}

// ---------------------------------------------------------------------------------------------
// Security scan (opt-in; always for background review)

fn scan_required(env: &Env, replaying_bg: bool) -> bool {
    truthy(env.skills_cfg("guard_agent_created")) || env.background_review || replaying_bg
}

type FindingKey = (String, String, String, String);

fn finding_keys(dir: &Path, findings: &[guard::Finding]) -> Vec<FindingKey> {
    let mut cache: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
    findings
        .iter()
        .map(|f| {
            if f.line > 0 && !cache.contains_key(&f.file) {
                let lines = fs::read(dir.join(&f.file))
                    .map(|b| {
                        b.split(|c| *c == b'\n')
                            .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
                            .collect()
                    })
                    .unwrap_or_default();
                cache.insert(f.file.clone(), lines);
            }
            let src = cache.get(&f.file);
            let text: Vec<u8> = match src {
                Some(s) if f.line > 0 && f.line <= s.len() => {
                    String::from_utf8_lossy(&s[f.line - 1])
                        .trim()
                        .as_bytes()
                        .to_vec()
                }
                _ => f.r#match.as_bytes().to_vec(),
            };
            (
                f.file.clone(),
                f.pattern_id.clone(),
                f.severity.clone(),
                ledger::hex(&Sha256::digest(&text)),
            )
        })
        .collect()
}

fn scan_scope(dir: &Path, target: &Path) -> Vec<PathBuf> {
    let real = resolve(target);
    let mut scope = vec![target.to_path_buf()];
    #[cfg(unix)]
    let key = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(target).ok().map(|m| (m.dev(), m.ino()))
    };
    for f in rglob_files(dir) {
        if f == target {
            continue;
        }
        #[cfg(unix)]
        let same_inode = {
            use std::os::unix::fs::MetadataExt;
            key.is_some() && fs::metadata(&f).ok().map(|m| (m.dev(), m.ino())) == key
        };
        #[cfg(not(unix))]
        let same_inode = false;
        if resolve(&f) == real || same_inode {
            scope.push(f);
        }
    }
    scope
}

struct Baseline {
    scope: Option<Vec<PathBuf>>,
    counts: Option<HashMap<FindingKey, usize>>,
}

fn scan_baseline(env: &Env, bg: bool, dir: &Path, target: &Path) -> Result<Baseline, String> {
    if !bg {
        return Ok(Baseline {
            scope: None,
            counts: None,
        });
    }
    let scope = scan_scope(dir, target);
    let r = guard::scan_skill(dir, "agent-created", Some(&scope));
    let mut counts = HashMap::new();
    for k in finding_keys(dir, &r.findings) {
        *counts.entry(k).or_insert(0) += 1;
    }
    let _ = env;
    Ok(Baseline {
        scope: Some(scope),
        counts: Some(counts),
    })
}

fn security_scan(env: &Env, replaying_bg: bool, dir: &Path, base: &Baseline) -> Option<String> {
    if !scan_required(env, replaying_bg) {
        return None;
    }
    let mut r = guard::scan_skill(dir, "agent-created", base.scope.as_deref());
    if let Some(counts) = &base.counts {
        let mut remaining = counts.clone();
        let keys = finding_keys(dir, &r.findings);
        let mut new = Vec::new();
        for (f, k) in r.findings.into_iter().zip(keys) {
            match remaining.get_mut(&k) {
                Some(n) if *n > 0 => *n -= 1,
                _ => new.push(f),
            }
        }
        r.verdict = guard::determine_verdict(&new).into();
        r.findings = new;
    }
    let (allowed, reason) = guard::should_allow_install(&r, false);
    if allowed.is_none() {
        tracing::warn!("Agent-created skill blocked (dangerous findings): {reason}");
    }
    (allowed != Some(true)).then(|| {
        format!(
            "Security scan blocked this skill ({reason}):\n{}",
            guard::format_scan_report(&r)
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Writes

struct Ctx<'a> {
    env: &'a Env,
    /// Replaying a staged background-review write: keeps the mandatory scan.
    replaying_bg: bool,
}

fn atomic_write_text(path: &Path, content: &str) -> std::io::Result<()> {
    hermes_core::fsutil::atomic_write(
        path,
        content.as_bytes(),
        hermes_core::fsutil::Mode::PreserveOr(0o644),
    )
}

fn guarded_write(
    c: &Ctx,
    name: &str,
    skill_dir: &Path,
    target: &Path,
    action: &str,
    label: &str,
    content: &str,
) -> Option<Res> {
    let env = c.env;
    let mut original = None;
    if target.exists() {
        if let Some(g) = read_before_write_guard(env, name, target, action, label) {
            return Some(g);
        }
        original = Some(hermes_core::fsutil::read_utf8_sig(target).unwrap_or_default());
    }
    if target == skill_dir.join("SKILL.md")
        && let Some(e) = description_budget_error(env, content, original.as_deref())
    {
        return Some(refusal(&e));
    }
    let base = match scan_baseline(
        env,
        env.background_review || c.replaying_bg,
        skill_dir,
        target,
    ) {
        Ok(b) => b,
        Err(e) => return Some(refusal(&e)),
    };
    if let Some(parent) = target.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return Some(refusal(&e.to_string()));
    }
    if let Err(e) = atomic_write_text(target, content) {
        return Some(refusal(&e.to_string()));
    }
    let err = security_scan(env, c.replaying_bg, skill_dir, &base)?;
    match original {
        Some(o) => {
            let _ = atomic_write_text(target, &o);
        }
        None => {
            let _ = fs::remove_file(resolve(target));
        }
    }
    Some(refusal(&err))
}

fn add_description_prompt_preview(env: &Env, r: &mut Res, content: &str) {
    let (fm, _) = parse_frontmatter(content);
    let limit = get_skill_desc_limit(env);
    if char_len(&normalize_skill_description(&fm)) > limit {
        r.insert(
            "system_prompt_preview".into(),
            Value::String(format!(
                "System prompt will show: \"{}\" — shorten the description to {limit} chars so the index shows all of it.",
                extract_skill_description(&fm, limit)
            )),
        );
    }
}

fn attach_lint_findings(env: &Env, r: &mut Res, skill_md: &Path, before: Option<&str>) {
    let limit = get_skill_desc_limit(env);
    let Ok(mut findings) = linter::lint_skill(skill_md, limit) else {
        return;
    };
    if let Some(b) = before {
        let standing: HashSet<&str> = linter::lint_content(b, skill_md.parent(), limit)
            .iter()
            .map(|f| f.rule)
            .collect();
        findings.retain(|f| !standing.contains(f.rule));
    }
    if findings.is_empty() {
        return;
    }
    r.insert(
        "lint_warnings".into(),
        Value::Array(
            findings
                .iter()
                .map(|f| json!({"severity": f.severity, "rule": f.rule, "message": f.message}))
                .collect(),
        ),
    );
    r.insert("lint_hint".into(), Value::String("The write succeeded. These are advisory authoring-convention findings (not blockers) — fix them with skill_manage(action='patch') to match Hermes skill standards.".into()));
}

fn clip(t: &str, n: usize, ell: &str) -> String {
    if char_len(t) > n {
        format!("{}{ell}", char_prefix(t, n))
    } else {
        t.to_owned()
    }
}

fn resolve_skill_dir(env: &Env, name: &str, category: Option<&str>) -> PathBuf {
    let base = get_skill_create_dir(env).unwrap_or_else(|| env.skills_dir());
    match category.filter(|c| !c.is_empty()) {
        Some(c) => base.join(c).join(name),
        None => base.join(name),
    }
}

fn create_skill(c: &Ctx, name: &str, content: &str, category: Option<&str>) -> Res {
    let env = c.env;
    if let Some(e) = validate_name(name)
        .or_else(|| validate_category(category, false))
        .or_else(|| validate_frontmatter(content))
        .or_else(|| validate_content_size(content, "SKILL.md"))
    {
        return refusal(&e);
    }
    if let Some(p) = find_skill(env, name) {
        return refusal(&format!(
            "A skill named '{name}' already exists at {}.",
            p.display()
        ));
    }
    let category = category.map(str::trim).filter(|c| !c.is_empty());
    let skill_dir = resolve_skill_dir(env, name, category);
    if let Some(parent) = skill_dir.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::create_dir(&skill_dir) {
        let usable = e.kind() == std::io::ErrorKind::AlreadyExists
            && !is_redirect(&skill_dir)
            && skill_dir.is_dir()
            && fs::read_dir(&skill_dir).is_ok_and(|mut d| d.next().is_none());
        if !usable {
            return refusal(&format!(
                "Cannot create skill '{name}': {} already exists (not an empty directory, or unreadable). Choose another name, or move/remove that path and retry.",
                skill_dir.display()
            ));
        }
    }
    let skill_md = skill_dir.join("SKILL.md");
    if let Some(g) = guarded_write(
        c, name, &skill_dir, &skill_md, "create", "SKILL.md", content,
    ) {
        let _ = fs::remove_dir(&skill_dir);
        return g;
    }
    let root = env.skills_dir();
    let display = skill_dir
        .strip_prefix(&root)
        .map(Path::to_path_buf)
        .unwrap_or(skill_dir.clone());
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert(
        "message".into(),
        Value::String(format!("Skill '{name}' created.")),
    );
    r.insert(
        "path".into(),
        Value::String(display.to_string_lossy().into_owned()),
    );
    r.insert(
        "skill_md".into(),
        Value::String(skill_md.to_string_lossy().into_owned()),
    );
    r.insert(
        "_change".into(),
        json!({"description": description_preview(content)}),
    );
    if let Some(cat) = category {
        r.insert("category".into(), Value::String(cat.to_owned()));
    }
    r.insert("hint".into(), Value::String(format!("To add reference files, templates, or scripts, use skill_manage(action='write_file', name='{name}', file_path='references/example.md', file_content='...')")));
    add_description_prompt_preview(env, &mut r, content);
    attach_lint_findings(env, &mut r, &skill_md, None);
    r
}

fn locate_for_write(env: &Env, name: &str, action: &str, suffix: &str) -> Result<PathBuf, Res> {
    let Some(dir) = find_skill(env, name) else {
        return Err(refusal(&skill_not_found_error(env, name, suffix)));
    };
    if action == "delete"
        && let Some(g) = delete_guard(env, name, &dir)
    {
        return Err(g);
    }
    Ok(dir)
}

fn edit_skill(c: &Ctx, name: &str, content: &str) -> Res {
    if let Some(e) =
        validate_frontmatter(content).or_else(|| validate_content_size(content, "SKILL.md"))
    {
        return refusal(&e);
    }
    let dir = match locate_for_write(c.env, name, "edit", "") {
        Ok(d) => d,
        Err(e) => return e,
    };
    if let Some(g) = guarded_write(
        c,
        name,
        &dir,
        &dir.join("SKILL.md"),
        "edit",
        "SKILL.md",
        content,
    ) {
        return g;
    }
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert(
        "message".into(),
        Value::String(format!("Skill '{name}' updated (full rewrite).")),
    );
    r.insert(
        "path".into(),
        Value::String(dir.to_string_lossy().into_owned()),
    );
    r.insert(
        "_change".into(),
        json!({"description": description_preview(content)}),
    );
    add_description_prompt_preview(c.env, &mut r, content);
    r
}

fn patch_skill(
    c: &Ctx,
    name: &str,
    old: Option<&str>,
    new: Option<&str>,
    file_path: Option<&str>,
    replace_all: bool,
) -> Res {
    let Some(old) = old.filter(|o| !o.is_empty()) else {
        return refusal(PATCH_NEEDS_OLD_STRING);
    };
    let Some(new) = new else {
        return refusal(PATCH_NEEDS_NEW_STRING);
    };
    let dir = match locate_for_write(c.env, name, "patch", "") {
        Ok(d) => d,
        Err(e) => return e,
    };
    let fp = file_path.filter(|f| !f.is_empty());
    let label = fp.unwrap_or("SKILL.md");
    let target = match fp {
        Some(f) => match resolve_supporting_file(&dir, f) {
            Ok(t) => t,
            Err(e) => return e,
        },
        None => dir.join("SKILL.md"),
    };
    if !target.exists() {
        return refusal(&format!(
            "File not found: {}",
            target.strip_prefix(&dir).unwrap_or(&target).display()
        ));
    }
    if let Some(g) = read_before_write_guard(c.env, name, &target, "patch", label) {
        return g;
    }
    let content = hermes_core::fsutil::read_utf8_sig(&target).unwrap_or_default();
    let mut notes = Vec::new();
    let (new_content, count, _strategy, err) = crate::fuzzy_match::fuzzy_find_and_replace(
        &content,
        old,
        new,
        replace_all,
        Some(&mut notes),
    );
    if let Some(mut e) = err {
        e.push_str(&crate::fuzzy_match::format_no_match_hint(
            &e, count, old, &content,
        ));
        return refusal_with(
            &e,
            "file_preview",
            Value::String(clip(&content, 500, "...")),
        );
    }
    if let Some(e) = validate_content_size(&new_content, label) {
        return refusal(&e);
    }
    if fp.is_none()
        && let Some(e) = validate_frontmatter(&new_content)
    {
        return refusal(&format!("Patch would break SKILL.md structure: {e}"));
    }
    if let Some(g) = guarded_write(c, name, &dir, &target, "patch", label, &new_content) {
        return g;
    }
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert(
        "message".into(),
        Value::String(format!(
            "Patched {label} in skill '{name}' ({count} replacement{}).",
            if count > 1 { "s" } else { "" }
        )),
    );
    r.insert(
        "_change".into(),
        json!({"old": clip(old, 200, "…"), "new": clip(new, 200, "…")}),
    );
    if !notes.is_empty() {
        r.insert("note".into(), Value::String(notes.join("\n")));
    }
    if fp.is_none() {
        attach_lint_findings(c.env, &mut r, &target, Some(&content));
    }
    r
}

fn delete_skill(c: &Ctx, name: &str, absorbed: Option<&str>) -> Res {
    let env = c.env;
    let dir = match locate_for_write(env, name, "delete", "") {
        Ok(d) => d,
        Err(e) => return e,
    };
    if let Some(g) = consolidation_delete_guard(env, name, absorbed) {
        return g;
    }
    if let Some(p) = pinned_guard(env, name) {
        return refusal(&p);
    }
    let target = absorbed.map(str::trim).unwrap_or("");
    if !target.is_empty() {
        if target == name {
            return refusal(&format!(
                "absorbed_into='{target}' cannot equal the skill being deleted."
            ));
        }
        if find_skill(env, target).is_none() {
            return refusal(&format!(
                "absorbed_into='{target}' does not exist. Create or patch the umbrella skill first, then retry the delete."
            ));
        }
    }
    let root = containing_skills_root(env, &dir);
    if let Some(u) = validate_delete_target(env, &dir) {
        return refusal(&u);
    }
    let note = if target.is_empty() {
        String::new()
    } else {
        format!(" Content absorbed into '{target}'.")
    };
    if env.background_review {
        let (ok, msg) = usage::archive_skill(env, name);
        if !ok {
            return refusal(&msg);
        }
        let mut r = Map::new();
        r.insert("success".into(), Value::Bool(true));
        r.insert(
            "message".into(),
            Value::String(format!("Skill '{name}' archived ({msg}).{note}")),
        );
        r.insert("_archived".into(), Value::Bool(true));
        return r;
    }
    if let Err(e) = fs::remove_dir_all(&dir) {
        return refusal(&e.to_string());
    }
    rmdir_if_empty(dir.parent(), &root);
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert(
        "message".into(),
        Value::String(format!("Skill '{name}' deleted.{note}")),
    );
    r
}

fn rmdir_if_empty(parent: Option<&Path>, stop: &Path) {
    if let Some(p) = parent
        && p != stop
        && fs::read_dir(p).is_ok_and(|mut d| d.next().is_none())
    {
        let _ = fs::remove_dir(p);
    }
}

fn write_file(c: &Ctx, name: &str, fp: &str, content: Option<&str>) -> Res {
    if let Some(e) = validate_file_path(fp) {
        return refusal(&e);
    }
    let Some(content) = content else {
        return refusal("file_content is required.");
    };
    if content.len() > MAX_SKILL_FILE_BYTES {
        return refusal(&format!(
            "File content is {} bytes (limit: {} bytes / 1 MiB). Consider splitting into smaller files.",
            thousands(content.len()),
            thousands(MAX_SKILL_FILE_BYTES)
        ));
    }
    if let Some(e) = validate_content_size(content, fp) {
        return refusal(&e);
    }
    let dir = match locate_for_write(
        c.env,
        name,
        "write_file",
        " Create it first with action='create'.",
    ) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let target = match resolve_supporting_file(&dir, fp) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Some(g) = guarded_write(c, name, &dir, &target, "write_file", fp, content) {
        return g;
    }
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert(
        "message".into(),
        Value::String(format!("File '{fp}' written to skill '{name}'.")),
    );
    r.insert(
        "path".into(),
        Value::String(target.to_string_lossy().into_owned()),
    );
    if fp.starts_with("references/") && dir.join("SKILL.md").exists() {
        attach_lint_findings(c.env, &mut r, &dir.join("SKILL.md"), None);
    }
    r
}

fn remove_file(c: &Ctx, name: &str, fp: &str) -> Res {
    if let Some(e) = validate_file_path(fp) {
        return refusal(&e);
    }
    let dir = match locate_for_write(c.env, name, "remove_file", "") {
        Ok(d) => d,
        Err(e) => return e,
    };
    let target = match resolve_supporting_file(&dir, fp) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if !target.exists() {
        let avail: Vec<Value> = ALLOWED_SUBDIRS
            .iter()
            .filter(|s| dir.join(s).exists())
            .flat_map(|s| rglob_files(&dir.join(s)))
            .map(|f| {
                Value::String(
                    f.strip_prefix(&dir)
                        .unwrap_or(&f)
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect();
        return refusal_with(
            &format!("File '{fp}' not found in skill '{name}'."),
            "available_files",
            if avail.is_empty() {
                Value::Null
            } else {
                Value::Array(avail)
            },
        );
    }
    if let Some(g) = read_before_write_guard(c.env, name, &target, "remove_file", fp) {
        return g;
    }
    if let Err(e) = fs::remove_file(&target) {
        return refusal(&e.to_string());
    }
    rmdir_if_empty(target.parent(), &dir);
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert(
        "message".into(),
        Value::String(format!("File '{fp}' removed from skill '{name}'.")),
    );
    r
}

// ---------------------------------------------------------------------------------------------
// Locks

fn skill_lock_path(env: &Env, name: &str) -> PathBuf {
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    env.skills_dir().join(".locks").join(format!(
        "{}.lock",
        ledger::hex(&Sha256::digest(base.as_bytes()))
    ))
}

fn target_lock_path(env: &Env, name: &str) -> Option<PathBuf> {
    let real = fs::canonicalize(find_skill(env, name)?).ok()?;
    let digest = ledger::hex(&Sha256::digest(real.to_string_lossy().as_bytes()));
    Some(
        default_hermes_root()
            .join("skills")
            .join(".locks")
            .join("targets")
            .join(format!("{digest}.lock")),
    )
}

/// Every lock of a mutation: name locks, then target locks, each in path order.
fn mutation_locks(env: &Env, names: &[String]) -> std::io::Result<Vec<SkillLock>> {
    let name_locks: Vec<(String, PathBuf)> = names
        .iter()
        .map(|n| (n.clone(), skill_lock_path(env, n)))
        .collect();
    let mut targets: Vec<PathBuf> = name_locks
        .iter()
        .filter(|(_, p)| !usage::is_held(p))
        .filter_map(|(n, _)| target_lock_path(env, n))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    targets.sort();
    let mut paths: Vec<PathBuf> = name_locks
        .into_iter()
        .map(|(_, p)| p)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    paths.sort();
    paths.extend(targets);
    paths.iter().map(|p| skill_file_lock(p)).collect()
}

// ---------------------------------------------------------------------------------------------
// Dispatch

fn misplaced_text_hint(action: &str, op: &Op) -> String {
    let (reads, dest): (&[&str], &str) = match action {
        "create" | "edit" => (&["content"], "'content'"),
        "patch" => (
            &["content", "new_string"],
            "old_string/new_string (targeted) or 'content' (full rewrite, last resort)",
        ),
        "write_file" => (&["file_content"], "'file_content'"),
        _ => return String::new(),
    };
    let owners = [
        ("content", "create (and a full-rewrite patch)"),
        ("new_string", "a targeted patch (with old_string)"),
        ("file_content", "write_file"),
    ];
    let stray: Vec<String> = owners
        .iter()
        .filter(|(k, _)| !reads.contains(k) && op.get(k).is_some())
        .map(|(k, o)| format!("'{k}' (that key is for {o})"))
        .collect();
    if stray.is_empty() {
        return String::new();
    }
    format!(
        " Note: this op carries {} — move that text to {dest}.",
        stray.join(" and ")
    )
}

/// `_op_shape_error`.
fn op_shape_error(op: &Op) -> Option<String> {
    let a = op.action.as_str();
    let req: &[(&str, bool, &str)] = match a {
        "create" => &[(
            "content",
            false,
            "content is required for 'create'. Provide the full SKILL.md text (frontmatter + body).",
        )],
        "edit" => &[(
            "content",
            false,
            "content is required for a full rewrite. Provide the full updated SKILL.md text.",
        )],
        "write_file" => &[
            (
                "file_path",
                false,
                "file_path is required for 'write_file'. Example: 'references/api-guide.md'",
            ),
            (
                "file_content",
                true,
                "file_content is required for 'write_file'.",
            ),
        ],
        "remove_file" => &[(
            "file_path",
            false,
            "file_path is required for 'remove_file'.",
        )],
        _ => &[],
    };
    for (k, is_none_check, msg) in req {
        let v = op.get(k);
        let missing = if *is_none_check {
            v.is_none()
        } else {
            !nonempty(v)
        };
        if missing {
            return Some(format!("{msg}{}", misplaced_text_hint(a, op)));
        }
    }
    if a == "patch" {
        if nonempty(op.content.as_deref())
            && (nonempty(op.old_string.as_deref()) || op.new_string.is_some())
        {
            return Some(PATCH_EITHER_OR.into());
        }
        if !nonempty(op.old_string.as_deref()) && !nonempty(op.content.as_deref()) {
            return Some(format!(
                "{PATCH_NEEDS_OLD_STRING}{}",
                misplaced_text_hint(a, op)
            ));
        }
        if !nonempty(op.content.as_deref()) && op.new_string.is_none() {
            return Some(PATCH_NEEDS_NEW_STRING.into());
        }
    }
    None
}

const ACTIONS: &[&str] = &[
    "create",
    "edit",
    "patch",
    "delete",
    "write_file",
    "remove_file",
];

/// `skill_gist`: one-line gist of a pending skill write.
pub fn skill_gist(action: &str, name: &str, op: &Op) -> String {
    let content = op.content.as_deref().unwrap_or("");
    if (action == "create" || action == "edit") && !content.is_empty() {
        let desc = content
            .lines()
            .find_map(|l| l.strip_prefix("description:"))
            .map(|d| char_prefix(d.trim().trim_matches(|c| c == '\'' || c == '"'), 140).to_owned())
            .filter(|d| !d.is_empty());
        let n = char_len(content);
        let size = if n >= 1024 {
            format!("{} KB", n / 1024 + 1)
        } else {
            format!("{n} chars")
        };
        let verb = if action == "create" {
            "create"
        } else {
            "rewrite"
        };
        return format!(
            "{verb} '{name}'{} ({size})",
            desc.map(|d| format!(" — {d}")).unwrap_or_default()
        );
    }
    let fp = op.file_path.as_deref().unwrap_or("");
    match action {
        "patch" => {
            let lines = |s: Option<&str>| {
                s.filter(|s| !s.is_empty())
                    .map(|s| s.matches('\n').count() + 1)
                    .unwrap_or(0)
            };
            format!(
                "patch '{name}' {} (+{}/-{} lines)",
                if fp.is_empty() { "SKILL.md" } else { fp },
                lines(op.new_string.as_deref()),
                lines(op.old_string.as_deref())
            )
        }
        "write_file" => format!("write {fp} in '{name}'"),
        "remove_file" => format!("remove {fp} from '{name}'"),
        "delete" => format!("delete skill '{name}'"),
        other => format!("{other} '{name}'"),
    }
}

fn run_write_gate(env: &Env, payload: Value, gist: String) -> Option<String> {
    use crate::approval::write_approval as wa;
    let d = wa::evaluate_gate(
        &env.config,
        &env.home,
        env.platform.as_deref().unwrap_or(""),
        wa::SKILLS,
        env.origin(),
    );
    if d.allow {
        return None;
    }
    if d.blocked {
        return Some(tool_err(&d.message));
    }
    let record = wa::stage_write(&env.home, wa::SKILLS, payload, &gist, env.origin());
    Some(pyjson::to_string(
        &json!({"success": true, "staged": true, "pending_id": record["id"],
        "gist": gist, "message": d.message}),
    ))
}

fn op_payload(op: &Op) -> Value {
    let mut m = Map::new();
    m.insert("action".into(), json!(op.action));
    m.insert("name".into(), json!(op.name));
    for (k, v) in [
        ("content", &op.content),
        ("category", &op.category),
        ("file_path", &op.file_path),
        ("file_content", &op.file_content),
        ("old_string", &op.old_string),
        ("new_string", &op.new_string),
    ] {
        if let Some(v) = v {
            m.insert(k.into(), json!(v));
        }
    }
    m.insert("replace_all".into(), json!(op.replace_all));
    if let Some(a) = &op.absorbed_into {
        m.insert("absorbed_into".into(), json!(a));
    }
    Value::Object(m)
}

/// Options of one dispatch.
#[derive(Clone, Copy, Default)]
pub struct Flags {
    /// Replay of an approved staged write (gate bypassed).
    pub bypass_gate: bool,
    /// The staged write came from the background-review fork (its scan stays mandatory).
    pub replaying_bg: bool,
}

fn record_success(env: &Env, op: &Op, r: &Res, before: Option<ledger::Manifest>) {
    let post = find_skill(env, &op.name);
    let mut ev = Map::new();
    if op.action == "delete" {
        ev.insert(
            "absorbed_into".into(),
            op.absorbed_into
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        ev.insert("archived".into(), Value::Bool(truthy(r.get("_archived"))));
    }
    if !env.session_id.is_empty() {
        ev.insert("session_id".into(), json!(env.session_id));
    }
    if let Some(fp) = op.file_path.as_ref().filter(|f| !f.is_empty()) {
        ev.insert("file_path".into(), json!(fp));
    }
    ledger::record_mutation(
        env,
        &op.action,
        &op.name,
        before.unwrap_or_default(),
        post.as_deref(),
        ev,
    );
    match op.action.as_str() {
        "create" => usage::record_created(env, &op.name, env.background_review),
        "patch" | "edit" | "write_file" | "remove_file" => usage::bump_patch(env, &op.name),
        "delete" if !truthy(r.get("_archived")) => usage::forget(env, &op.name),
        _ => {}
    }
}

/// One flat-shape call (`skill_manage(action=..., name=..., ...)`) → JSON string.
pub fn skill_manage_op(env: &Env, op: &Op, flags: Flags) -> String {
    let c = Ctx {
        env,
        replaying_bg: flags.replaying_bg,
    };
    if let Some(p) = preflight(env, &op.action, &op.name) {
        return dumps(&p);
    }
    if ACTIONS.contains(&op.action.as_str())
        && !flags.bypass_gate
        && let Some(staged) =
            run_write_gate(env, op_payload(op), skill_gist(&op.action, &op.name, op))
    {
        return staged;
    }
    if let Some(e) = op_shape_error(op) {
        return tool_err(&e);
    }
    let check = if op.action == "create" || op.name.is_empty() {
        op.name.clone()
    } else {
        Path::new(&op.name)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    if let Some(e) = validate_name(&check) {
        return dumps(&refusal(&e));
    }
    let _locks = match mutation_locks(env, std::slice::from_ref(&op.name)) {
        Ok(l) => l,
        Err(e) => return dumps(&refusal(&e.to_string())),
    };
    let before = ledger::capture_before(env, find_skill(env, &op.name).as_deref());
    let result = match op.action.as_str() {
        "create" if op.category_not_str => refusal("Category must be a string."),
        "create" => create_skill(
            &c,
            &op.name,
            op.content.as_deref().unwrap_or(""),
            op.category.as_deref(),
        ),
        "edit" => edit_skill(&c, &op.name, op.content.as_deref().unwrap_or("")),
        "patch" => {
            if nonempty(op.content.as_deref())
                && (nonempty(op.old_string.as_deref()) || op.new_string.is_some())
            {
                return tool_err(PATCH_EITHER_OR);
            }
            if nonempty(op.content.as_deref()) {
                edit_skill(&c, &op.name, op.content.as_deref().unwrap_or(""))
            } else {
                patch_skill(
                    &c,
                    &op.name,
                    op.old_string.as_deref(),
                    op.new_string.as_deref(),
                    op.file_path.as_deref(),
                    op.replace_all,
                )
            }
        }
        "delete" => delete_skill(&c, &op.name, op.absorbed_into.as_deref()),
        "write_file" => write_file(
            &c,
            &op.name,
            op.file_path.as_deref().unwrap_or(""),
            op.file_content.as_deref(),
        ),
        "remove_file" => remove_file(&c, &op.name, op.file_path.as_deref().unwrap_or("")),
        a => refusal(&format!(
            "Unknown action '{a}'. Use: create, edit, patch, delete, write_file, remove_file"
        )),
    };
    if truthy(result.get("success")) {
        record_success(env, op, &result, before);
    }
    dumps(&result)
}

// ---------------------------------------------------------------------------------------------
// Atomic batch

fn validate_batch_ops(
    env: &Env,
    ops: &[Value],
    default_name: Option<&str>,
) -> Result<Vec<Op>, String> {
    let fail = |i: usize, m: String| tool_err(&format!("operations[{i}]{m}"));
    let mut out: Vec<Op> = Vec::new();
    for (i, raw) in ops.iter().enumerate() {
        if !raw.is_object() || !truthy(raw.get("action")) {
            return Err(fail(i, " needs an 'action'.".into()));
        }
        let mut op = Op::from_value(raw);
        if !BATCH_OP_ACTIONS.contains(&op.action.as_str()) {
            return Err(fail(
                i,
                format!(
                    ": unknown action '{}'. Batchable: {}; delete must be sole.",
                    op.action,
                    BATCH_OP_ACTIONS.join(", ")
                ),
            ));
        }
        if op.name.is_empty() {
            op.name = default_name.unwrap_or("").to_owned();
        }
        if op.name.is_empty() {
            return Err(fail(i, " needs a 'name' (the skill it targets).".into()));
        }
        if let Some(e) = op_shape_error(&op) {
            return Err(fail(i, format!(" ({} on '{}'): {e}", op.action, op.name)));
        }
        if op.action == "create"
            && let Some(e) = validate_category(op.category.as_deref(), op.category_not_str)
        {
            return Err(fail(i, format!(" ({} on '{}'): {e}", op.action, op.name)));
        }
        if op.action == "create" && out.iter().any(|o| o.name == op.name) {
            return Err(fail(
                i,
                format!(
                    ": create for '{}' must precede that skill's other ops.",
                    op.name
                ),
            ));
        }
        if let Some(p) = preflight(env, &op.action, &op.name) {
            return Err(dumps(&p));
        }
        out.push(op);
    }
    let mut touched = HashSet::new();
    for (i, op) in out.iter().enumerate() {
        let full = op.action == "patch" && nonempty(op.content.as_deref());
        let fp = op.file_path.as_deref().unwrap_or("").trim();
        let target = if op.action == "create" || full || fp.is_empty() {
            "SKILL.md".to_owned()
        } else {
            normpath(fp.trim_start_matches('/'))
        };
        let key = (op.name.clone(), target.clone());
        if (matches!(op.action.as_str(), "create" | "write_file" | "remove_file") || full)
            && touched.contains(&key)
        {
            return Err(fail(
                i,
                format!(
                    ": {} on '{target}' of skill '{}' — an earlier op in this batch already touched that file, and this op would silently discard its work. One destructive op (write_file/remove_file/full rewrite) per file per batch; put it first, or fold the change in. Patch chains are fine.",
                    op.action, op.name
                ),
            ));
        }
        touched.insert(key);
    }
    Ok(out)
}

/// `posixpath.normpath`.
fn normpath(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            ".." if abs => {}
            other => out.push(other),
        }
    }
    let s = out.join("/");
    if abs {
        format!("/{s}")
    } else if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let (s, d) = (e.path(), dst.join(e.file_name()));
        let ft = e.file_type()?;
        if ft.is_symlink() {
            let t = fs::read_link(&s)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(t, &d)?;
            #[cfg(not(unix))]
            {
                let _ = t;
                fs::copy(&s, &d)?;
            }
        } else if ft.is_dir() {
            copy_tree(&s, &d)?;
        } else {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

struct Snapshot {
    pre_dir: Option<PathBuf>,
    snap: Option<PathBuf>,
    dir_pre_existed: bool,
    external: Option<(PathBuf, Vec<u8>)>,
}

fn external_skill_md(dir: &Path) -> Option<(PathBuf, Vec<u8>)> {
    let link = dir.join("SKILL.md");
    let real = fs::canonicalize(&link).ok()?;
    let real_dir = fs::canonicalize(dir).ok()?;
    (is_redirect(&link) && real.is_file() && !real.starts_with(&real_dir)).then(|| {
        let b = fs::read(&real).unwrap_or_default();
        (real, b)
    })
}

fn restore_snapshot(
    s: &Snapshot,
    post: Option<PathBuf>,
    written: &[String],
) -> std::io::Result<()> {
    let post_exists = post.as_ref().is_some_and(|p| p.is_dir());
    let Some(snap) = &s.snap else {
        if !post_exists {
            return Ok(());
        }
        let post = post.unwrap();
        if !s.dir_pre_existed {
            return fs::remove_dir_all(&post);
        }
        for rel in std::iter::once("SKILL.md".to_owned()).chain(written.iter().cloned()) {
            let t = post.join(&rel);
            let _ = fs::remove_file(&t);
            for p in t.ancestors().skip(1) {
                if p == post || !p.starts_with(&post) {
                    break;
                }
                let _ = fs::remove_dir(p);
            }
        }
        let _ = fs::remove_dir(&post);
        return Ok(());
    };
    let pre = s.pre_dir.clone().unwrap_or_default();
    if !post_exists {
        return copy_tree(snap, &pre);
    }
    let (post, pre) = if is_redirect(post.as_ref().unwrap()) {
        (resolve(post.as_ref().unwrap()), resolve(&pre))
    } else {
        (post.unwrap(), pre)
    };
    let holder = post.parent().unwrap_or(Path::new(".")).join(format!(
        ".{}.rollback-{}",
        post.file_name().unwrap_or_default().to_string_lossy(),
        ledger::new_id()
    ));
    fs::create_dir(&holder)?;
    let aside = holder.join(post.file_name().unwrap_or_default());
    if let Err(e) = fs::rename(&post, &aside) {
        let _ = fs::remove_dir(&holder);
        return Err(e);
    }
    if let Err(e) = copy_tree(snap, &pre) {
        let _ = fs::remove_dir_all(&pre);
        let _ = fs::rename(&aside, &pre);
        let _ = fs::remove_dir(&holder);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&holder);
    Ok(())
}

fn rollback(
    env: &Env,
    snaps: &[(String, Snapshot)],
    applied: &[(String, String, Option<String>)],
) -> (String, bool) {
    let mut notes = Vec::new();
    for (nm, s) in snaps {
        let written: Vec<String> = applied
            .iter()
            .filter(|(n, a, fp)| n == nm && a == "write_file" && fp.is_some())
            .map(|(_, _, fp)| normpath(fp.as_deref().unwrap_or("").trim_start_matches('/')))
            .collect();
        let res = restore_snapshot(s, find_skill(env, nm), &written).and_then(|_| {
            if let Some((real, data)) = &s.external
                && applied.iter().any(|(n, a, fp)| {
                    n == nm
                        && (a == "edit" || a == "patch")
                        && fp.as_deref().is_none_or(str::is_empty)
                })
                && fs::read(real).ok().as_ref() != Some(data)
            {
                fs::write(real, data)?;
            }
            Ok(())
        });
        if let Err(e) = res {
            let kept = s
                .snap
                .as_ref()
                .map(|p| format!("; snapshot preserved at '{}'", p.display()))
                .unwrap_or_default();
            notes.push(format!("ROLLBACK FAILED for '{nm}' ({e}){kept}"));
        }
    }
    if notes.is_empty() {
        ("all touched skills rolled back".into(), false)
    } else {
        (notes.join("; "), true)
    }
}

/// `_skill_manage_batch`: apply `operations` atomically.
pub fn skill_manage_batch(
    env: &Env,
    operations: &Value,
    default_name: Option<&str>,
    flags: Flags,
) -> String {
    let Some(ops) = operations.as_array().filter(|a| !a.is_empty()) else {
        return tool_err("operations must be a non-empty array.");
    };
    if ops.len() > BATCH_MAX_OPS {
        return tool_err(&format!(
            "operations is capped at {BATCH_MAX_OPS} ops per call."
        ));
    }
    if ops
        .iter()
        .any(|o| o.get("action").and_then(Value::as_str) == Some("delete"))
    {
        if ops.len() != 1 {
            return tool_err(
                "delete must be the SOLE op in its call — it doesn't compose with other ops' rollback.",
            );
        }
        let mut op = Op::from_value(&ops[0]);
        if op.name.is_empty() {
            op.name = default_name.unwrap_or("").to_owned();
        }
        if op.name.is_empty() {
            return tool_err("operations[0] (delete) needs a 'name'.");
        }
        let del = Op {
            action: "delete".into(),
            name: op.name,
            absorbed_into: op.absorbed_into,
            ..Op::default()
        };
        return skill_manage_op(env, &del, flags);
    }
    let parsed = match validate_batch_ops(env, ops, default_name) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let names: Vec<String> = parsed.iter().map(|o| o.name.clone()).collect();
    if !flags.bypass_gate {
        let acts = parsed
            .iter()
            .map(|o| o.action.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut uniq: Vec<&String> = names.iter().collect::<HashSet<_>>().into_iter().collect();
        uniq.sort();
        let gist = format!(
            "batch({} ops: {acts}) on {}",
            ops.len(),
            uniq.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        if let Some(staged) =
            run_write_gate(env, json!({"action": "batch", "operations": ops}), gist)
        {
            return staged;
        }
    }
    let _locks = match mutation_locks(env, &names) {
        Ok(l) => l,
        Err(e) => return tool_err(&e.to_string()),
    };
    let snap_root = std::env::temp_dir().join(format!("skill_batch_{}", ledger::new_id()));
    let mut snaps: Vec<(String, Snapshot)> = Vec::new();
    for nm in &names {
        if snaps.iter().any(|(n, _)| n == nm) {
            continue;
        }
        let pre = find_skill(env, nm);
        let snap = pre
            .as_ref()
            .filter(|p| p.is_dir())
            .map(|_| snap_root.join(nm));
        let mut external = None;
        if let (Some(s), Some(p)) = (&snap, &pre) {
            if let Err(e) = copy_tree(p, s) {
                let _ = fs::remove_dir_all(&snap_root);
                return tool_err(&format!("Could not snapshot '{nm}' for atomic batch: {e}"));
            }
            external = external_skill_md(p);
        }
        let create_target = parsed
            .iter()
            .find(|o| o.action == "create" && o.name == *nm)
            .map(|o| resolve_skill_dir(env, nm, o.category.as_deref().map(str::trim)));
        let dir_pre_existed = pre.is_none() && create_target.is_some_and(|t| t.is_dir());
        snaps.push((
            nm.clone(),
            Snapshot {
                pre_dir: pre,
                snap,
                dir_pre_existed,
                external,
            },
        ));
    }
    let bypass = Flags {
        bypass_gate: true,
        ..flags
    };
    let mut results: Vec<Value> = Vec::new();
    let mut applied: Vec<(String, String, Option<String>)> = Vec::new();
    let mut rollback_failed = false;
    let mut failure: Option<String> = None;
    for (i, op) in parsed.iter().enumerate() {
        let raw = skill_manage_op(env, op, bypass);
        let parsed_r: Map<String, Value> = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_else(|| refusal("unparseable op result"));
        if !truthy(parsed_r.get("success")) {
            let (note, failed) = rollback(env, &snaps, &applied);
            rollback_failed = failed;
            let mut f = Map::new();
            f.insert("success".into(), Value::Bool(false));
            f.insert(
                "error".into(),
                Value::String(format!(
                    "operations[{i}] ({} on '{}') failed: {} — batch aborted, {note}.",
                    op.action,
                    op.name,
                    parsed_r
                        .get("error")
                        .map(py_str)
                        .unwrap_or_else(|| "unknown error".into())
                )),
            );
            f.insert("failed_index".into(), json!(i));
            f.insert("completed_before_failure".into(), json!(i));
            for (k, v) in &parsed_r {
                if k != "success" && k != "error" && !v.is_null() && !f.contains_key(k) {
                    f.insert(k.clone(), v.clone());
                }
            }
            failure = Some(dumps(&f));
            break;
        }
        let mut entry = Map::new();
        entry.insert("name".into(), json!(op.name));
        entry.insert("action".into(), json!(op.action));
        entry.insert(
            "file_path".into(),
            op.file_path
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        entry.insert("success".into(), Value::Bool(true));
        for k in ["lint_warnings", "lint_hint"] {
            if let Some(v) = parsed_r.get(k).filter(|v| !v.is_null()) {
                entry.insert(k.into(), v.clone());
            }
        }
        results.push(Value::Object(entry));
        applied.push((op.name.clone(), op.action.clone(), op.file_path.clone()));
    }
    if rollback_failed {
        tracing::warn!(
            "skill_manage batch rollback failed, snapshots kept at {}",
            snap_root.display()
        );
    } else {
        let _ = fs::remove_dir_all(&snap_root);
    }
    if let Some(f) = failure {
        return f;
    }
    pyjson::to_string(
        &json!({"success": true, "operations_applied": results.len(), "results": results}),
    )
}

/// Tool entry: `operations` (batch) or the legacy flat shape.
pub fn skill_manage(env: &Env, args: &Value, flags: Flags) -> String {
    let op = Op::from_value(args);
    match args.get("operations").filter(|v| !v.is_null()) {
        Some(ops) => skill_manage_batch(
            env,
            ops,
            (!op.name.is_empty()).then_some(op.name.as_str()),
            flags,
        ),
        None => skill_manage_op(env, &op, flags),
    }
}

/// `apply_skill_pending`: replay an approved staged write, bypassing the gate.
pub fn apply_skill_pending(env: &Env, payload: &Value, origin: &str) -> String {
    skill_manage(
        env,
        payload,
        Flags {
            bypass_gate: true,
            replaying_bg: origin == "background_review",
        },
    )
}

/// `skill_pending_diff`: full content (create), unified diff (edit/patch/write_file) or a note.
pub fn skill_pending_diff(env: &Env, record: &Value) -> String {
    let payload = record.get("payload").cloned().unwrap_or(Value::Null);
    if payload.get("action").and_then(Value::as_str) == Some("batch") {
        let ops: Vec<&Value> = payload
            .get("operations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|o| o.is_object())
            .collect();
        let total = ops.len();
        let mut staged: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut parts = Vec::new();
        for (i, raw) in ops.iter().enumerate() {
            let op = Op::from_value(raw);
            let gist = skill_gist(&op.action, &op.name, &op);
            let diff = pending_diff_one(env, &op, &staged);
            parts.push(format!("## op {}/{total}: {gist}\n\n{diff}", i + 1));
            fold_staged(env, &mut staged, &op);
        }
        return if parts.is_empty() {
            "(empty batch)".into()
        } else {
            parts.join("\n\n")
        };
    }
    pending_diff_one(env, &Op::from_value(&payload), &HashMap::new())
}

fn staged_base(
    env: &Env,
    name: &str,
    label: &str,
    staged: &HashMap<String, HashMap<String, String>>,
) -> String {
    if let Some(c) = staged.get(name).and_then(|f| f.get(label)) {
        return c.clone();
    }
    find_skill(env, name)
        .and_then(|d| hermes_core::fsutil::read_utf8_sig(&d.join(label)).ok())
        .unwrap_or_default()
}

fn fold_patch(base: &str, op: &Op) -> Result<String, String> {
    let (folded, count, _, err) = crate::fuzzy_match::fuzzy_find_and_replace(
        base,
        op.old_string.as_deref().unwrap_or(""),
        op.new_string.as_deref().unwrap_or(""),
        op.replace_all,
        None,
    );
    match err {
        Some(e) => Err(e),
        None if count == 0 => Err("Could not find a match for old_string in the file".into()),
        None => Ok(folded),
    }
}

fn fold_staged(env: &Env, staged: &mut HashMap<String, HashMap<String, String>>, op: &Op) {
    if op.name.is_empty() {
        return;
    }
    if op.action == "delete" {
        staged.remove(&op.name);
        return;
    }
    let label = if op.action == "edit" {
        "SKILL.md".to_owned()
    } else {
        op.file_path
            .clone()
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "SKILL.md".into())
    };
    match op.action.as_str() {
        "create" | "edit" => {
            staged
                .entry(op.name.clone())
                .or_default()
                .insert("SKILL.md".into(), op.content.clone().unwrap_or_default());
        }
        "write_file" => {
            staged
                .entry(op.name.clone())
                .or_default()
                .insert(label, op.file_content.clone().unwrap_or_default());
        }
        "patch" => {
            let base = staged_base(env, &op.name, &label, staged);
            if let Ok(f) = fold_patch(&base, op) {
                staged.entry(op.name.clone()).or_default().insert(label, f);
            }
        }
        "remove_file" => {
            if let Some(f) = staged.get_mut(&op.name) {
                f.remove(&label);
            }
        }
        _ => {}
    }
}

fn pending_diff_one(
    env: &Env,
    op: &Op,
    staged: &HashMap<String, HashMap<String, String>>,
) -> String {
    let name = &op.name;
    match op.action.as_str() {
        "create" => return op.content.clone().unwrap_or_default(),
        "edit" | "patch" | "write_file" => {}
        "remove_file" => {
            return format!(
                "remove file: {} from skill '{name}'",
                op.file_path
                    .as_deref()
                    .map(|s| s.to_owned())
                    .unwrap_or_else(|| "None".into())
            );
        }
        "delete" => return format!("delete skill '{name}'"),
        other => return format!("({other} on '{name}')"),
    }
    let label = if op.action == "edit" {
        "SKILL.md".to_owned()
    } else {
        op.file_path
            .clone()
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "SKILL.md".into())
    };
    let current = staged_base(env, name, &label, staged);
    let new = if op.action == "patch" {
        if current.is_empty() {
            format!(
                "(patch {} → {})",
                hermes_core::yaml11::py_repr(&json!(op.old_string.clone().unwrap_or_default())),
                hermes_core::yaml11::py_repr(&json!(op.new_string.clone().unwrap_or_default()))
            )
        } else {
            match fold_patch(&current, op) {
                Ok(f) => f,
                Err(e) => return format!("(patch would fail: {e})"),
            }
        }
    } else if op.action == "edit" {
        op.content.clone().unwrap_or_default()
    } else {
        op.file_content.clone().unwrap_or_default()
    };
    let diff =
        crate::difflib::text_diff(&current, &new, &format!("a/{label}"), &format!("b/{label}"));
    if diff.is_empty() {
        "(no textual change)".into()
    } else {
        diff
    }
}

// ---------------------------------------------------------------------------------------------
// Schema

fn description(limit: usize) -> String {
    format!(
        "Create, update or delete skills: your procedural memory for recurring tasks. The operations apply atomically — any failure rolls every touched skill back. Ops: create (lands in the profile's skills directory or configured skills.create_dir; must precede that skill's other ops), patch (targeted old_string/new_string fix — preferred), write_file/remove_file (supporting files), delete (sole op only). Existing skills are modified wherever they live. Description: max {limit} chars, 'Use when <trigger>. <behavior>.', never the category name (the index shows it). Write lessons, not logs: imperative rule + why, no PR numbers/dates/incident narration, one rule per lesson, references/ named by topic (extend before adding). skill_view() shows format conventions."
    )
}

fn op_schema(action: &str, props: Value, required: &[&str]) -> Value {
    let mut p = Map::new();
    p.insert("name".into(), json!({"type": "string"}));
    p.insert("action".into(), json!({"type": "string", "enum": [action]}));
    if let Value::Object(m) = props {
        p.extend(m);
    }
    let mut req = vec!["name", "action"];
    req.extend_from_slice(required);
    json!({"type": "object", "additionalProperties": false, "properties": p, "required": req})
}

/// `SKILL_MANAGE_SCHEMA` with the description budget of `skills.index_desc_limit`.
pub fn schema(env: &Env) -> Value {
    let old = json!({"type": "string", "description": "Text to find (same matching semantics as the patch tool)."});
    let new =
        json!({"type": "string", "description": "Replacement; empty string deletes the match."});
    let fp = json!({"type": "string", "description": "Path RELATIVE to the skill's own directory, e.g. 'references/api.md' — no leading slash, never absolute; first segment references/, templates/, scripts/, or assets/."});
    json!({
        "name": "skill_manage",
        "description": description(get_skill_desc_limit(env)),
        "parameters": {
            "type": "object",
            "properties": {
                "operations": {
                    "type": "array",
                    "description": "Ordered ops (a single edit is a list of one); each names its target skill (lowercase, hyphens/underscores, max 64 chars). Each action is its own shape; another action's text slot is invalid.",
                    "items": {"anyOf": [
                        op_schema("create", json!({
                            "content": {"type": "string", "description": "Full SKILL.md text (YAML frontmatter + markdown body)."},
                            "category": {"type": "string", "description": "Optional category subdir (e.g. 'devops')."}}), &["content"]),
                        op_schema("patch", json!({
                            "old_string": old, "new_string": new,
                            "replace_all": {"type": "boolean", "description": "Replace all occurrences.", "default": false},
                            "file_path": {"type": "string", "description": "Optional supporting file (write_file's shape); default SKILL.md."}}), &["old_string", "new_string"]),
                        op_schema("patch", json!({
                            "content": {"type": "string", "description": "Full SKILL.md rewrite (REPLACES the whole file; last resort — read it via skill_view() first)."}}), &["content"]),
                        op_schema("write_file", json!({
                            "file_path": fp,
                            "file_content": {"type": "string", "description": "Full text of the supporting file."}}), &["file_path", "file_content"]),
                        op_schema("remove_file", json!({
                            "file_path": {"type": "string", "description": "Supporting file (write_file's shape)."}}), &["file_path"]),
                        op_schema("delete", json!({
                            "absorbed_into": {"type": "string", "description": "Curator consolidation only: umbrella skill that absorbed this one (must exist)."}}), &[]),
                    ]}
                }
            },
            "required": ["operations"]
        }
    })
}
