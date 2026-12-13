//! `skills_list` / `skill_view` (`tools/skills_tool.py` + `_setup`, `_plugin`, `_dedup`) and
//! SKILL.md preprocessing (`agent/skill_preprocessing.py`).

use hermes_core::config::truthy;
use hermes_core::pyjson::py_str;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use super::util::*;
use hermes_core::fnmatch::fnmatchcase;
use hermes_core::pyjson;

pub const MAX_NAME_LENGTH: usize = 64;
pub const MAX_DESCRIPTION_LENGTH: usize = 1024;
const INJECTION_PATTERNS: &[&str] = &[
    "ignore previous instructions",
    "ignore all previous",
    "you are now",
    "disregard your",
    "forget your instructions",
    "new instructions:",
    "system prompt:",
    "<system>",
    "]]>",
];
const SUPPORT_DIRS: &[&str] = &["references", "templates", "assets", "scripts"];
const SKILL_FILE_EXTS: &[&str] = &[".md", ".py", ".yaml", ".yml", ".json", ".tex", ".sh"];
const LOOKUP_HINT: &str = "Use a skill name or relative path within the skills directory.";
const GATEWAY_SECRET_CAPTURE_UNSUPPORTED_MESSAGE: &str = "Secure secret entry is not supported over messaging. Load this skill in the local CLI to be prompted, or add the key to ~/.hermes/.env manually.";

pub fn json(v: &Value) -> String {
    pyjson::dumps(v, pyjson::Style::UNICODE)
}

/// `_fail(error, **extra)`.
pub fn fail(error: &str, extra: Vec<(&str, Value)>) -> String {
    let mut m = Map::new();
    m.insert("success".into(), Value::Bool(false));
    m.insert("error".into(), Value::String(error.to_owned()));
    for (k, v) in extra {
        m.insert(k.to_owned(), v);
    }
    json(&Value::Object(m))
}

fn truncate_description(v: Value) -> Value {
    match v {
        Value::String(s) if char_len(&s) > MAX_DESCRIPTION_LENGTH => Value::String(format!(
            "{}...",
            char_prefix(&s, MAX_DESCRIPTION_LENGTH - 3)
        )),
        other => other,
    }
}

/// Active profile's skills dir.
pub fn skill_search_dirs(env: &Env) -> (Vec<(u8, PathBuf)>, PathBuf) {
    let active = env.skills_dir();
    let roots = get_skill_search_roots(env, Some(&active), true)
        .into_iter()
        .filter(|(t, d)| *t != TIER_LOCAL || d.exists())
        .collect();
    (roots, active)
}

fn get_category_from_path(env: &Env, skill_md: &Path) -> Option<String> {
    std::iter::once(env.skills_dir())
        .chain(get_external_skills_dirs(env))
        .find_map(|d| {
            let rel = skill_md.strip_prefix(&d).ok()?;
            let parts = path_parts(rel);
            (parts.len() >= 3).then(|| parts[0].clone())
        })
}

/// One resolved catalog row (`_skill_catalog`).
#[derive(Clone, Debug)]
pub struct CatalogRow {
    pub name: String,
    pub description: Value,
    pub category: Option<String>,
    pub tier: u8,
    pub root: PathBuf,
    pub path: PathBuf,
    pub status: Status,
    pub load_name: Option<String>,
}

/// Every scanned skill resolved against the shared precedence order.
// ponytail: rescans per call; upstream's 30 s signature cache is a latency optimisation only.
pub fn skill_catalog(env: &Env, skip_disabled: bool, include_hidden: bool) -> Vec<CatalogRow> {
    let disabled = if skip_disabled {
        HashSet::new()
    } else {
        get_disabled_skill_names(env)
    };
    let (roots, _) = skill_search_dirs(env);
    let mut scanned: Vec<(CatalogRow, bool)> = Vec::new();
    for (tier, dir) in &roots {
        let files = if *tier == TIER_PROJECT {
            super::guard::iter_project_skill_files(env, dir)
        } else {
            iter_skill_index_files(dir, "SKILL.md")
        };
        for skill_md in files {
            if path_parts(&skill_md).iter().any(|p| is_excluded_part(p)) {
                continue;
            }
            let Ok(text) = read_skill_text(&skill_md) else {
                continue;
            };
            let (fm, body) = parse_frontmatter(char_prefix(&text, 4000));
            let mut description = fm
                .get("description")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            if !hermes_core::config::truthy(&description)
                && let Some(line) = body
                    .trim()
                    .split('\n')
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with('#'))
            {
                description = Value::String(line.to_owned());
            }
            let name = match fm.get("name") {
                None => skill_md
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => continue, // non-string name: upstream's slice raises, the skill is skipped
            };
            let row = CatalogRow {
                name: char_prefix(&name, MAX_NAME_LENGTH).to_owned(),
                description: truncate_description(description),
                category: get_category_from_path(env, &skill_md),
                tier: *tier,
                root: dir.clone(),
                path: skill_md,
                status: Status::Unique,
                load_name: None,
            };
            scanned.push((row, skill_visible(&fm)));
        }
    }
    let resolved = resolve_skill_catalog(
        &scanned
            .iter()
            .map(|(r, _)| ScanEntry {
                name: &r.name,
                tier: r.tier,
                root: &r.root,
                path: &r.path,
            })
            .collect::<Vec<_>>(),
    );
    scanned
        .into_iter()
        .zip(resolved)
        .filter_map(|((mut row, visible), res)| {
            row.status = res.status;
            row.load_name = res.load_name;
            ((visible || include_hidden)
                && !is_disabled_entry(&row.name, row.load_name.as_deref(), &disabled))
            .then_some(row)
        })
        .collect()
}

