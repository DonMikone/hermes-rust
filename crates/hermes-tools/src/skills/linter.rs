//! Advisory SKILL.md linter (`tools/skill_linter.py`).

use fancy_regex::Regex as FRegex;
use hermes_core::config::truthy;
use hermes_core::pyjson::py_str;
use regex::Regex;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::LazyLock;

use super::util::*;

pub const ERROR: &str = "error";
pub const WARNING: &str = "warning";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    pub severity: &'static str,
    pub rule: &'static str,
    pub message: String,
}

fn err(rule: &'static str, m: String) -> LintFinding {
    LintFinding {
        severity: ERROR,
        rule,
        message: m,
    }
}

fn warn(rule: &'static str, m: String) -> LintFinding {
    LintFinding {
        severity: WARNING,
        rule,
        message: m,
    }
}

const SHELL_UTIL_TO_TOOL: &[(&str, &str)] = &[
    ("grep", "search_files"),
    ("rg", "search_files"),
    ("cat", "read_file"),
    ("head", "read_file"),
    ("tail", "read_file"),
    ("sed", "patch"),
    ("awk", "patch"),
    ("find", "search_files (target='files')"),
    ("ls", "search_files (target='files')"),
];
const MARKETING_WORDS: &[&str] = &[
    "powerful",
    "comprehensive",
    "seamless",
    "advanced",
    "cutting-edge",
    "state-of-the-art",
    "revolutionary",
    "robust",
];
const POSIX_PRIMITIVES: &[&str] = &[
    "fcntl",
    "termios",
    "os.setsid",
    "signal.SIGKILL",
    "osascript",
    "/proc/",
    "apt-get",
    "systemctl",
];
const FORBIDDEN_FILES: &[&str] = &[
    "README.md",
    "CHANGELOG.md",
    "install.sh",
    ".env",
    ".env.example",
    ".gitignore",
];
const INCIDENT_REF_MIN: usize = 4;
const INCIDENT_REF_PER_KCHAR: f64 = 0.5;
const MAX_REFERENCE_FILES: usize = 60;
const BODY_SOFT_BUDGET_CHARS: usize = 24_000;

static CODE_BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)```.*?```").unwrap());
static NAME_FMT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]*$").unwrap());
static SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#+\s+(?:When to Use|When to use)").unwrap());
static INCIDENT: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(r"(?<![\w/])#\d{3,6}\b|\b(?:PR|issue)\s*#?\d{3,6}\b").unwrap());
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(references|templates|assets)/[\w./-]+").unwrap());

/// Python `repr()` of a list of strings/values (`['a', 'b']`).
fn py_list_repr(items: &[Value]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(hermes_core::pyjson::py_repr)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn check_frontmatter(
    fm: &Map<String, Value>,
    skill_dir: Option<&Path>,
    limit: usize,
    out: &mut Vec<LintFinding>,
) {
    let name = fm
        .get("name")
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !name.is_empty() && !NAME_FMT.is_match(&name) {
        out.push(err(
            "name-format",
            format!(
                "name '{name}' must be lowercase letters, digits, hyphens, and underscores only."
            ),
        ));
    }
    if let Some(d) = skill_dir {
        let dn = d
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.is_empty() && name != dn {
            out.push(err("name-dir-mismatch", format!("frontmatter name '{name}' does not match directory '{dn}'; they must be identical.")));
        }
    }
    let desc = fm.get("description").map(py_str).unwrap_or_default();
    let desc = desc.trim().trim_matches(|c| c == '\'' || c == '"');
    if char_len(desc) > limit {
        out.push(warn("description-length", format!("description is {} chars; the skill index shows {limit} and clips the rest, losing routing signal. Keep it to one sentence.", char_len(desc))));
    }
    let lower = desc.to_lowercase();
    let hits: Vec<Value> = MARKETING_WORDS
        .iter()
        .filter(|w| {
            Regex::new(&format!(r"\b{}\b", regex::escape(w)))
                .unwrap()
                .is_match(&lower)
        })
        .map(|w| Value::String((*w).into()))
        .collect();
    if !hits.is_empty() {
        out.push(warn(
            "description-marketing",
            format!(
                "description contains marketing words {}; state the capability, not adjectives.",
                py_list_repr(&hits)
            ),
        ));
    }
    for key in ["version", "author", "license"] {
        if !fm.contains_key(key) {
            out.push(warn(
                "missing-metadata",
                format!("frontmatter is missing '{key}'; every peer skill has it."),
            ));
        }
    }
    match fm
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("hermes"))
        .and_then(Value::as_object)
    {
        None => out.push(warn(
            "missing-metadata",
            "frontmatter is missing metadata.hermes.{tags, related_skills}.".into(),
        )),
        Some(h) if !h.contains_key("tags") => out.push(warn(
            "missing-metadata",
            "metadata.hermes.tags is missing.".into(),
        )),
        _ => {}
    }
    let author = fm.get("author").map(py_str).unwrap_or_default();
    if !author.is_empty()
        && ["hermes", "agent", "hermes agent"].contains(&author.trim().to_lowercase().as_str())
        && author != "Hermes Agent"
    {
        out.push(warn("author-caps", format!("author '{author}' should be 'Hermes Agent' (proper caps) or a real contributor name.")));
    }
    if let Some(p) = fm
        .get("platforms")
        .filter(|v| hermes_core::config::truthy(v))
    {
        let items = match p {
            Value::Array(a) => a.clone(),
            v => vec![v.clone()],
        };
        let bad: Vec<Value> = items
            .into_iter()
            .filter(|i| {
                !["linux", "macos", "windows", "darwin"]
                    .contains(&py_str(i).to_lowercase().as_str())
            })
            .collect();
        if !bad.is_empty() {
            out.push(warn("platforms-value", format!("platforms contains unrecognized value(s) {}; expected a subset of ['darwin', 'linux', 'macos', 'windows'].", py_list_repr(&bad))));
        }
    }
}

