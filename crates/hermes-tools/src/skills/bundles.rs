//! Skill bundles (upstream `agent/skill_bundles.py`): YAML files in `<home>/skill-bundles/`
//! (`name`, `description`, `skills: [...]`, optional `instruction`; the file stem is the fallback
//! name). `/<bundle>` loads every member skill into one user message; a bundle wins over a skill
//! with the same slug. `/bundles` lists them.

use super::util::{Env, get_disabled_skill_names};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One installed bundle.
#[derive(Clone, Debug, PartialEq)]
pub struct Bundle {
    pub name: String,
    pub slug: String,
    pub skills: Vec<String>,
    pub path: PathBuf,
    pub description: String,
    pub instruction: String,
}

/// `slugify_skill_name`: `Foo Bar` → `foo-bar` (only word chars and hyphens survive).
pub fn slugify_skill_name(name: &str) -> String {
    let lowered = name.to_lowercase().replace([' ', '_'], "-");
    let kept: String = lowered
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let mut out = String::with_capacity(kept.len());
    for c in kept.chars() {
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    out.trim_matches('-').to_string()
}

/// `_bundles_dir`: `HERMES_BUNDLES_DIR` (tests) or `<home>/skill-bundles`.
pub fn bundles_dir(home: &Path) -> PathBuf {
    match std::env::var("HERMES_BUNDLES_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(crate::terminal::env::expand_tilde(&d)),
        _ => home.join("skill-bundles"),
    }
}

fn load_bundle_file(path: &Path) -> Option<Bundle> {
    let text = std::fs::read_to_string(path).ok()?;
    let skip = |why: &str| {
        tracing::warn!("Bundle {} {why}; skipping", path.display());
        None
    };
    let data = match hermes_core::yaml11::parse(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return skip("is not a mapping"),
        Err(e) => {
            tracing::warn!("Invalid YAML in bundle {}: {e}", path.display());
            return None;
        }
    };
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match data.get("name") {
        Some(v) if hermes_core::config::truthy(v) => hermes_core::pyjson::py_str(v),
        _ => stem,
    }
    .trim()
    .to_string();
    if name.is_empty() {
        return skip("has no name");
    }
    let Some(raw) = data
        .get("skills")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return skip("has no skills list");
    };
    let skills: Vec<String> = raw
        .iter()
        .map(|s| hermes_core::pyjson::py_str(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if skills.is_empty() {
        return skip("has empty skills list");
    }
    let slug = slugify_skill_name(&name);
    if slug.is_empty() {
        return skip("yielded empty slug");
    }
    let text_of = |k: &str| {
        data.get(k)
            .filter(|v| hermes_core::config::truthy(v))
            .map(|v| hermes_core::pyjson::py_str(v).trim().to_string())
            .unwrap_or_default()
    };
    let description = Some(text_of("description"))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| format!("Load {} skills as a bundle", skills.len()));
    Some(Bundle {
        name,
        slug,
        path: path.to_path_buf(),
        description,
        instruction: text_of("instruction"),
        skills,
    })
}

/// `scan_bundles`: `"/slug"` → bundle (duplicate slugs keep the first, alphabetical by file).
// ponytail: rescans on every call (a handful of small files); upstream caches by content digest.
pub fn scan_bundles(home: &Path) -> Vec<(String, Bundle)> {
    let dir = bundles_dir(home);
    let mut files: Vec<PathBuf> = Vec::new();
    for ext in ["yaml", "yml"] {
        let mut batch: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == ext))
            .collect();
        batch.sort();
        files.extend(batch);
    }
    let mut out: Vec<(String, Bundle)> = Vec::new();
    for f in files {
        let Some(b) = load_bundle_file(&f) else {
            continue;
        };
        let key = format!("/{}", b.slug);
        if let Some((_, first)) = out.iter().find(|(k, _)| *k == key) {
            tracing::warn!(
                "Duplicate bundle slug {key} from {}; keeping {}",
                f.display(),
                first.path.display()
            );
            continue;
        }
        out.push((key, b));
    }
    out
}