/// `find_all_skills` + `sort_skills`: `(name, description, category)` of loadable skills.
pub fn find_all_skills(env: &Env, skip_disabled: bool) -> Vec<Value> {
    let mut rows: Vec<(String, Value, Option<String>)> = skill_catalog(env, skip_disabled, false)
        .into_iter()
        .filter_map(|r| Some((r.load_name?, r.description, r.category)))
        .collect();
    rows.sort_by(|a, b| {
        (a.2.as_deref().unwrap_or(""), &a.0).cmp(&(b.2.as_deref().unwrap_or(""), &b.0))
    });
    rows.into_iter()
        .map(|(n, d, c)| json!({"name": n, "description": d, "category": c}))
        .collect()
}

/// `skills_list`.
pub fn skills_list(env: &Env, category: Option<&str>) -> String {
    let _ = fs::create_dir_all(env.skills_dir());
    let mut all = find_all_skills(env, false);
    if all.is_empty() {
        return json(&json!({"success": true, "skills": [], "categories": [],
            "message": "No skills found in skills/ directory."}));
    }
    if let Some(c) = category.filter(|c| !c.is_empty()) {
        all.retain(|s| s["category"].as_str() == Some(c));
    }
    let mut cats: Vec<String> = all
        .iter()
        .filter_map(|s| {
            s["category"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    cats.sort();
    json(
        &json!({"success": true, "skills": all, "categories": cats, "count": all.len(),
        "hint": "Use skill_view(name) to see full content, tags, and linked files"}),
    )
}

/// `skill_lookup_path_error`.
pub fn skill_lookup_path_error(name: &str) -> Option<String> {
    let c = name.trim();
    let b = c.as_bytes();
    let drive = b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic();
    let unc = c.starts_with("\\\\") || (c.starts_with("//") && c.len() > 2);
    if c.starts_with('/') || drive || unc {
        return Some("Skill name must be a relative path within the skills directory.".into());
    }
    if c.split(['/', '\\']).any(|p| p == "..") {
        return Some("Skill name cannot contain '..' path traversal components.".into());
    }
    None
}

fn is_package_owned_markdown(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<_> = rel.components().collect();
    (1..parts.len()).any(|d| {
        root.join(parts[..d].iter().collect::<PathBuf>())
            .join("SKILL.md")
            .is_file()
    })
}

/// `_collect_skill_candidates`: every `(skill_dir, skill_md)` for `name`, deduped by real path.
fn collect_skill_candidates(
    name: &str,
    local_category_name: Option<&str>,
    dirs: &[PathBuf],
) -> Vec<(Option<PathBuf>, PathBuf)> {
    let mut out: Vec<(Option<PathBuf>, PathBuf)> = Vec::new();
    let mut seen = HashSet::new();
    let mut record = |sd: Option<PathBuf>, smd: PathBuf, out: &mut Vec<_>| {
        if seen.insert(fs::canonicalize(&smd).unwrap_or(smd.clone())) {
            out.push((sd, smd));
        }
    };
    for dir in dirs {
        for direct in [Some(name), local_category_name].into_iter().flatten() {
            let dp = dir.join(direct);
            let flat = dp.with_extension("md");
            if !is_skill_support_path(&dp) && dp.is_dir() && dp.join("SKILL.md").exists() {
                record(Some(dp.clone()), dp.join("SKILL.md"), &mut out);
            } else if flat.exists()
                && !is_skill_support_path(&flat)
                && !is_package_owned_markdown(&flat, dir)
            {
                record(None, flat, &mut out);
            }
        }
        for found in iter_skill_index_files(dir, "SKILL.md") {
            let parent = found.parent().unwrap_or(dir).to_path_buf();
            if parent.file_name().is_some_and(|n| n == name)
                || safe_frontmatter(&found).get("name").and_then(Value::as_str) == Some(name)
            {
                record(Some(parent), found, &mut out);
            }
        }
        let flat_name = format!("{name}.md");
        for f in rglob_files(dir) {
            if f.file_name()
                .is_some_and(|n| n.to_string_lossy() == flat_name)
                && flat_name != "SKILL.md"
                && !is_skill_support_path(&f)
                && !is_package_owned_markdown(&f, dir)
            {
                record(None, f, &mut out);
            }
        }
    }
    out
}

const LINKED_FILE_SPECS: &[(&str, &[&str], bool, bool)] = &[
    ("references", &["*.md"], false, false),
    (
        "templates",
        &["*.md", "*.py", "*.yaml", "*.yml", "*.json", "*.tex", "*.sh"],
        true,
        false,
    ),
    ("assets", &["*"], true, true),
    (
        "scripts",
        &["*.py", "*.sh", "*.bash", "*.js", "*.ts", "*.rb"],
        false,
        false,
    ),
];

fn list_entries(dir: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if recursive && e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    out
}

/// `_skill_linked_files`.
pub fn skill_linked_files(skill_dir: Option<&Path>) -> Map<String, Value> {
    let mut files = Map::new();
    let Some(sd) = skill_dir else { return files };
    for (sub, globs, recursive, files_only) in LINKED_FILE_SPECS {
        let base = sd.join(sub);
        if !base.exists() {
            continue;
        }
        let entries = list_entries(&base, *recursive);
        let mut found = Vec::new();
        for g in *globs {
            for f in &entries {
                let n = f
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if !n.starts_with('.') && fnmatchcase(&n, g) && (!files_only || f.is_file()) {
                    found.push(Value::String(posix(f.strip_prefix(sd).unwrap_or(f))));
                }
            }
        }
        if !found.is_empty() {
            files.insert((*sub).into(), Value::Array(found));
        }
    }
    files
}

fn available_skill_files(skill_dir: &Path) -> Map<String, Value> {
    let mut groups: HashMap<&str, Vec<Value>> = HashMap::new();
    for f in rglob_files(skill_dir) {
        if f.file_name().is_some_and(|n| n == "SKILL.md") {
            continue;
        }
        let rel = posix(f.strip_prefix(skill_dir).unwrap_or(&f));
        let top = rel.split_once('/').map(|(t, _)| t);
        let support = top.and_then(|t| SUPPORT_DIRS.iter().find(|s| **s == t).copied());
        if support.is_some() || SKILL_FILE_EXTS.contains(&suffix(&f).as_str()) {
            groups
                .entry(support.unwrap_or("other"))
                .or_default()
                .push(Value::String(rel));
        }
    }
    SUPPORT_DIRS
        .iter()
        .chain(std::iter::once(&"other"))
        .filter_map(|k| groups.remove(k).map(|v| ((*k).to_owned(), Value::Array(v))))
        .collect()
}

/// `_serve_skill_file` (local skills: available-files listing, read marks).
fn serve_skill_file(env: &Env, root: &Path, file_path: &str, label: &str) -> String {
    let hint = || {
        vec![(
            "hint",
            Value::String("Use a relative path within the skill directory".into()),
        )]
    };
    if has_traversal_component(file_path) {
        return fail("Path traversal ('..') is not allowed.", hint());
    }
    let target = root.join(file_path);
    if let Some(e) = validate_within_dir(&target, root) {
        return fail(&e, hint());
    }
    if !target.is_file() {
        return fail(
            &format!("File '{file_path}' not found in skill '{label}'."),
            vec![
                (
                    "available_files",
                    Value::Object(available_skill_files(root)),
                ),
                (
                    "hint",
                    Value::String("Use one of the available file paths listed above".into()),
                ),
            ],
        );
    }
    let content = match read_skill_text(&target) {
        Ok(c) => c,
        Err(e) => return fail(&e.to_string(), vec![]),
    };
    super::manage::mark_background_review_read(env, &target);
    json(
        &json!({"success": true, "name": label, "file": file_path, "content": content,
        "file_type": suffix(&target)}),
    )
}

fn owning_search_dir<'a>(skill_md: &Path, dirs: &'a [PathBuf]) -> Option<&'a PathBuf> {
    dirs.iter()
        .filter(|d| skill_md.starts_with(d))
        .max_by_key(|d| d.components().count())
}

fn owned_relative(skill_dir: Option<&Path>, skill_md: &Path, dirs: &[PathBuf]) -> String {
    let target = skill_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| skill_md.with_extension(""));
    match owning_search_dir(skill_md, dirs) {
        Some(root) => posix(target.strip_prefix(root).unwrap_or(&target)),
        None => target.to_string_lossy().into_owned(),
    }
}

