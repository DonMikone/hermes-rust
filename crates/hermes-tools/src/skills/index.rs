//! System-prompt skills index (`agent/prompt_builder.py::build_skills_system_prompt`).

use hermes_core::pyjson::py_str;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use super::util::*;

const ONESHOT_SKILLS_LOAD_GUIDANCE: &str = "## Skills\nScan the skills below and load one with skill_view(name) only when it carries domain knowledge you lack for THIS task (an API, a tool's commands, a project's conventions). Do not load general process skills (testing, debugging, review methodology) for work you already know how to do.\n";

/// What the prompt builder knows about the session.
#[derive(Default)]
pub struct IndexOptions<'a> {
    /// `None` = no filtering info (show every conditional skill).
    pub available_tools: Option<&'a HashSet<String>>,
    pub available_toolsets: Option<&'a HashSet<String>>,
    /// Coding-posture categories rendered names-only.
    pub compact_categories: &'a [String],
    /// `chat -q` single-query session (`is_single_query_session`).
    pub oneshot: bool,
}

struct Row {
    skill_name: String,
    category: String,
    frontmatter_name: String,
    rel: String,
    description: String,
    conditions: Map<String, Value>,
    tier: u8,
    root: PathBuf,
    compatible: bool,
}

fn parse_skill_file(file: &Path, limit: usize) -> (bool, Map<String, Value>, String) {
    match std::fs::read(file) {
        Ok(raw) => {
            let text = String::from_utf8_lossy(&raw);
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let fm = parse_frontmatter(text).0;
            let desc = extract_skill_description(&fm, limit);
            (skill_visible(&fm), fm, desc)
        }
        Err(e) => {
            tracing::warn!("Failed to parse skill file {}: {e}", file.display());
            (true, Map::new(), String::new())
        }
    }
}

fn build_row(file: &Path, root: &Path, tier: u8, limit: usize) -> Row {
    let (compatible, fm, description) = parse_skill_file(file, limit);
    let rel_path = file.strip_prefix(root).unwrap_or(file);
    let parts = path_parts(rel_path);
    let skill_name = file
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let category = if parts.len() < 2 {
        "general".to_owned()
    } else if parts.len() > 2 {
        parts[..parts.len() - 2].join("/")
    } else {
        parts[0].clone()
    };
    Row {
        frontmatter_name: fm
            .get("name")
            .map(py_str)
            .unwrap_or_else(|| skill_name.clone()),
        skill_name,
        category,
        rel: posix(rel_path),
        description,
        conditions: extract_skill_conditions(&fm),
        tier,
        root: root.to_path_buf(),
        compatible,
    }
}

/// `_skill_should_show`.
fn skill_should_show(
    c: &Map<String, Value>,
    o: &IndexOptions,
    session_platform: Option<&str>,
) -> bool {
    let wanted: Vec<String> = iter_strs(c.get("session_platforms"))
        .into_iter()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(sp) = session_platform
        && !wanted.is_empty()
        && !wanted.contains(&sp.trim().to_lowercase())
    {
        return false;
    }
    if o.available_tools.is_none() && o.available_toolsets.is_none() {
        return true;
    }
    let empty = HashSet::new();
    let (at, ats) = (
        o.available_tools.unwrap_or(&empty),
        o.available_toolsets.unwrap_or(&empty),
    );
    !(iter_strs(c.get("fallback_for_toolsets"))
        .iter()
        .any(|t| ats.contains(t))
        || iter_strs(c.get("fallback_for_tools"))
            .iter()
            .any(|t| at.contains(t))
        || iter_strs(c.get("requires_toolsets"))
            .iter()
            .any(|t| !ats.contains(t))
        || iter_strs(c.get("requires_tools"))
            .iter()
            .any(|t| !at.contains(t)))
}

