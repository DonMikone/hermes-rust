//! Skill metadata helpers shared by the listing, view, manage and index paths
//! (`agent/skill_utils.py`, `utils/path_safety.py`).

use hermes_core::Config;
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use crate::spec::ToolCtx;

/// Everything a skills call needs from its tool context.
#[derive(Clone)]
pub struct Env {
    pub config: Arc<Config>,
    pub home: PathBuf,
    /// Session platform for `skills.platform_disabled` / `session_platforms`; `None` on the CLI.
    pub platform: Option<String>,
    pub cwd: PathBuf,
    pub session_id: String,
    pub task_id: String,
    /// Unattended background-review fork (`skill_provenance.is_background_review`).
    pub background_review: bool,
    /// The originating tool context (session state for env passthrough); `None` in direct calls.
    pub ctx: Option<ToolCtx>,
}

impl Env {
    pub fn from_ctx(ctx: &ToolCtx) -> Env {
        Env {
            config: ctx.config.clone(),
            home: ctx.home.clone(),
            platform: session_platform(&ctx.platform),
            cwd: ctx.cwd.clone(),
            session_id: ctx.session_id.clone(),
            task_id: ctx.task_id.clone(),
            background_review: ctx.background_review,
            ctx: Some(ctx.clone()),
        }
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
    }

    /// `skills.<key>` from config.
    pub fn skills_cfg(&self, key: &str) -> Option<&Value> {
        self.config.get("skills")?.as_object()?.get(key)
    }

    /// `"foreground"` / `"background_review"`.
    pub fn origin(&self) -> &'static str {
        if self.background_review {
            "background_review"
        } else {
            "foreground"
        }
    }
}

/// Upstream leaves `HERMES_PLATFORM` unset on the local CLI, so no platform list applies there.
pub fn session_platform(p: &str) -> Option<String> {
    match p {
        "" | "cli" => None,
        other => Some(other.to_owned()),
    }
}

pub const EXCLUDED_SKILL_DIRS: &[&str] = &[
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
    ".hermes-dist",
    ".venv",
    "venv",
    "node_modules",
    "site-packages",
    "__pycache__",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];
pub const SKILL_SUPPORT_DIRS: &[&str] = &["references", "templates", "assets", "scripts"];
pub const ESSENTIAL_SKILLS: &[&str] = &["hermes-agent"];
pub const AMBIGUOUS_SKILL_PREFIX: &str = "Ambiguous skill name ";
pub const SKILL_PROMPT_DESC_LIMIT: usize = 60;
const SKILL_PROMPT_DESC_LIMIT_MAX: i64 = 1024;

pub const TIER_PROJECT: u8 = 0;
pub const TIER_LOCAL: u8 = 1;
pub const TIER_CREATE_DIR: u8 = 2;
pub const TIER_EXTERNAL: u8 = 3;

/// Python `sys.platform` of this build.
pub fn sys_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

// ---------------------------------------------------------------------------------------------
// Python value helpers

pub fn py_str(v: &Value) -> String {
    hermes_core::config::py_display(v)
}

pub fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(hermes_core::config::truthy)
}

/// Python `len()` / slicing work on code points.
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