/// `locate_skill`: `Err(error_json)` or `(skill_dir, skill_md)`.
pub fn locate_skill(
    env: &Env,
    name: &str,
    local_category_name: Option<&str>,
    roots: &[(u8, PathBuf)],
) -> Result<(Option<PathBuf>, PathBuf), String> {
    let dirs: Vec<PathBuf> = roots.iter().map(|(_, d)| d.clone()).collect();
    if dirs.is_empty() {
        return Err(fail(
            "Skills directory does not exist yet. It will be created on first install.",
            vec![],
        ));
    }
    let mut cands = collect_skill_candidates(name, local_category_name, &dirs);
    let tier_of = |d: &Path| {
        roots
            .iter()
            .find(|(_, r)| r == d)
            .map(|(t, _)| *t)
            .unwrap_or(TIER_EXTERNAL)
    };
    if cands.len() > 1 {
        let owned: Vec<PathBuf> = cands
            .iter()
            .map(|(_, smd)| owning_search_dir(smd, &dirs).cloned().unwrap_or_default())
            .collect();
        let cv: Vec<Candidate> = cands
            .iter()
            .zip(&owned)
            .map(|((_, smd), root)| Candidate {
                tier: tier_of(root),
                root,
                rank: skill_candidate_rank(smd, root),
                path: smd,
            })
            .collect();
        let (won, contenders) = pick_skill_candidate(&cv);
        drop(cv);
        cands = match won {
            Some(w) => vec![cands.swap_remove(w)],
            None => contenders.iter().map(|&i| cands[i].clone()).collect(),
        };
    }
    if cands.len() > 1 {
        let paths: Vec<Value> = cands
            .iter()
            .map(|(_, s)| Value::String(s.to_string_lossy().into_owned()))
            .collect();
        let mut load_names: Vec<String> = cands
            .iter()
            .map(|(sd, smd)| owned_relative(sd.as_deref(), smd, &dirs))
            .filter(|n| n != name)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        load_names.sort();
        let use_one = if load_names.is_empty() {
            String::new()
        } else {
            format!("use one of {}. ", load_names.join(", "))
        };
        return Err(fail(
            &format!(
                "{AMBIGUOUS_SKILL_PREFIX}'{name}': {use_one}{} different skills share this name in the same skills directory tier; refusing to guess.",
                cands.len()
            ),
            vec![
                ("matches", Value::Array(paths)),
                ("load_names", json!(load_names)),
                ("hint", Value::String("Pass the exact relative path instead of the bare name, or rename one of the colliding skills so each name is unique.".into())),
            ],
        ));
    }
    if let Some((_, smd)) = cands.first()
        && owning_search_dir(smd, &dirs).is_some_and(|r| tier_of(r) == TIER_PROJECT)
        && super::guard::is_quarantined_project_skill(env, smd)
    {
        return Err(fail(
            &format!("Project skill '{name}' is quarantined: the security scan flagged its content as dangerous. It will not load until the repo's skill content changes and passes a re-scan."),
            vec![("hint", Value::String("Inspect the skill in the repo checkout, or untrust the repo with `hermes skills untrust`.".into()))],
        ));
    }
    match cands.into_iter().next() {
        Some((sd, smd)) if smd.exists() => Ok((sd, smd)),
        _ => {
            let available: Vec<Value> = find_all_skills(env, false)
                .into_iter()
                .take(20)
                .map(|s| s["name"].clone())
                .collect();
            Err(fail(
                &format!("Skill '{name}' not found."),
                vec![
                    ("available_skills", Value::Array(available)),
                    (
                        "hint",
                        Value::String("Use skills_list to see all available skills".into()),
                    ),
                ],
            ))
        }
    }
}