/// `list_bundles`: sorted by slug.
pub fn list_bundles(home: &Path) -> Vec<Bundle> {
    let mut v: Vec<Bundle> = scan_bundles(home).into_iter().map(|(_, b)| b).collect();
    v.sort_by(|a, b| a.slug.cmp(&b.slug));
    v
}

/// `resolve_bundle_command_key`: `command` → `"/slug"` (`_` ≡ `-`), else None.
pub fn resolve_bundle_command_key(home: &Path, command: &str) -> Option<String> {
    if command.is_empty() {
        return None;
    }
    let table = scan_bundles(home);
    let has = |k: &str| table.iter().any(|(key, _)| key == k);
    let exact = format!("/{}", command.to_lowercase());
    if has(&exact) {
        return Some(exact);
    }
    let alt = format!("/{}", command.replace('_', "-").to_lowercase());
    has(&alt).then_some(alt)
}

const SKILL_DIR_NOTE: &str = "Resolve any relative paths in this skill (e.g. `scripts/foo.js`, `templates/config.yaml`) against that directory, then run them with the terminal tool using the absolute path.";

/// `_scaffold_header` for a bundle.
fn scaffold_header(
    bundle: &Bundle,
    loaded: &[String],
    missing: &[String],
    disabled: &[String],
    user_instruction: &str,
) -> String {
    let mut lines = vec![
        format!(
            "[IMPORTANT: The user has invoked the \"{}\" skill bundle, loading {} skills together. Treat every skill below as active guidance for this turn.]",
            bundle.name,
            loaded.len()
        ),
        String::new(),
        format!("Bundle: {}", bundle.name),
        format!("Skills loaded: {}", loaded.join(", ")),
    ];
    if !missing.is_empty() {
        lines.push(format!("Skills missing (skipped): {}", missing.join(", ")));
    }
    if !disabled.is_empty() {
        lines.push(format!(
            "Skills disabled for this platform (skipped): {}",
            disabled.join(", ")
        ));
    }
    if !bundle.instruction.is_empty() {
        lines.push(String::new());
        lines.push(format!("Bundle instruction: {}", bundle.instruction));
    }
    if !user_instruction.is_empty() {
        lines.push(String::new());
        lines.push(format!("User instruction: {user_instruction}"));
    }
    lines.join("\n")
}

/// A built bundle invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct BundleInvocation {
    /// The model-facing user message.
    pub message: String,
    /// What UIs render (`/<bundle> <instruction>`).
    pub display: String,
    pub bundle_name: String,
    pub loaded: Vec<String>,
    pub missing: Vec<String>,
}

/// `build_bundle_invocation_message`: one user message loading every member skill; None when the
/// bundle is unknown or no member loaded. Missing and platform-disabled members are skipped.
// ponytail: member blocks are activation note + SKILL.md + skill directory; upstream's
// `_build_skill_message` also preprocesses templates and lists config/setup/supporting files.
pub fn build_bundle_invocation_message(
    env: &Env,
    cmd_key: &str,
    user_instruction: &str,
) -> Option<BundleInvocation> {
    let bundle = scan_bundles(&env.home)
        .into_iter()
        .find(|(k, _)| k == cmd_key)?
        .1;
    let disabled_names = get_disabled_skill_names(env);
    let (mut loaded, mut missing, mut disabled, mut blocks) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut seen: Vec<&str> = Vec::new();
    for ident in bundle.skills.iter().map(|s| s.trim()) {
        if ident.is_empty() || seen.contains(&ident) {
            continue;
        }
        seen.push(ident);
        let view: Value =
            serde_json::from_str(&super::catalog::skill_view(env, ident, None, false))
                .unwrap_or_default();
        if view["success"] != true {
            missing.push(ident.to_string());
            continue;
        }
        let name = view["name"].as_str().unwrap_or(ident).to_string();
        let bare = name.split_once(':').map_or("", |(_, b)| b);
        if disabled_names.contains(&name)
            || disabled_names.contains(ident)
            || (!bare.is_empty() && disabled_names.contains(bare))
        {
            disabled.push(name);
            continue;
        }
        let mut parts = vec![
            format!("[Loaded as part of the \"{}\" skill bundle.]", bundle.name),
            String::new(),
            view["content"].as_str().unwrap_or("").trim().to_string(),
        ];
        if let Some(dir) = view["skill_dir"].as_str().filter(|d| !d.is_empty()) {
            parts.push(String::new());
            parts.push(format!("[Skill directory: {dir}]"));
            parts.push(SKILL_DIR_NOTE.into());
        }
        blocks.push(parts.join("\n"));
        loaded.push(name);
    }
    if blocks.is_empty() {
        return None;
    }
    let header = scaffold_header(&bundle, &loaded, &missing, &disabled, user_instruction);
    let instruction = user_instruction
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let display = if instruction.is_empty() {
        format!("/{}", bundle.name)
    } else {
        format!("/{} {instruction}", bundle.name)
    };
    Some(BundleInvocation {
        message: std::iter::once(header)
            .chain(blocks)
            .collect::<Vec<_>>()
            .join("\n\n"),
        display,
        bundle_name: bundle.name,
        loaded,
        missing,
    })
}