pub fn char_prefix(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Items of a list-or-scalar condition value as Python iteration would see them.
pub fn iter_strs(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        Some(Value::String(s)) => s.chars().map(String::from).collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Frontmatter

static FM_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n---\s*\n").unwrap());

/// `parse_frontmatter`: `(frontmatter, body)`; malformed YAML falls back to `key: value` lines.
pub fn parse_frontmatter(content: &str) -> (Map<String, Value>, String) {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    if !content.starts_with("---") {
        return (Map::new(), content.to_owned());
    }
    let Some(m) = FM_END.find(&content[3..]) else {
        return (Map::new(), content.to_owned());
    };
    let yaml = &content[3..m.start() + 3];
    let body = content[m.end() + 3..].to_owned();
    let fm = match hermes_core::yaml11::parse(yaml) {
        Ok(Value::Object(map)) => map,
        Ok(_) => Map::new(),
        Err(_) => {
            let mut map = Map::new();
            for line in yaml.trim().split('\n') {
                if let Some((k, v)) = line.split_once(':') {
                    map.insert(k.trim().to_owned(), Value::String(v.trim().to_owned()));
                }
            }
            map
        }
    };
    (fm, body)
}

/// `utf-8-sig` + `errors="replace"` read.
pub fn read_skill_text(path: &Path) -> std::io::Result<String> {
    let raw = fs::read(path)?;
    let s = String::from_utf8_lossy(&raw);
    Ok(s.strip_prefix('\u{feff}').unwrap_or(&s).to_owned())
}

/// Frontmatter of a file, `{}` on any failure (`_safe_frontmatter`).
pub fn safe_frontmatter(path: &Path) -> Map<String, Value> {
    read_skill_text(path)
        .map(|t| parse_frontmatter(&t).0)
        .unwrap_or_default()
}

pub fn hermes_metadata(fm: &Map<String, Value>) -> Map<String, Value> {
    fm.get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("hermes"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub const CONDITION_KEYS: &[&str] = &[
    "fallback_for_toolsets",
    "requires_toolsets",
    "fallback_for_tools",
    "requires_tools",
    "session_platforms",
];

/// `extract_skill_conditions`: absent keys are `[]`.
pub fn extract_skill_conditions(fm: &Map<String, Value>) -> Map<String, Value> {
    let hermes = hermes_metadata(fm);
    CONDITION_KEYS
        .iter()
        .map(|k| {
            (
                (*k).to_owned(),
                hermes.get(*k).cloned().unwrap_or(Value::Array(vec![])),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Offer-time gates

pub fn skill_matches_platform_list(platforms: Option<&Value>) -> bool {
    if !truthy(platforms) {
        return true;
    }
    let items = match platforms {
        Some(Value::Array(a)) => a.clone(),
        Some(v) => vec![v.clone()],
        None => return true,
    };
    let current = sys_platform();
    items.iter().any(|p| {
        let n = py_str(p).to_lowercase().trim().to_owned();
        let mapped = match n.as_str() {
            "macos" => "darwin",
            "linux" => "linux",
            "windows" => "win32",
            other => other,
        };
        current.starts_with(mapped)
    })
}

pub fn skill_matches_platform(fm: &Map<String, Value>) -> bool {
    skill_matches_platform_list(fm.get("platforms"))
}

fn detect_environment(env: &str) -> bool {
    match env {
        // ponytail: kanban toolset is out of scope; only the dispatcher worker env marks it.
        "kanban" => {
            std::env::var_os("HERMES_KANBAN_TASK").is_some_and(|v| !v.is_empty())
                || std::env::var_os("HERMES_KANBAN_BOARD").is_some_and(|v| !v.is_empty())
        }
        "docker" => hermes_core::fsutil::in_container(),
        "s6" => Path::new("/run/s6").is_dir() || Path::new("/package/admin/s6-overlay").is_dir(),
        _ => true,
    }
}

pub fn skill_matches_environment(fm: &Map<String, Value>) -> bool {
    let envs = fm.get("environments");
    if !truthy(envs) {
        return true;
    }
    let tags: Vec<String> = match envs {
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| py_str(v).to_lowercase().trim().to_owned())
            .collect(),
        Some(v) => vec![py_str(v).to_lowercase().trim().to_owned()],
        None => vec![],
    };
    tags.iter()
        .filter(|t| !t.is_empty())
        .any(|t| detect_environment(t))
}

/// `requires_apps`: no app declarations exist in this port (plugin/app registry is out), so any
/// named app is unknown and hides the skill, as upstream does for unknown names.
pub fn skill_matches_apps(fm: &Map<String, Value>) -> bool {
    !truthy(fm.get("requires_apps"))
}

pub fn skill_visible(fm: &Map<String, Value>) -> bool {
    skill_matches_platform(fm) && skill_matches_environment(fm) && skill_matches_apps(fm)
}

// ---------------------------------------------------------------------------------------------
// Config readers

/// `parse_config_string_list`: a JSON/Python-literal list string is a list; a scalar string one name.
pub fn parse_config_string_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => {
            if s.trim().starts_with('[')
                && let Ok(Value::Array(a)) = hermes_core::yaml11::parse(s.trim())
            {
                return a.iter().map(py_str).collect();
            }
            vec![s.clone()]
        }
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        _ => Vec::new(),
    }
}

fn normalize_string_set(v: Option<&Value>, out: &mut HashSet<String>) {
    for n in parse_config_string_list(v) {
        let t = n.trim();
        if !t.is_empty() {
            out.insert(t.to_owned());
        }
    }
}

/// `get_disabled_skill_names`: global list ∪ the platform's list, minus essential skills.
pub fn get_disabled_skill_names(env: &Env) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(skills) = env.config.get("skills").and_then(Value::as_object) else {
        return out;
    };
    normalize_string_set(skills.get("disabled"), &mut out);
    if let Some(p) = &env.platform
        && let Some(pd) = skills
            .get("platform_disabled")
            .and_then(Value::as_object)
            .and_then(|m| m.get(p))
        && !pd.is_null()
    {
        normalize_string_set(Some(pd), &mut out);
    }
    for e in ESSENTIAL_SKILLS {
        out.remove(*e);
    }
    out
}

/// Python `x in container` for a config value (list membership, substring for a string).
fn py_in(name: &str, v: Option<&Value>) -> bool {
    match v {
        Some(Value::Array(a)) => a.iter().any(|i| i.as_str() == Some(name)),
        Some(Value::String(s)) => s.contains(name),
        Some(Value::Object(m)) => m.contains_key(name),
        _ => false,
    }
}

/// `skills_tool._is_skill_disabled`: any of `names` in `skills.disabled` or the platform list.
pub fn is_skill_disabled(env: &Env, names: &[&str]) -> bool {
    let skills = env.config.get("skills");
    let disabled = skills.and_then(|s| s.get("disabled"));
    let pd = env.platform.as_ref().and_then(|p| {
        skills
            .and_then(|s| s.get("platform_disabled"))
            .and_then(|m| m.get(p))
            .filter(|v| !v.is_null())
    });
    names
        .iter()
        .any(|n| (pd.is_some() && py_in(n, pd)) || py_in(n, disabled))
}

fn config_str_list(raw: Option<&Value>) -> Vec<String> {
    match raw {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                vec![]
            } else {
                vec![t.to_owned()]
            }
        }
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| py_str(v).trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

pub fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"))
}

static VAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$(\w+|\{[^}]*\})").unwrap());

/// `os.path.expanduser(os.path.expandvars(entry))`.
pub fn expand_path(entry: &str) -> PathBuf {
    let vars = VAR_RE.replace_all(entry, |c: &regex::Captures| {
        let name = c[1].trim_start_matches('{').trim_end_matches('}');
        std::env::var(name).unwrap_or_else(|_| c[0].to_owned())
    });
    let s = vars.as_ref();
    if s == "~" {
        return user_home();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return user_home().join(rest);
    }
    PathBuf::from(s)
}

/// `Path.resolve()` (non-strict).
pub fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    hermes_core::home::resolve_lenient(&abs)
}

fn home_relative(env: &Env, p: PathBuf) -> PathBuf {
    if p.is_absolute() { p } else { env.home.join(p) }
}

/// `get_external_skills_dirs`: existing, deduplicated, never the local skills dir.
pub fn get_external_skills_dirs(env: &Env) -> Vec<PathBuf> {
    let local = resolve(&env.skills_dir());
    let mut out: Vec<PathBuf> = Vec::new();
    for entry in config_str_list(env.skills_cfg("external_dirs")) {
        let p = resolve(&home_relative(env, expand_path(&entry)));
        if p == local || out.contains(&p) {
            continue;
        }
        if p.is_dir() {
            out.push(p);
        }
    }
    out
}

/// `get_skill_create_dir`: configured create dir (need not exist), `None` when unset or local.
pub fn get_skill_create_dir(env: &Env) -> Option<PathBuf> {
    let raw = env.skills_cfg("create_dir")?.as_str()?.trim().to_owned();
    if raw.is_empty() {
        return None;
    }
    let p = resolve(&home_relative(env, expand_path(&raw)));
    (p != resolve(&env.skills_dir())).then_some(p)
}

/// `display_skill_create_dir`.
pub fn display_skill_create_dir(env: &Env) -> String {
    match get_skill_create_dir(env) {
        None => format!("{}/skills/", display_hermes_home(&env.home)),
        Some(d) => {
            let home = user_home();
            match d.strip_prefix(&home) {
                Ok(rel) => format!("~/{}/", posix(rel)),
                Err(_) => format!("{}/", posix(&d)),
            }
        }
    }
}

pub fn display_hermes_home(home: &Path) -> String {
    match home.strip_prefix(user_home()) {
        Ok(rel) if !rel.as_os_str().is_empty() => format!("~/{}", posix(rel)),
        _ => posix(home),
    }
}

pub fn posix(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

/// Nearest ancestor of `start` holding `.git` (never the user's home itself).
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut cur = resolve(start);
    let home = resolve(&user_home());
    for _ in 0..64 {
        if cur.join(".git").exists() {
            return (cur != home).then_some(cur);
        }
        let parent = cur.parent()?.to_path_buf();
        if parent == cur {
            return None;
        }
        cur = parent;
    }
    None
}

fn trusted_project_dirs(env: &Env) -> HashSet<PathBuf> {
    config_str_list(env.skills_cfg("trusted_project_dirs"))
        .iter()
        .map(|e| resolve(&expand_path(e)))
        .collect()
}

fn candidate_project_skills_dirs(env: &Env, root: &Path) -> Vec<PathBuf> {
    let local = resolve(&env.skills_dir());
    [
        root.join(".hermes").join("skills"),
        root.join(".agents").join("skills"),
    ]
    .into_iter()
    .filter(|c| c.is_dir())
    .map(|c| resolve(&c))
    .filter(|c| *c != local)
    .collect()
}

fn current_project_root(env: &Env, trusted: bool) -> Option<PathBuf> {
    if env.skills_cfg("project_discovery") == Some(&Value::Bool(false)) {
        return None;
    }
    let root = find_project_root(&env.cwd)?;
    (trusted_project_dirs(env).contains(&resolve(&root)) == trusted).then_some(root)
}

pub fn get_project_skills_dirs(env: &Env) -> Vec<PathBuf> {
    current_project_root(env, true)
        .map(|r| candidate_project_skills_dirs(env, &r))
        .unwrap_or_default()
}

/// `(root, skill_count)` when cwd's project has skills but is not trusted.
pub fn get_untrusted_project_skills_root(env: &Env) -> Option<(PathBuf, usize)> {
    let root = current_project_root(env, false)?;
    let count: usize = candidate_project_skills_dirs(env, &root)
        .iter()
        .map(|d| iter_skill_index_files(d, "SKILL.md").len())
        .sum();
    (count > 0).then_some((root, count))
}

/// `get_skill_search_roots`: `(tier, dir)` in precedence order.
pub fn get_skill_search_roots(
    env: &Env,
    local: Option<&Path>,
    include_project: bool,
) -> Vec<(u8, PathBuf)> {
    let mut roots: Vec<(u8, PathBuf)> = Vec::new();
    if include_project {
        roots.extend(
            get_project_skills_dirs(env)
                .into_iter()
                .map(|d| (TIER_PROJECT, d)),
        );
    }
    roots.push((
        TIER_LOCAL,
        local
            .map(Path::to_path_buf)
            .unwrap_or_else(|| env.skills_dir()),
    ));
    if let Some(c) = get_skill_create_dir(env)
        && c.is_dir()
    {
        roots.push((TIER_CREATE_DIR, c));
    }
    roots.extend(
        get_external_skills_dirs(env)
            .into_iter()
            .map(|d| (TIER_EXTERNAL, d)),
    );
    let mut seen = HashSet::new();
    roots.retain(|(_, d)| seen.insert(d.clone()));
    roots
}

/// Local, create_dir and external dirs (no project tier).
pub fn get_all_skills_dirs(env: &Env) -> Vec<PathBuf> {
    get_skill_search_roots(env, None, false)
        .into_iter()
        .map(|(_, d)| d)
        .collect()
}

pub fn is_external_skill_path(env: &Env, path: &Path) -> bool {
    let cand = resolve(path);
    get_external_skills_dirs(env)
        .into_iter()
        .chain(get_project_skills_dirs(env))
        .any(|r| cand.starts_with(resolve(&r)))
}

// ---------------------------------------------------------------------------------------------
// Walking

pub fn is_excluded_part(part: &str) -> bool {
    EXCLUDED_SKILL_DIRS.contains(&part)
}

pub fn path_parts(p: &Path) -> Vec<String> {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// `is_skill_support_path`: under a support dir sitting directly inside a skill root.
pub fn is_skill_support_path(path: &Path) -> bool {
    let comps: Vec<Component> = path.components().collect();
    if comps.len() < 2 {
        return false;
    }
    (1..comps.len() - 1).any(|idx| {
        let part = comps[idx].as_os_str().to_string_lossy();
        SKILL_SUPPORT_DIRS.contains(&part.as_ref())
            && comps[..idx]
                .iter()
                .collect::<PathBuf>()
                .join("SKILL.md")
                .exists()
    })
}

pub fn is_excluded_skill_path(path: &Path) -> bool {
    path_parts(path).iter().any(|p| is_excluded_part(p)) || is_skill_support_path(path)
}

fn is_redirect(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

fn is_ancestor_or_same(candidate: &Path, path: &Path) -> bool {
    path.starts_with(candidate)
}

/// `iter_skill_index_files`: every `filename` under `dir` (string-sorted), pruning excluded dirs,
/// support dirs of skill roots and symlink loops; symlinked dirs are followed.
pub fn iter_skill_index_files(dir: &Path, filename: &str) -> Vec<PathBuf> {
    let mut matches: Vec<String> = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<PathBuf>)> = vec![(dir.to_path_buf(), Vec::new())];
    while let Some((root, chain)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        let mut dirs = Vec::new();
        let mut files = HashSet::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let p = e.path();
            if p.is_dir() {
                dirs.push((name, p));
            } else {
                files.insert(name);
            }
        }
        let has_skill_md = files.contains("SKILL.md");
        let mut real_root: Option<PathBuf> = None;
        for (d, child) in dirs {
            if is_excluded_part(&d) || (has_skill_md && SKILL_SUPPORT_DIRS.contains(&d.as_str())) {
                continue;
            }
            if is_redirect(&child) {
                let rr = real_root
                    .get_or_insert_with(|| fs::canonicalize(&root).unwrap_or(root.clone()))
                    .clone();
                let real_child = fs::canonicalize(&child).unwrap_or(child.clone());
                let mut check = chain.clone();
                if !check.contains(&rr) {
                    check.push(rr);
                }
                if check
                    .iter()
                    .any(|anc| is_ancestor_or_same(&real_child, anc))
                {
                    continue;
                }
                check.push(real_child);
                stack.push((child, check));
            } else {
                stack.push((child, chain.clone()));
            }
        }
        if files.contains(filename) {
            matches.push(root.join(filename).to_string_lossy().into_owned());
        }
    }
    matches.sort();
    matches.into_iter().map(PathBuf::from).collect()
}

/// Every file under `dir` (no symlinked-dir recursion), like `Path.rglob("*")` + `is_file()`.
pub fn rglob_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
    out.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    out
}