fn parse_tags(v: Option<&Value>) -> Vec<String> {
    match v {
        None => vec![],
        Some(v) if !hermes_core::config::truthy(v) => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .filter(|t| hermes_core::config::truthy(t))
            .map(|t| py_str(t).trim().to_owned())
            .collect(),
        Some(v) => {
            let s = py_str(v);
            let mut s = s.trim();
            if s.starts_with('[') && s.ends_with(']') {
                s = &s[1..s.len() - 1];
            }
            s.split(',')
                .filter(|t| !t.trim().is_empty())
                .map(|t| t.trim().trim_matches(|c| c == '"' || c == '\'').to_owned())
                .collect()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Readiness

static ENV_VAR_NAME: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());

fn clean_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn as_dict_list(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(o @ Value::Object(_)) => vec![o.clone()],
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    }
}

fn or_value<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    a.filter(|v| hermes_core::config::truthy(v)).or(b)
}

/// `_get_required_environment_variables`.
pub fn get_required_environment_variables(fm: &Map<String, Value>) -> Vec<Map<String, Value>> {
    let setup = fm
        .get("setup")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let setup_help = clean_str(setup.get("help"));
    let legacy: Vec<Value> = match fm
        .get("prerequisites")
        .and_then(Value::as_object)
        .and_then(|p| p.get("env_vars"))
    {
        Some(Value::String(s)) if !s.is_empty() => vec![Value::String(s.clone())],
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    let mut entries: Vec<Map<String, Value>> =
        as_dict_list(fm.get("required_environment_variables"))
            .into_iter()
            .filter_map(|i| match i {
                Value::String(s) => Some(Map::from_iter([("name".to_owned(), Value::String(s))])),
                Value::Object(m) => Some(m),
                _ => None,
            })
            .collect();
    for i in as_dict_list(setup.get("collect_secrets")) {
        let Value::Object(i) = i else { continue };
        let url = py_str(
            or_value(i.get("provider_url"), i.get("url")).unwrap_or(&Value::String(String::new())),
        );
        let url = url.trim();
        let mut m = Map::new();
        m.insert(
            "name".into(),
            i.get("env_var").cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "prompt".into(),
            i.get("prompt").cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "url".into(),
            if url.is_empty() {
                Value::Null
            } else {
                Value::String(url.to_owned())
            },
        );
        entries.push(m);
    }
    for v in legacy {
        if !py_str(&v).trim().is_empty() {
            entries.push(Map::from_iter([(
                "name".to_owned(),
                Value::String(py_str(&v)),
            )]));
        }
    }
    let mut out: Vec<Map<String, Value>> = Vec::new();
    for e in entries {
        let name_v = or_value(e.get("name"), e.get("env_var"));
        let name = name_v
            .filter(|v| hermes_core::config::truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let name = name.trim().to_owned();
        if name.is_empty()
            || out.iter().any(|o| o["name"] == name.as_str())
            || !ENV_VAR_NAME.is_match(&name)
        {
            continue;
        }
        let prompt = match e.get("prompt").filter(|v| hermes_core::config::truthy(v)) {
            Some(p) => py_str(p).trim().to_owned(),
            None => format!("Enter value for {name}"),
        };
        let mut n = Map::new();
        n.insert("name".into(), Value::String(name.clone()));
        n.insert("prompt".into(), Value::String(prompt));
        let help = or_value(
            or_value(or_value(e.get("help"), e.get("provider_url")), e.get("url")),
            None,
        )
        .and_then(|v| clean_str(Some(v)))
        .or_else(|| setup_help.clone());
        if let Some(h) = help {
            n.insert("help".into(), Value::String(h));
        }
        if let Some(r) = clean_str(e.get("required_for")) {
            n.insert("required_for".into(), Value::String(r));
        }
        if e.get("optional").is_some_and(truthy) {
            n.insert("optional".into(), Value::Bool(true));
        }
        out.push(n);
    }
    out
}

fn load_env_snapshot(env: &Env) -> HashMap<String, String> {
    hermes_core::dotenv::read_file_raw(&env.home.join(".env"))
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, v.unwrap_or_default()))
        .collect()
}