/// Skills index block for the system prompt; `""` when nothing is listed.
// ponytail: no LRU / `.skills_prompt_snapshot.json` cache: the agent builds the prompt once per
// session; upstream's snapshot only speeds cold starts and is rebuilt by Python when stale.
pub fn build_skills_system_prompt(env: &Env, o: &IndexOptions) -> String {
    let skills_dir = env.skills_dir();
    let extra: Vec<(u8, PathBuf)> = get_skill_search_roots(env, Some(&skills_dir), true)
        .into_iter()
        .filter(|(t, _)| *t != TIER_LOCAL)
        .collect();
    if !skills_dir.exists() && extra.is_empty() {
        return String::new();
    }
    let platform = env.platform.as_deref();
    let disabled = get_disabled_skill_names(env);
    let limit = get_skill_desc_limit(env);
    let mut rows: Vec<Row> = Vec::new();
    for (_, root) in extra
        .iter()
        .filter(|(t, d)| *t == TIER_PROJECT && d.exists())
    {
        for f in super::guard::iter_project_skill_files(env, root) {
            rows.push(build_row(&f, root, TIER_PROJECT, limit));
        }
    }
    for f in iter_skill_index_files(&skills_dir, "SKILL.md") {
        rows.push(build_row(&f, &skills_dir, TIER_LOCAL, limit));
    }
    for (tier, root) in extra
        .iter()
        .filter(|(t, d)| *t != TIER_PROJECT && d.exists())
    {
        for f in iter_skill_index_files(root, "SKILL.md") {
            rows.push(build_row(&f, root, *tier, limit));
        }
    }
    let names: Vec<String> = rows
        .iter()
        .map(|r| {
            if r.frontmatter_name.is_empty() {
                r.skill_name.clone()
            } else {
                r.frontmatter_name.clone()
            }
        })
        .collect();
    let paths: Vec<PathBuf> = rows.iter().map(|r| r.root.join(&r.rel)).collect();
    let resolved = resolve_skill_catalog(
        &rows
            .iter()
            .enumerate()
            .map(|(i, r)| ScanEntry {
                name: &names[i],
                tier: r.tier,
                root: &r.root,
                path: &paths[i],
            })
            .collect::<Vec<_>>(),
    );
    let mut by_cat: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut unloadable: Vec<String> = Vec::new();
    for (i, (r, res)) in rows.iter().zip(&resolved).enumerate() {
        let visible = r.compatible
            && !(disabled.contains(&r.skill_name)
                || !skill_should_show(&r.conditions, o, platform));
        if !visible
            || res.status == Status::Shadowed
            || is_disabled_entry(&names[i], res.load_name.as_deref(), &disabled)
        {
            continue;
        }
        let Some(load) = &res.load_name else {
            unloadable.push(names[i].clone());
            continue;
        };
        let desc = if r.tier == TIER_PROJECT {
            format!("[project] {}", r.description).trim().to_owned()
        } else {
            r.description.clone()
        };
        by_cat
            .entry(r.category.clone())
            .or_default()
            .push((load.clone(), desc));
    }
    unloadable.sort();
    unloadable.dedup();
    render_skills_index(by_cat, o, &unloadable)
}

fn render_skills_index(
    by_cat: BTreeMap<String, Vec<(String, String)>>,
    o: &IndexOptions,
    unloadable: &[String],
) -> String {
    if by_cat.is_empty() {
        return String::new();
    }
    let demoted: HashSet<String> = by_cat
        .keys()
        .filter(|c| {
            o.compact_categories
                .iter()
                .any(|cc| cc == c.split('/').next().unwrap_or(c))
        })
        .cloned()
        .collect();
    let mut hidden_note = String::new();
    if !demoted.is_empty() {
        hidden_note.push_str("\n(Categories marked [names only] are outside the current coding context, so their descriptions are omitted — the skills work normally and load with skill_view(name) as usual.)");
    }
    if !unloadable.is_empty() {
        hidden_note.push_str(&format!("\n(A copy of {} is not listed: it shares both its name and its path with a different skill in the same skills directory tier (e.g. another external_dirs entry), so skill_view cannot load it — rename one.)", unloadable.join(", ")));
    }
    let basic = if o.available_tools.is_some_and(|t| !t.contains("web_search")) {
        "terminal"
    } else {
        "web_search or terminal"
    };
    let mut lines: Vec<String> = Vec::new();
    for (cat, mut entries) in by_cat {
        if demoted.contains(&cat) {
            let mut n: Vec<String> = entries
                .iter()
                .map(|(n, _)| n.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            n.sort();
            lines.push(format!("  {cat} [names only]: {}", n.join(", ")));
            continue;
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut rows: Vec<(String, String)> = Vec::new();
        for (n, d) in entries {
            if !rows.iter().any(|(x, _)| *x == n) {
                rows.push((n, d));
            }
        }
        let indent = if rows.len() == 1 { "  " } else { "    " };
        if rows.len() > 1 {
            lines.push(format!("  {cat}:"));
        }
        for (n, d) in rows {
            lines.push(if d.is_empty() {
                format!("{indent}- {n}")
            } else {
                format!("{indent}- {n}: {d}")
            });
        }
    }
    let body = lines.join("\n");
    if o.oneshot {
        return format!(
            "{ONESHOT_SKILLS_LOAD_GUIDANCE}\n<available_skills>\n{body}\n</available_skills>{hidden_note}"
        );
    }
    format!(
        "## Skills\nBefore replying, scan the skills below. If a skill matches or is even partially relevant to your task, you MUST load it with skill_view(name) and follow its instructions. Err on the side of loading — it is always better to have context you don't need than to miss critical steps, pitfalls, or established workflows. Skills contain specialized knowledge — API endpoints, tool-specific commands, and proven workflows that outperform general-purpose approaches. Load the skill even if you think you could handle the task with basic tools like {basic}. Skills also encode the user's preferred approach, conventions, and quality standards for tasks like code review, planning, and testing — load them even for tasks you already know how to do, because the skill defines how it should be done here.\nIf a skill has issues, fix it with skill_manage(action='patch').\nAfter difficult/iterative tasks, offer to save as a skill. If a skill you loaded was missing steps, had wrong commands, or needed pitfalls you discovered, update it before finishing.\n\n<available_skills>\n{body}\n</available_skills>\n\nOnly proceed without loading a skill if genuinely none are relevant to the task.{hidden_note}"
    )
}