// ---------------------------------------------------------------------------------------------
// Catalog resolution

/// True only when every path is the same skill: one real file or byte-identical copies.
pub fn provably_same_skill(paths: &[&Path]) -> bool {
    let reals: HashSet<PathBuf> = paths
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or(p.to_path_buf()))
        .collect();
    if reals.len() == 1 {
        return true;
    }
    let mut digests = HashSet::new();
    for p in paths {
        match fs::read(p) {
            Ok(b) => {
                digests.insert(Sha256::digest(&b).to_vec());
            }
            Err(_) => return false,
        }
    }
    digests.len() == 1
}

pub type Rank = (bool, usize);

/// `skill_candidate_rank`: a real SKILL.md beats a flat `<name>.md`, then shallower wins.
pub fn skill_candidate_rank(skill_md: &Path, root: &Path) -> Rank {
    let not_skill = skill_md.file_name().is_none_or(|n| n != "SKILL.md");
    let depth = skill_md
        .strip_prefix(root)
        .map(|r| r.components().count())
        .unwrap_or(0);
    (not_skill, depth)
}

pub struct Candidate<'a> {
    pub tier: u8,
    pub root: &'a Path,
    pub rank: Rank,
    pub path: &'a Path,
}

/// `pick_skill_candidate`: `(winner, contenders of the winning tier)`.
pub fn pick_skill_candidate(c: &[Candidate]) -> (Option<usize>, Vec<usize>) {
    let top = c.iter().map(|x| x.tier).min().unwrap_or(0);
    let contenders: Vec<usize> = (0..c.len()).filter(|&i| c[i].tier == top).collect();
    if contenders.len() > 1
        && contenders
            .iter()
            .all(|&i| c[i].root == c[contenders[0]].root)
        && provably_same_skill(&contenders.iter().map(|&i| c[i].path).collect::<Vec<_>>())
    {
        let mut ranked = contenders.clone();
        ranked.sort_by_key(|&i| c[i].rank);
        if c[ranked[0]].rank != c[ranked[1]].rank {
            return (Some(ranked[0]), contenders);
        }
    }
    let won = (contenders.len() == 1).then(|| contenders[0]);
    (won, contenders)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Unique,
    Ambiguous,
    Shadowed,
}