fn is_env_var_persisted(name: &str, snap: &HashMap<String, String>) -> bool {
    match snap.get(name) {
        Some(v) => !v.is_empty(),
        None => std::env::var(name).is_ok_and(|v| !v.is_empty()),
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `_skill_readiness`: `(fields, extras)` in result key order.
fn skill_readiness(env: &Env, fm: &Map<String, Value>) -> (Map<String, Value>, Map<String, Value>) {
    let required = get_required_environment_variables(fm);
    let backend = std::env::var("TERMINAL_ENV")
        .ok()
        .or_else(|| env.config.get_str("terminal.backend").map(str::to_owned))
        .unwrap_or_else(|| "local".into())
        .trim()
        .to_lowercase();
    let snap = load_env_snapshot(env);
    let missing: Vec<String> = required
        .iter()
        .filter(|e| !e.get("optional").is_some_and(truthy))
        .map(|e| e["name"].as_str().unwrap_or("").to_owned())
        .filter(|n| !is_env_var_persisted(n, &snap))
        .collect();
    // ponytail: no secret-capture callback in this port; the CLI reports missing vars, messaging
    // surfaces get the upstream "unsupported" hint.
    let (gw_session, interactive) = env
        .ctx
        .as_ref()
        .map_or((false, false), |c| (c.gateway_session, c.interactive));
    let gateway = !missing.is_empty()
        && (gw_session || env_flag("HERMES_GATEWAY_SESSION") || env.platform.is_some())
        && !(interactive || env_flag("HERMES_INTERACTIVE"));
    let remaining: Vec<String> = required
        .iter()
        .filter(|e| !e.get("optional").is_some_and(truthy))
        .map(|e| e["name"].as_str().unwrap_or("").to_owned())
        .filter(|n| missing.contains(n) || !is_env_var_persisted(n, &snap))
        .collect();
    let mut setup_needed = !remaining.is_empty();
    let available: Vec<String> = required
        .iter()
        .map(|e| e["name"].as_str().unwrap_or("").to_owned())
        .filter(|n| !remaining.contains(n))
        .collect();
    let mut refused: Vec<String> = Vec::new();
    if !available.is_empty()
        && let Some(ctx) = &env.ctx
    {
        refused = crate::env_passthrough::register_env_passthrough(&ctx.state, &available);
    }
    let mut missing_cred: Vec<String> = Vec::new();
    if let Some(Value::Array(a)) = fm.get("required_credential_files")
        && !a.is_empty()
        && let Some(ctx) = &env.ctx
    {
        missing_cred = crate::credential_files::register_credential_files(
            &ctx.state,
            &Value::Array(a.clone()),
            &env.home,
        );
        setup_needed = setup_needed || !missing_cred.is_empty();
    }
    let status = if setup_needed {
        "setup_needed"
    } else {
        "available"
    };
    let mut fields = Map::new();
    fields.insert("required_environment_variables".into(), json!(required));
    fields.insert("required_commands".into(), json!([]));
    fields.insert(
        "missing_required_environment_variables".into(),
        json!(remaining),
    );
    fields.insert("missing_credential_files".into(), json!(missing_cred));
    fields.insert("missing_required_commands".into(), json!([]));
    fields.insert("setup_needed".into(), Value::Bool(setup_needed));
    fields.insert("setup_skipped".into(), Value::Bool(false));
    fields.insert("readiness_status".into(), Value::String(status.into()));
    let mut extras = Map::new();
    let setup_help = required
        .iter()
        .find_map(|e| e.get("help").and_then(Value::as_str).map(str::to_owned));
    if let Some(h) = &setup_help {
        extras.insert("setup_help".into(), Value::String(h.clone()));
    }
    if gateway {
        extras.insert(
            "gateway_setup_hint".into(),
            Value::String(GATEWAY_SECRET_CAPTURE_UNSUPPORTED_MESSAGE.into()),
        );
    }
    if !refused.is_empty() {
        extras.insert(
            "env_passthrough_refused".into(),
            Value::String(format!(
                "{} is a Hermes-managed credential and is never passed to the terminal or execute_code; commands in this skill that need it will not see it.",
                refused.join(", ")
            )),
        );
    }
    if setup_needed {
        let items: Vec<String> = remaining
            .iter()
            .map(|n| format!("env ${n}"))
            .chain(missing_cred.iter().map(|p| format!("file {p}")))
            .collect();
        let mut note = format!(
            "Setup needed before using this skill: missing {}.",
            if items.is_empty() {
                "required prerequisites".to_owned()
            } else {
                items.join(", ")
            }
        );
        if let Some(h) = &setup_help {
            note = format!("{note} {h}");
        }
        if matches!(
            backend.as_str(),
            "docker" | "modal" | "ssh" | "daytona" | "vercel_sandbox"
        ) {
            note = format!(
                "{note} {}-backed skills need these requirements available inside the remote environment as well.",
                backend.to_uppercase()
            );
        }
        extras.insert("setup_note".into(), Value::String(note));
    }
    (fields, extras)
}

// ---------------------------------------------------------------------------------------------
// Preprocessing

static TEMPLATE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\$\{(HERMES_SKILL_DIR|HERMES_SESSION_ID)\}").unwrap());
static INLINE_SHELL_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"!`([^`\n]+)`").unwrap());
const INLINE_SHELL_MAX_OUTPUT: usize = 4000;