/// The `/bundles` listing (`_exec_bundles`, plain-text strings of `gateway.bundles.*`).
pub fn bundles_listing(home: &Path) -> String {
    let bundles = list_bundles(home);
    let dir = bundles_dir(home);
    if bundles.is_empty() {
        return format!(
            "No skill bundles installed.\nCreate one with: hermes bundles create <name> --skill <s1> --skill <s2>\nDirectory: {}",
            dir.display()
        );
    }
    let mut lines = vec![format!("Skill Bundles ({} installed):", bundles.len())];
    for b in &bundles {
        lines.push(format!(
            "/{} — {} ({} skills)",
            b.slug,
            b.description,
            b.skills.len()
        ));
        lines.extend(b.skills.iter().map(|s| format!("    · {s}")));
    }
    lines.push("Invoke a bundle with /<slug> to load all its skills.".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn env(home: &Path) -> Env {
        Env::from_ctx(&crate::ToolCtx::new(
            Arc::new(hermes_core::Config::default()),
            home.to_path_buf(),
            home.to_path_buf(),
        ))
    }

    #[test]
    fn slugs_match_upstream() {
        assert_eq!(slugify_skill_name("Foo Bar"), "foo-bar");
        assert_eq!(slugify_skill_name("a_b+c/d"), "a-bcd");
        assert_eq!(slugify_skill_name("--x--y--"), "x-y");
    }

    #[test]
    fn bundles_load_list_and_invoke() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join("skill-bundles")).unwrap();
        std::fs::write(
            h.join("skill-bundles/web.yaml"),
            "name: Web Dev\nskills: [react, ghost]\ninstruction: be terse\n",
        )
        .unwrap();
        std::fs::write(h.join("skill-bundles/bad.yaml"), "skills: []\n").unwrap();
        let skill = h.join("skills/react");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: react\ndescription: React things\n---\nUse hooks.\n",
        )
        .unwrap();
        assert_eq!(
            bundles_listing(h),
            "Skill Bundles (1 installed):\n/web-dev — Load 2 skills as a bundle (2 skills)\n    · react\n    · ghost\nInvoke a bundle with /<slug> to load all its skills."
        );
        assert_eq!(
            resolve_bundle_command_key(h, "web_dev").as_deref(),
            Some("/web-dev")
        );
        assert_eq!(resolve_bundle_command_key(h, "nope"), None);
        let inv = build_bundle_invocation_message(&env(h), "/web-dev", "build  a page").unwrap();
        assert_eq!(inv.loaded, ["react"]);
        assert_eq!(inv.missing, ["ghost"]);
        assert_eq!(inv.display, "/Web Dev build a page");
        assert!(inv.message.starts_with("[IMPORTANT: The user has invoked the \"Web Dev\" skill bundle, loading 1 skills together. Treat every skill below as active guidance for this turn.]\n\nBundle: Web Dev\nSkills loaded: react\nSkills missing (skipped): ghost\n\nBundle instruction: be terse\n\nUser instruction: build  a page\n\n[Loaded as part of the \"Web Dev\" skill bundle.]"));
        assert!(inv.message.contains("Use hooks."));
    }

    #[test]
    fn empty_listing_names_the_directory() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            bundles_listing(home.path())
                .starts_with("No skill bundles installed.\nCreate one with: hermes bundles create")
        );
    }
}