pub struct Resolved {
    pub relative_path: String,
    pub status: Status,
    pub load_name: Option<String>,
}

/// One scanned skill for [`resolve_skill_catalog`].
pub struct ScanEntry<'a> {
    pub name: &'a str,
    pub tier: u8,
    pub root: &'a Path,
    /// The SKILL.md.
    pub path: &'a Path,
}

static SHADOW_CHECKED: LazyLock<Mutex<HashSet<Vec<PathBuf>>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// `resolve_skill_catalog`: status and load name of every scanned skill.
pub fn resolve_skill_catalog(entries: &[ScanEntry]) -> Vec<Resolved> {
    let rels: Vec<String> = entries
        .iter()
        .map(|e| {
            let dir = e.path.parent().unwrap_or(e.path);
            match dir.strip_prefix(e.root) {
                Ok(r) if r.as_os_str().is_empty() => ".".to_owned(),
                Ok(r) => posix(r),
                Err(_) => posix(dir),
            }
        })
        .collect();
    let mut owners: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        let dirname = e
            .path
            .parent()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let aliases: HashSet<&str> = [e.name, dirname.as_str(), rels[i].as_str()]
            .into_iter()
            .collect();
        for a in aliases {
            owners.entry(a.to_owned()).or_default().push(i);
        }
    }
    let winner: HashMap<&str, Option<usize>> = owners
        .iter()
        .map(|(alias, idxs)| {
            let cands: Vec<Candidate> = idxs
                .iter()
                .map(|&j| Candidate {
                    tier: entries[j].tier,
                    root: entries[j].root,
                    rank: skill_candidate_rank(entries[j].path, entries[j].root),
                    path: entries[j].path,
                })
                .collect();
            let (won, _) = pick_skill_candidate(&cands);
            (alias.as_str(), won.map(|w| idxs[w]))
        })
        .collect();
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let higher: Vec<usize> = owners[e.name]
                .iter()
                .copied()
                .filter(|&j| entries[j].tier < e.tier)
                .collect();
            let w = winner[e.name];
            if !higher.is_empty() || !(w.is_none() || w == Some(i)) {
                if !higher.is_empty() {
                    let mut key = vec![e.path.to_path_buf()];
                    let mut hp: Vec<PathBuf> = higher.iter().map(|&j| entries[j].path.to_path_buf()).collect();
                    hp.sort();
                    key.extend(hp);
                    if SHADOW_CHECKED.lock().unwrap().insert(key)
                        && !higher.iter().any(|&j| provably_same_skill(&[e.path, entries[j].path]))
                    {
                        tracing::warn!(
                            "Skill '{}' at {} is shadowed by a higher-precedence copy (project > local > create_dir > external_dirs)",
                            e.name,
                            e.path.display()
                        );
                    }
                }
                Resolved { relative_path: rels[i].clone(), status: Status::Shadowed, load_name: None }
            } else if w == Some(i) {
                Resolved {
                    relative_path: rels[i].clone(),
                    status: Status::Unique,
                    load_name: Some(e.name.to_owned()),
                }
            } else {
                let ln = (winner.get(rels[i].as_str()).copied().flatten() == Some(i)).then(|| rels[i].clone());
                Resolved { relative_path: rels[i].clone(), status: Status::Ambiguous, load_name: ln }
            }
        })
        .collect()
}