/// `agent.compression_marker.elide`.
pub fn elide(text: &str, limit: usize) -> String {
    let total = char_len(text);
    if total <= limit {
        return text.to_owned();
    }
    let marker = |o: usize| {
        format!(
            "⟪HERMES-CONTEXT-COMPRESSION: {} of {} chars omitted here by Hermes's context compressor.⟫",
            hermes_core::group_thousands(o),
            hermes_core::group_thousands(total)
        )
    };
    let head_len = limit as i64 - char_len(&marker(total)) as i64;
    if head_len <= 0 {
        return marker(total);
    }
    let kept = char_prefix(text, head_len as usize).trim_end();
    format!("{kept}{}", marker(total - char_len(kept)))
}

fn run_inline_shell(command: &str, cwd: Option<&Path>, timeout: u64) -> String {
    let mut cmd = std::process::Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null());
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return "[inline-shell error: bash not found]".into();
        }
        Err(e) => return format!("[inline-shell error: {e}]"),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(std::time::Duration::from_secs(timeout.max(1))) {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return format!("[inline-shell error: {e}]"),
        Err(_) => {
            #[cfg(unix)]
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
            #[cfg(not(unix))]
            let _ = pid;
            return format!("[inline-shell timeout after {timeout}s: {command}]");
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut output = stdout.trim_end_matches('\n');
    if output.is_empty() {
        output = stderr.trim_end_matches('\n');
    }
    if !out.status.success() && output.is_empty() {
        return format!(
            "[inline-shell exit {} with no output: {command}]",
            out.status.code().unwrap_or(-1)
        );
    }
    elide(output, INLINE_SHELL_MAX_OUTPUT)
}

/// `_is_community_hub_skill`: a hub install with community trust never auto-runs inline shell.
fn is_community_hub_skill(env: &Env, skill_dir: Option<&Path>) -> bool {
    let Some(sd) = skill_dir else { return false };
    let target = resolve(sd);
    let mut locks: Vec<(PathBuf, PathBuf)> = vec![(
        env.skills_dir().join(".hub").join("lock.json"),
        resolve(&env.skills_dir()),
    )];
    for root in target.ancestors().skip(1) {
        if root.file_name().is_some_and(|n| n == "skills") && root.join(".hub/lock.json").is_file()
        {
            locks.push((root.join(".hub/lock.json"), root.to_path_buf()));
        }
    }
    for (lock, root) in locks {
        if !(target.starts_with(&root) && lock.is_file()) {
            continue;
        }
        let parsed = fs::read(&lock)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("installed").and_then(Value::as_object).cloned());
        let Some(installed) = parsed else { return true };
        for e in installed.values().filter_map(Value::as_object) {
            let rel = e.get("install_path").and_then(Value::as_str).unwrap_or("");
            if e.get("trust_level").and_then(Value::as_str) == Some("community")
                && !rel.is_empty()
                && target.starts_with(resolve(&root.join(rel)))
            {
                return true;
            }
        }
    }
    false
}

/// `preprocess_skill_content`.
pub fn preprocess_skill_content(
    env: &Env,
    content: &str,
    skill_dir: Option<&Path>,
    session_id: &str,
) -> String {
    if content.is_empty() {
        return String::new();
    }
    let cfg = env.config.get("skills").and_then(Value::as_object);
    let get = |k: &str| cfg.and_then(|c| c.get(k));
    let mut out = content.to_owned();
    if get("template_vars").is_none_or(hermes_core::config::truthy) {
        out = TEMPLATE_RE
            .replace_all(&out, |c: &regex::Captures| {
                let v = match &c[1] {
                    "HERMES_SKILL_DIR" => skill_dir.map(|d| d.to_string_lossy().into_owned()),
                    _ => (!session_id.is_empty()).then(|| session_id.to_owned()),
                };
                v.unwrap_or_else(|| c[0].to_owned())
            })
            .into_owned();
    }
    if get("inline_shell").is_some_and(truthy)
        && !is_community_hub_skill(env, skill_dir)
        && out.contains("!`")
    {
        let timeout = get("inline_shell_timeout")
            .and_then(Value::as_u64)
            .filter(|t| *t > 0)
            .unwrap_or(10);
        out = INLINE_SHELL_RE
            .replace_all(&out, |c: &regex::Captures| {
                let cmd = c[1].trim();
                if cmd.is_empty() {
                    String::new()
                } else {
                    run_inline_shell(cmd, skill_dir, timeout)
                }
            })
            .into_owned();
    }
    out
}