fn check_body(body: &str, skill_dir: Option<&Path>, out: &mut Vec<LintFinding>) {
    let n = char_len(body);
    if n > BODY_SOFT_BUDGET_CHARS {
        out.push(warn("oversized-body", format!("SKILL.md body is {} chars (~{} tokens); skill_view loads all of it and it stays in context for every later call of the session. Keep the always-on rules here (~200 lines) and move topic depth into references/<topic>.md, linked from the body.", hermes_core::group_thousands(n), hermes_core::group_thousands(n / 4))));
    }
    let prose = CODE_BLOCK.replace_all(body, "");
    for (util, tool) in SHELL_UTIL_TO_TOOL {
        if prose.contains(&format!("`{util}`")) {
            out.push(warn(
                "shell-utility-reference",
                format!("prose references `{util}`; name the native tool `{tool}` instead."),
            ));
        }
    }
    if !SECTION.is_match(body) {
        out.push(warn("missing-section", "no '## When to Use' section found; skills need explicit trigger conditions near the top.".into()));
    }
    let refs = INCIDENT.find_iter(&*prose).filter(|m| m.is_ok()).count();
    if refs >= INCIDENT_REF_MIN
        && refs as f64 / char_len(&prose).max(1) as f64 * 1000.0 >= INCIDENT_REF_PER_KCHAR
    {
        out.push(warn("incident-log-shape", format!("{refs} PR/issue references in prose; write the generalizable rule + why and drop the incident numbers — the rule must stand without the story.")));
    }
    let Some(dir) = skill_dir else { return };
    let mut seen = std::collections::HashSet::new();
    for m in LINK.find_iter(body) {
        let rel = m.as_str();
        if seen.contains(rel) || rel.contains('*') || rel.ends_with('/') {
            continue;
        }
        seen.insert(rel.to_owned());
        if !dir.join(rel).exists() {
            out.push(warn(
                "dangling-reference",
                format!(
                    "body references '{rel}' but that file does not exist in the skill directory."
                ),
            ));
        }
    }
}

fn check_files(fm: &Map<String, Value>, dir: &Path, out: &mut Vec<LintFinding>) {
    let scripts = dir.join("scripts");
    let mut offenders: Vec<(String, Vec<Value>)> = Vec::new();
    if !fm.get("platforms").is_some_and(truthy) && scripts.is_dir() {
        for s in rglob_files(&scripts) {
            if ![".py", ".sh", ".bash"].contains(&suffix(&s).as_str()) {
                continue;
            }
            let Ok(raw) = std::fs::read(&s) else { continue };
            let text = String::from_utf8_lossy(&raw);
            let hit: Vec<Value> = POSIX_PRIMITIVES
                .iter()
                .filter(|p| text.contains(*p))
                .map(|p| Value::String((*p).into()))
                .collect();
            if !hit.is_empty() {
                let n = s
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                match offenders.iter_mut().find(|(k, _)| *k == n) {
                    Some(o) => o.1 = hit,
                    None => offenders.push((n, hit)),
                }
            }
        }
    }
    if !offenders.is_empty() {
        let detail = offenders
            .iter()
            .map(|(k, v)| format!("{k}: {}", py_list_repr(v)))
            .collect::<Vec<_>>()
            .join("; ");
        out.push(warn("platforms-gating", format!("scripts use POSIX-only primitives ({detail}) but no 'platforms:' frontmatter is declared. Fix cross-platform or gate with platforms: [linux, macos].")));
    }
    for f in FORBIDDEN_FILES {
        if dir.join(f).exists() {
            out.push(warn(
                "forbidden-file",
                format!("skill ships '{f}'; skills should not include scaffolding/config files."),
            ));
        }
    }
    let refs = dir.join("references");
    if refs.is_dir() {
        let n = rglob_files(&refs)
            .iter()
            .filter(|p| suffix(p) == ".md" && !path_parts(p).iter().any(|x| x.starts_with('_')))
            .count();
        if n > MAX_REFERENCE_FILES {
            out.push(warn("references-sprawl", format!("{n} files under references/; that is a per-session log, not topical depth. Merge same-topic files into one rule set and drop incident narration.")));
        }
    }
}

/// `lint_content`; `skill_dir` enables the on-disk checks.
pub fn lint_content(
    content: &str,
    skill_dir: Option<&Path>,
    desc_limit: usize,
) -> Vec<LintFinding> {
    let (fm, body) = parse_frontmatter(content);
    let mut out = Vec::new();
    check_frontmatter(&fm, skill_dir, desc_limit, &mut out);
    check_body(&body, skill_dir, &mut out);
    if let Some(d) = skill_dir {
        check_files(&fm, d, &mut out);
    }
    out
}

/// `lint_skill`: lint a SKILL.md on disk.
pub fn lint_skill(skill_md: &Path, desc_limit: usize) -> std::io::Result<Vec<LintFinding>> {
    let raw = std::fs::read(skill_md)?;
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(lint_content(text, skill_md.parent(), desc_limit))
}