/// `is_disabled_entry`: by declared name or load name.
pub fn is_disabled_entry(name: &str, load_name: Option<&str>, disabled: &HashSet<String>) -> bool {
    disabled.contains(name) || load_name.is_some_and(|l| disabled.contains(l))
}

// ---------------------------------------------------------------------------------------------
// Description clipping

/// `get_skill_desc_limit`: `skills.index_desc_limit` clamped to 60..1024.
pub fn get_skill_desc_limit(env: &Env) -> usize {
    let v = match env.skills_cfg("index_desc_limit") {
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(i) => i,
            Err(_) => return SKILL_PROMPT_DESC_LIMIT,
        },
        Some(Value::Number(n)) if n.is_i64() => n.as_i64().unwrap_or(0),
        _ => return SKILL_PROMPT_DESC_LIMIT,
    };
    v.clamp(SKILL_PROMPT_DESC_LIMIT as i64, SKILL_PROMPT_DESC_LIMIT_MAX) as usize
}

pub fn normalize_skill_description(fm: &Map<String, Value>) -> String {
    match fm.get("description") {
        Some(v) if hermes_core::config::truthy(v) => py_str(v)
            .trim()
            .trim_matches(|c| c == '\'' || c == '"')
            .to_owned(),
        _ => String::new(),
    }
}