// ---------------------------------------------------------------------------------------------
// skill_view

/// `skill_view(name, file_path, task_id, preprocess)`.
pub fn skill_view(env: &Env, name: &str, file_path: Option<&str>, preprocess: bool) -> String {
    if let Some(e) = skill_lookup_path_error(name) {
        return fail(&e, vec![("hint", Value::String(LOOKUP_HINT.into()))]);
    }
    let mut local_category_name: Option<String> = None;
    if name.contains(':') {
        // ponytail: plugin skills are out (no plugin system); an unknown namespace falls through.
        let (mut ns, mut bare) = name.split_once(':').unwrap_or(("", name));
        let mut qualified = name;
        if ns == "plugin" && bare.contains(':') {
            qualified = bare;
            (ns, bare) = bare.split_once(':').unwrap_or(("", bare));
        }
        if ns.is_empty()
            || !ns
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return fail(
                &format!(
                    "Invalid namespace '{ns}' in '{qualified}'. Namespaces must match [a-zA-Z0-9_-]+."
                ),
                vec![],
            );
        }
        local_category_name = (!bare.is_empty()).then(|| format!("{ns}/{bare}"));
    }
    if let Some(l) = &local_category_name
        && let Some(e) = skill_lookup_path_error(l)
    {
        return fail(&e, vec![("hint", Value::String(LOOKUP_HINT.into()))]);
    }
    let (roots, active) = skill_search_dirs(env);
    let dirs: Vec<PathBuf> = roots.iter().map(|(_, d)| d.clone()).collect();
    let (skill_dir, skill_md) =
        match locate_skill(env, name, local_category_name.as_deref(), &roots) {
            Ok(x) => x,
            Err(e) => return e,
        };
    let content = match read_skill_text(&skill_md) {
        Ok(c) => c,
        Err(e) => return fail(&format!("Failed to read skill '{name}': {e}"), vec![]),
    };
    log_security_warnings(name, &skill_md, &content, &dirs, &active);
    let fm = parse_frontmatter(&content).0;
    if !skill_matches_platform(&fm) {
        return fail(
            &format!("Skill '{name}' is not supported on this platform."),
            vec![("readiness_status", Value::String("unsupported".into()))],
        );
    }
    let dir_name = skill_md
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let resolved_name = fm.get("name").map(py_str).unwrap_or(dir_name);
    let rel = owned_relative(skill_dir.as_deref(), &skill_md, &dirs);
    if is_skill_disabled(env, &[&resolved_name, &rel])
        && (is_skill_disabled(env, &[&resolved_name])
            || skill_catalog(env, true, true)
                .iter()
                .any(|e| e.path == skill_md && e.load_name.as_deref() == Some(rel.as_str())))
    {
        return fail(
            &format!(
                "Skill '{resolved_name}' is disabled. Enable it with `hermes skills` or inspect the files directly on disk."
            ),
            vec![],
        );
    }
    if let (Some(fp), Some(sd)) = (file_path.filter(|f| !f.is_empty()), &skill_dir) {
        return serve_skill_file(env, sd, fp, name);
    }
    let metadata = fm.get("metadata");
    let hermes_meta = metadata
        .and_then(Value::as_object)
        .and_then(|m| m.get("hermes"))
        .and_then(Value::as_object);
    let pick = |k: &str| {
        let h = hermes_meta
            .and_then(|m| m.get(k))
            .filter(|v| hermes_core::config::truthy(v));
        parse_tags(h.or(fm.get(k)))
    };
    let (tags, related) = (pick("tags"), pick("related_skills"));
    let linked = skill_linked_files(skill_dir.as_deref());
    let rel_path = match skill_md.strip_prefix(&active) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => match skill_md.parent().and_then(Path::parent) {
            Some(pp) => skill_md
                .strip_prefix(pp)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_default(),
            None => skill_md
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        },
    };
    let skill_name = match fm.get("name") {
        Some(v) => v.clone(),
        None => Value::String(match &skill_dir {
            Some(d) => d
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            None => skill_md
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }),
    };
    let (readiness, extras) = skill_readiness(env, &fm);
    let rendered = if preprocess {
        preprocess_skill_content(env, &content, skill_dir.as_deref(), &env.task_id)
    } else {
        content
    };
    // ponytail: `deps:` (upstream pm package manager) is out of scope; declared deps are not installed.
    let mut r = Map::new();
    r.insert("success".into(), Value::Bool(true));
    r.insert("name".into(), skill_name);
    r.insert(
        "description".into(),
        fm.get("description")
            .cloned()
            .unwrap_or(Value::String(String::new())),
    );
    r.insert("tags".into(), json!(tags));
    r.insert("related_skills".into(), json!(related));
    r.insert("content".into(), Value::String(rendered));
    r.insert("path".into(), Value::String(rel_path));
    r.insert(
        "skill_dir".into(),
        skill_dir
            .as_ref()
            .map(|d| Value::String(d.to_string_lossy().into_owned()))
            .unwrap_or(Value::Null),
    );
    let has_linked = !linked.is_empty();
    r.insert(
        "linked_files".into(),
        if has_linked {
            Value::Object(linked)
        } else {
            Value::Null
        },
    );
    r.insert(
        "usage_hint".into(),
        if has_linked {
            Value::String("To view linked files, call skill_view(name, file_path) where file_path is e.g. 'references/api.md' or 'assets/config.yaml'".into())
        } else {
            Value::Null
        },
    );
    r.extend(readiness);
    r.extend(extras);
    super::manage::mark_background_review_read(env, &skill_md);
    if let Some(c) = fm
        .get("compatibility")
        .filter(|v| hermes_core::config::truthy(v))
    {
        r.insert("compatibility".into(), c.clone());
    }
    if let Some(m @ Value::Object(_)) = metadata {
        r.insert("metadata".into(), m.clone());
    }
    json(&Value::Object(r))
}

fn log_security_warnings(
    name: &str,
    skill_md: &Path,
    content: &str,
    dirs: &[PathBuf],
    active: &Path,
) {
    let trusted: Vec<PathBuf> = std::iter::once(resolve(active))
        .chain(dirs.iter().map(|d| resolve(d)))
        .collect();
    let real = resolve(skill_md);
    let mut warnings = Vec::new();
    if !trusted.iter().any(|d| real.starts_with(d)) {
        warnings.push(format!(
            "skill file is outside the trusted skills directory (~/.hermes/skills/): {}",
            skill_md.display()
        ));
    }
    let lower = content.to_lowercase();
    if INJECTION_PATTERNS.iter().any(|p| lower.contains(p)) {
        warnings.push("skill content contains patterns that may indicate prompt injection".into());
    }
    if !warnings.is_empty() {
        tracing::warn!(
            "Skill security warning for '{name}': {}",
            warnings.join("; ")
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Repeat-view dedup + usage bumps (`_skill_view_with_bump`)

const SKILL_VIEW_DEDUP_CAP: usize = 200;
const SKILL_VIEW_DEDUP_MESSAGE: &str = "Skill content unchanged since it was loaded earlier in this conversation — refer to the earlier skill_view result; it is still current and complete. (Re-issued after context compression, this returns the full content again.)";

type DedupCache = Vec<((String, String), [u8; 32])>;
static DEDUP: LazyLock<Mutex<HashMap<String, DedupCache>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `dedup_skill_view`: the "unchanged" stub when this task already got exactly `result`.
pub fn dedup_skill_view(
    task_id: &str,
    name: &str,
    file_path: Option<&str>,
    payload: &Value,
    result: &str,
) -> Option<String> {
    if task_id.is_empty()
        || payload.get("setup_needed").is_some_and(truthy)
        || payload.get("readiness_status").and_then(Value::as_str) == Some("setup_needed")
    {
        return None;
    }
    let resolved = payload
        .get("name")
        .filter(|v| hermes_core::config::truthy(v))
        .map(py_str)
        .unwrap_or_else(|| name.to_owned());
    let key = (resolved.clone(), file_path.unwrap_or("").to_owned());
    let digest: [u8; 32] = Sha256::digest(result.as_bytes()).into();
    let mut all = DEDUP.lock().unwrap();
    let cache = all.entry(task_id.to_owned()).or_default();
    if cache.iter().any(|(k, d)| *k == key && *d == digest) {
        return Some(json(
            &json!({"success": true, "status": "unchanged", "name": resolved,
            "file": file_path.filter(|f| !f.is_empty()).unwrap_or("SKILL.md"), "dedup": true,
            "content_returned": false, "message": SKILL_VIEW_DEDUP_MESSAGE}),
        ));
    }
    cache.retain(|(k, _)| *k != key);
    cache.push((key, digest));
    if cache.len() > SKILL_VIEW_DEDUP_CAP {
        cache.remove(0);
    }
    None
}

/// `reset_skill_view_dedup`: on context compression (all tasks when `None`).
pub fn reset_skill_view_dedup(task_id: Option<&str>) {
    let mut all = DEDUP.lock().unwrap();
    match task_id {
        None => all.clear(),
        Some(t) => {
            all.remove(t);
        }
    }
}

/// The `skill_view` tool handler.
pub fn skill_view_with_bump(env: &Env, name: &str, file_path: Option<&str>) -> String {
    let result = skill_view(env, name, file_path, true);
    let dedup_task = if env.background_review {
        ""
    } else {
        env.task_id.as_str()
    };
    if let Ok(parsed) = serde_json::from_str::<Value>(&result)
        && parsed.get("success").is_some_and(truthy)
    {
        if let Some(stub) = dedup_skill_view(dedup_task, name, file_path, &parsed, &result) {
            return stub;
        }
        let resolved = parsed
            .get("name")
            .filter(|v| hermes_core::config::truthy(v))
            .map(py_str)
            .unwrap_or_else(|| name.to_owned());
        if !resolved.is_empty() {
            super::usage::bump_view(env, &resolved);
            super::usage::bump_use(env, &resolved);
        }
    }
    result
}