fn is_clip_trail(c: char) -> bool {
    c.is_whitespace() || ".,;:-\u{2013}\u{2014}(/".contains(c)
}

/// `clip_skill_description`: fit to `limit` at a word boundary.
pub fn clip_skill_description(desc: &str, limit: usize) -> String {
    if char_len(desc) <= limit {
        return desc.to_owned();
    }
    let head = char_prefix(desc, limit.saturating_sub(2));
    // `\s\S*$`: the last whitespace char.
    let boundary = head
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, _)| i);
    match boundary {
        None | Some(0) => format!("{}...", char_prefix(desc, limit.saturating_sub(3))),
        Some(b) => format!("{}...", head[..b].trim_end_matches(is_clip_trail)),
    }
}

pub fn extract_skill_description(fm: &Map<String, Value>, limit: usize) -> String {
    clip_skill_description(&normalize_skill_description(fm), limit)
}

// ---------------------------------------------------------------------------------------------
// Path safety

/// `has_traversal_component`.
pub fn has_traversal_component(p: &str) -> bool {
    p.split(['/', std::path::MAIN_SEPARATOR]).any(|c| c == "..")
}

/// `validate_within_dir`.
pub fn validate_within_dir(path: &Path, root: &Path) -> Option<String> {
    let (p, r) = (resolve(path), resolve(root));
    if p.starts_with(&r) {
        None
    } else {
        Some(format!(
            "Path escapes allowed directory: '{}' is not in the subpath of '{}'",
            p.display(),
            r.display()
        ))
    }
}

/// `Path.suffix`.
pub fn suffix(p: &Path) -> String {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[i..].to_owned(),
        _ => String::new(),
    }
}

/// `<home>/.hermes`-independent root shared by profiles (`get_default_hermes_root`).
pub fn default_hermes_root() -> PathBuf {
    hermes_core::home::Resolver::process().default_root()
}

/// Python `f"{n:,}"`.
pub fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}
