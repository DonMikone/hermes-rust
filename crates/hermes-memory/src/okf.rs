//! OKF v0.3 bundle backend (`<home>/memories/wiki/`): one concept file per article under
//! `memory/` (`type: Memory`) or `user/` (`type: User Fact`), regenerated `index.md` per folder
//! (the root frontmatter is kept), `log.md` history and a `.usage.json` sidecar.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use yaml_rust2::{Yaml, YamlLoader};

use crate::articles::Article;
use crate::{Target, articles};
use hermes_core::fsutil::{Mode, atomic_write};

const MAX_SLUG: usize = 64;
const ROOT_FRONTMATTER: &str = "---\nokf_version: \"0.3\"\ntitle: Hermes memory\ndescription: Agent notes and user facts that Hermes keeps across sessions.\n---\n";

fn folder(target: Target) -> &'static str {
    match target {
        Target::Memory => "memory",
        Target::User => "user",
    }
}

fn type_name(target: Target) -> &'static str {
    match target {
        Target::Memory => "Memory",
        Target::User => "User Fact",
    }
}

fn section_title(target: Target) -> &'static str {
    match target {
        Target::Memory => "Agent notes",
        Target::User => "User facts",
    }
}

/// ASCII kebab-case slug of `title` (accents folded, ≤ 64 chars, `article` when empty).
pub fn slugify(title: &str) -> String {
    let mut slug = String::new();
    for c in title.nfkd().filter(char::is_ascii) {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    truncate_slug(&slug, MAX_SLUG)
}

fn truncate_slug(slug: &str, max: usize) -> String {
    let s = slug
        .get(..max.min(slug.len()))
        .unwrap_or(slug)
        .trim_end_matches('-');
    if s.is_empty() {
        "article".into()
    } else {
        s.to_owned()
    }
}

/// YAML double-quoted scalar (JSON string syntax is valid YAML).
fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// Frontmatter split into top-level key blocks so unknown keys survive byte-for-byte.
#[derive(Debug, Clone, Default)]
struct Frontmatter {
    /// `(key, raw lines)`; key `""` holds leading comments.
    blocks: Vec<(String, String)>,
}

impl Frontmatter {
    fn parse(text: &str) -> Frontmatter {
        let mut blocks: Vec<(String, String)> = Vec::new();
        for line in text.split_inclusive('\n') {
            match top_level_key(line) {
                Some(key) => blocks.push((key, line.to_owned())),
                None => match blocks.last_mut() {
                    Some((_, raw)) => raw.push_str(line),
                    None => blocks.push((String::new(), line.to_owned())),
                },
            }
        }
        Frontmatter { blocks }
    }

    fn set(&mut self, key: &str, value: &str) {
        let raw = format!("{key}: {value}\n");
        match self.blocks.iter_mut().find(|(k, _)| k == key) {
            Some(block) => block.1 = raw,
            None => self.blocks.push((key.to_owned(), raw)),
        }
    }

    fn render(&self) -> String {
        let mut out = String::from("---\n");
        for (_, raw) in &self.blocks {
            out.push_str(raw);
            if !raw.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str("---\n");
        out
    }
}

fn top_level_key(line: &str) -> Option<String> {
    let first = line.chars().next()?;
    if first.is_whitespace() || matches!(first, '#' | '-' | '[' | '{') {
        return None;
    }
    let colon = line.find(':')?;
    let rest = &line[colon + 1..];
    (rest.is_empty() || rest.starts_with([' ', '\t', '\n', '\r']))
        .then(|| line[..colon].trim().trim_matches(['"', '\'']).to_owned())
}

/// `(frontmatter text, body)` when `text` starts with a `---` line and has a closing one.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let mut pos = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r']) == "---" {
            return Some((&rest[..pos], &rest[pos + line.len()..]));
        }
        pos += line.len();
    }
    None
}

fn yaml_str(y: &Yaml) -> Option<String> {
    match y {
        Yaml::String(s) | Yaml::Real(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_used_at: Option<String>,
    #[serde(default)]
    uses: i64,
}

/// An OKF bundle of memory articles.
pub struct Okf {
    root: PathBuf,
}

/// A parsed concept file.
struct Concept {
    article: Article,
    fm: Frontmatter,
}

impl Okf {
    /// Open (creating) the bundle at `root`.
    pub fn open(root: &Path) -> io::Result<Okf> {
        for t in [Target::Memory, Target::User] {
            hermes_core::home::mkdir_under_process_home(&root.join(folder(t)))?;
        }
        let okf = Okf {
            root: root.to_path_buf(),
        };
        if !root.join("index.md").exists() {
            okf.regenerate_indexes()?;
        }
        Ok(okf)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, target: Target, slug: &str) -> PathBuf {
        self.root.join(folder(target)).join(format!("{slug}.md"))
    }

    fn usage(&self) -> BTreeMap<String, Usage> {
        fs::read_to_string(self.root.join(".usage.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_usage(&self, usage: &BTreeMap<String, Usage>) -> io::Result<()> {
        let json = serde_json::to_string_pretty(usage).map_err(io::Error::other)?;
        atomic_write(
            &self.root.join(".usage.json"),
            json.as_bytes(),
            Mode::OverwriteAs(0o600),
        )
    }

    fn read_concept(
        &self,
        target: Target,
        slug: &str,
        usage: &BTreeMap<String, Usage>,
    ) -> Option<Concept> {
        let text = fs::read_to_string(self.path(target, slug)).ok()?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let (fm_text, body) = split_frontmatter(text)?;
        let doc = YamlLoader::load_from_str(fm_text)
            .ok()?
            .into_iter()
            .next()?;
        let map = doc.as_hash()?;
        let get = |k: &str| map.get(&Yaml::String(k.into()));
        // Not a concept without a non-empty `type` (OKF §3.2).
        get("type")
            .and_then(yaml_str)
            .filter(|t| !t.trim().is_empty())?;
        let tags = match get("tags") {
            Some(Yaml::Array(items)) => items.iter().filter_map(yaml_str).collect(),
            Some(y) => yaml_str(y).filter(|s| !s.is_empty()).into_iter().collect(),
            None => Vec::new(),
        };
        let generated_at = get("generated")
            .and_then(|g| g.as_hash())
            .and_then(|g| g.get(&Yaml::String("at".into())))
            .and_then(yaml_str);
        let u = usage.get(slug).cloned().unwrap_or_default();
        Some(Concept {
            article: Article {
                id: slug.to_owned(),
                target,
                title: get("title")
                    .and_then(yaml_str)
                    .unwrap_or_else(|| slug.replace('-', " ")),
                description: get("description").and_then(yaml_str).unwrap_or_default(),
                body: body.trim().to_owned(),
                tags,
                created_at: None,
                updated_at: generated_at,
                last_used_at: u.last_used_at,
                uses: u.uses,
            },
            fm: Frontmatter::parse(fm_text),
        })
    }

    fn slugs(&self, target: Target) -> Vec<String> {
        let Ok(dir) = fs::read_dir(self.root.join(folder(target))) else {
            return Vec::new();
        };
        let mut slugs: Vec<String> = dir
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_suffix(".md"))
                    .map(str::to_owned)
            })
            .filter(|s| !s.starts_with('.') && s != "index" && s != "log")
            .collect();
        slugs.sort();
        slugs
    }

    /// Every article of the bundle.
    pub fn all(&self) -> Vec<Article> {
        let usage = self.usage();
        [Target::Memory, Target::User]
            .into_iter()
            .flat_map(|t| self.slugs(t).into_iter().map(move |s| (t, s)))
            .filter_map(|(t, s)| self.read_concept(t, &s, &usage).map(|c| c.article))
            .collect()
    }

    fn find(&self, id: &str) -> Option<Concept> {
        if id.is_empty() || id.contains(['/', '\\']) || id.starts_with('.') {
            return None;
        }
        let usage = self.usage();
        [Target::Memory, Target::User]
            .into_iter()
            .find_map(|t| self.read_concept(t, id, &usage))
    }

    pub fn get(&self, id: &str) -> Option<Article> {
        self.find(id).map(|c| c.article)
    }

    fn unique_slug(&self, title: &str) -> String {
        let base = slugify(title);
        let taken = |s: &str| {
            [Target::Memory, Target::User]
                .iter()
                .any(|&t| self.path(t, s).exists())
                || s == "index"
                || s == "log"
        };
        if !taken(&base) {
            return base;
        }
        (2..)
            .map(|n| {
                let suffix = format!("-{n}");
                format!("{}{suffix}", truncate_slug(&base, MAX_SLUG - suffix.len()))
            })
            .find(|s| !taken(s))
            .unwrap_or(base)
    }

    fn write_concept(
        &self,
        target: Target,
        slug: &str,
        fm: &Frontmatter,
        body: &str,
    ) -> io::Result<()> {
        let text = format!("{}\n{}\n", fm.render(), body.trim());
        atomic_write(
            &self.path(target, slug),
            text.as_bytes(),
            Mode::OverwriteAs(0o600),
        )
    }

    fn generated(now: &str) -> String {
        format!(
            "{{by: {}, at: {}}}",
            quote(&format!("hermes-rs/{}", env!("CARGO_PKG_VERSION"))),
            quote(now)
        )
    }

    fn tags_value(tags: &[String]) -> String {
        format!(
            "[{}]",
            tags.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", ")
        )
    }

    /// Create a concept for `a` (its `id` is ignored); returns the new id (slug).
    pub fn insert(&mut self, a: &Article, now: &str) -> io::Result<String> {
        let slug = self.unique_slug(&a.title);
        let mut fm = Frontmatter::default();
        fm.set("type", &quote(type_name(a.target)));
        fm.set("title", &quote(&a.title));
        fm.set("description", &quote(&a.description));
        fm.set("tags", &Self::tags_value(&a.tags));
        fm.set(
            "generated",
            &Self::generated(a.updated_at.as_deref().unwrap_or(now)),
        );
        self.write_concept(a.target, &slug, &fm, &a.body)?;
        if a.last_used_at.is_some() || a.uses > 0 {
            let mut usage = self.usage();
            usage.insert(
                slug.clone(),
                Usage {
                    last_used_at: a.last_used_at.clone(),
                    uses: a.uses,
                },
            );
            self.save_usage(&usage)?;
        }
        self.log(
            "Creation",
            &format!(
                "Added [{}]({}/{slug}.md).",
                link_text(&a.title),
                folder(a.target)
            ),
            now,
        )?;
        self.regenerate_indexes()?;
        Ok(slug)
    }

    /// Rewrite the changed fields of article `a.id`; unknown frontmatter keys stay untouched.
    pub fn update(&mut self, a: &Article, now: &str) -> io::Result<()> {
        let Some(Concept {
            article: old,
            mut fm,
        }) = self.find(&a.id)
        else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("article {} not found", a.id),
            ));
        };
        if old.title != a.title {
            fm.set("title", &quote(&a.title));
        }
        if old.description != a.description {
            fm.set("description", &quote(&a.description));
        }
        if old.tags != a.tags {
            fm.set("tags", &Self::tags_value(&a.tags));
        }
        // ponytail: `generated` is rewritten whole, so extension keys nested inside it are dropped;
        // merge into the existing mapping if a producer ever relies on them.
        fm.set("generated", &Self::generated(now));
        self.write_concept(old.target, &a.id, &fm, &a.body)?;
        self.log(
            "Update",
            &format!(
                "Updated [{}]({}/{}.md).",
                link_text(&a.title),
                folder(old.target),
                a.id
            ),
            now,
        )?;
        self.regenerate_indexes()
    }

    /// Delete article `id`; returns it.
    pub fn delete(&mut self, id: &str, now: &str) -> io::Result<Option<Article>> {
        let Some(c) = self.find(id) else {
            return Ok(None);
        };
        fs::remove_file(self.path(c.article.target, id))?;
        let mut usage = self.usage();
        if usage.remove(id).is_some() {
            self.save_usage(&usage)?;
        }
        self.log(
            "Deletion",
            &format!(
                "Removed {} ({}/{id}.md).",
                c.article.title,
                folder(c.article.target)
            ),
            now,
        )?;
        self.regenerate_indexes()?;
        Ok(Some(c.article))
    }

    /// Record one use of `id` in the sidecar.
    pub fn touch(&mut self, id: &str, now: &str) -> io::Result<()> {
        let mut usage = self.usage();
        let u = usage.entry(id.to_owned()).or_default();
        u.last_used_at = Some(now.to_owned());
        u.uses += 1;
        self.save_usage(&usage)
    }

    /// Term search over title (×3), description and tags (×2) and body (×1).
    pub fn search(&self, query: &str, target: Option<Target>, limit: usize) -> Vec<Article> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut all = self.all();
        all.retain(|a| target.is_none_or(|t| a.target == t));
        articles::sort_index(&mut all);
        let mut scored: Vec<(usize, Article)> = all
            .into_iter()
            .filter_map(|a| {
                let (title, desc, body) = (
                    a.title.to_lowercase(),
                    a.description.to_lowercase(),
                    a.body.to_lowercase(),
                );
                let tags = a.tags.join(" ").to_lowercase();
                let score: usize = terms
                    .iter()
                    .map(|t| {
                        3 * title.contains(t.as_str()) as usize
                            + 2 * desc.contains(t.as_str()) as usize
                            + 2 * tags.contains(t.as_str()) as usize
                            + body.contains(t.as_str()) as usize
                    })
                    .sum();
                (score > 0).then_some((score, a))
            })
            .collect();
        scored.sort_by_key(|s| std::cmp::Reverse(s.0));
        scored.into_iter().take(limit).map(|(_, a)| a).collect()
    }

    /// Prepend `* **<kind>**: <text>` under today's heading of `log.md` (newest first).
    fn log(&self, kind: &str, text: &str, now: &str) -> io::Result<()> {
        let path = self.root.join("log.md");
        let existing =
            fs::read_to_string(&path).unwrap_or_else(|_| "# Directory Update Log\n".into());
        let day = now.get(..10).unwrap_or(now);
        let heading = format!("## {day}");
        let entry = format!("* **{kind}**: {text}\n");
        let mut out = String::with_capacity(existing.len() + entry.len() + 16);
        let mut done = false;
        for line in existing.split_inclusive('\n') {
            if !done && line.starts_with("## ") {
                if line.trim_end() == heading {
                    out.push_str(line);
                    out.push_str(&entry);
                } else {
                    out.push_str(&format!("{heading}\n{entry}\n{line}"));
                }
                done = true;
                continue;
            }
            out.push_str(line);
        }
        if !done {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("\n{heading}\n{entry}"));
        }
        atomic_write(&path, out.as_bytes(), Mode::OverwriteAs(0o600))
    }

    /// Regenerate `index.md` of the root (keeping its frontmatter) and of both folders.
    pub fn regenerate_indexes(&self) -> io::Result<()> {
        let all = self.all();
        let mut root_body = String::from("# Memory\n\n");
        for t in [Target::Memory, Target::User] {
            let mut items: Vec<&Article> = all.iter().filter(|a| a.target == t).collect();
            items.sort_by(|a, b| {
                a.title
                    .to_lowercase()
                    .cmp(&b.title.to_lowercase())
                    .then(a.id.cmp(&b.id))
            });
            let mut index = format!("# {}\n\n", section_title(t));
            for a in &items {
                index.push_str(&format!(
                    "* [{}]({}.md) - {}\n",
                    link_text(&a.title),
                    a.id,
                    a.description
                ));
            }
            atomic_write(
                &self.root.join(folder(t)).join("index.md"),
                index.as_bytes(),
                Mode::OverwriteAs(0o600),
            )?;
            let what = match t {
                Target::Memory => {
                    "Notes the agent keeps: environment facts, conventions, tool quirks, lessons"
                }
                Target::User => "Facts about the user: name, role, preferences, style",
            };
            root_body.push_str(&format!(
                "* [{}]({}/) - {what} ({} articles).\n",
                section_title(t),
                folder(t),
                items.len()
            ));
        }
        let path = self.root.join("index.md");
        let frontmatter = fs::read_to_string(&path)
            .ok()
            .and_then(|text| split_frontmatter(&text).map(|(fm, _)| format!("---\n{fm}---\n")))
            .unwrap_or_else(|| ROOT_FRONTMATTER.to_owned());
        atomic_write(
            &path,
            format!("{frontmatter}\n{root_body}").as_bytes(),
            Mode::OverwriteAs(0o600),
        )
    }
}

fn link_text(title: &str) -> String {
    title.replace('[', "\\[").replace(']', "\\]")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn article(target: Target, title: &str, body: &str) -> Article {
        Article {
            target,
            title: title.into(),
            description: format!("About {title}"),
            body: body.into(),
            tags: vec!["t".into()],
            ..Article::default()
        }
    }

    #[test]
    fn slugs_are_ascii_kebab_and_bounded() {
        assert_eq!(
            slugify("Über Café: Setup & Deploy!"),
            "uber-cafe-setup-deploy"
        );
        assert_eq!(slugify("   "), "article");
        assert_eq!(slugify(&"word ".repeat(30)).len(), 64);
        assert!(!slugify(&"ab-".repeat(40)).ends_with('-'));
    }

    #[test]
    fn slug_collisions_get_numeric_suffixes_across_folders() {
        let dir = tempfile::tempdir().unwrap();
        let mut okf = Okf::open(dir.path()).unwrap();
        let a = okf
            .insert(
                &article(Target::Memory, "Deploy steps", "x"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        let b = okf
            .insert(
                &article(Target::User, "Deploy steps", "y"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        let c = okf
            .insert(
                &article(Target::Memory, "Deploy  steps!", "z"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        assert_eq!(
            (a.as_str(), b.as_str(), c.as_str()),
            ("deploy-steps", "deploy-steps-2", "deploy-steps-3")
        );
        let long = "x".repeat(80);
        let l1 = okf
            .insert(
                &article(Target::Memory, &long, "1"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        let l2 = okf
            .insert(
                &article(Target::Memory, &long, "2"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        assert_eq!((l1.len(), l2.len()), (64, 64));
        assert!(l2.ends_with("-2"));
    }

    #[test]
    fn unknown_frontmatter_keys_survive_updates() {
        let dir = tempfile::tempdir().unwrap();
        let mut okf = Okf::open(dir.path()).unwrap();
        let id = okf
            .insert(
                &article(Target::Memory, "Editor", "Uses vim"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        let path = dir.path().join("memory").join(format!("{id}.md"));
        let text = fs::read_to_string(&path).unwrap();
        let edited = text.replacen(
            "---\n",
            "---\n# hand note\nx-acme-owner:\n  team: infra   # keep me\nsources:\n- id: s1\n  resource: https://x\n",
            1,
        );
        fs::write(&path, &edited).unwrap();
        let mut a = okf.get(&id).unwrap();
        a.body = "Uses neovim".into();
        a.tags = vec!["editor".into()];
        okf.update(&a, "2026-12-11T10:00:00.000Z").unwrap();
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("# hand note\nx-acme-owner:\n  team: infra   # keep me\nsources:\n- id: s1\n  resource: https://x\n"), "{after}");
        assert!(after.contains("tags: [\"editor\"]\n"));
        assert!(
            after.contains("title: \"Editor\"\n"),
            "unchanged keys keep their text"
        );
        assert!(after.contains(&format!(
            "generated: {{by: \"hermes-rs/{}\", at: \"2026-12-11T10:00:00.000Z\"}}",
            env!("CARGO_PKG_VERSION")
        )));
        assert!(after.ends_with("---\n\nUses neovim\n"));
        let back = okf.get(&id).unwrap();
        assert_eq!(
            (
                back.body.as_str(),
                back.tags.as_slice(),
                back.updated_at.as_deref()
            ),
            (
                "Uses neovim",
                &["editor".to_owned()][..],
                Some("2026-12-11T10:00:00.000Z")
            )
        );
    }

    #[test]
    fn indexes_and_log_regenerate_keeping_root_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        let mut okf = Okf::open(dir.path()).unwrap();
        let root_index = dir.path().join("index.md");
        assert!(
            fs::read_to_string(&root_index)
                .unwrap()
                .starts_with(ROOT_FRONTMATTER)
        );
        let custom = "---\nokf_version: \"0.3\"\ntitle: My memory\ndescription: Mine.\nlicense: CC-BY-4.0\n---\n\nstale body\n";
        fs::write(&root_index, custom).unwrap();
        let id = okf
            .insert(
                &article(Target::Memory, "Zeta", "z"),
                "2026-12-10T10:00:00.000Z",
            )
            .unwrap();
        okf.insert(
            &article(Target::Memory, "alpha", "a"),
            "2026-12-10T11:00:00.000Z",
        )
        .unwrap();
        okf.insert(
            &article(Target::User, "Name", "Name is Uli"),
            "2026-12-11T09:00:00.000Z",
        )
        .unwrap();
        okf.delete(&id, "2026-12-11T10:00:00.000Z").unwrap();
        let root = fs::read_to_string(&root_index).unwrap();
        assert_eq!(
            root,
            "---\nokf_version: \"0.3\"\ntitle: My memory\ndescription: Mine.\nlicense: CC-BY-4.0\n---\n\n# Memory\n\n\
             * [Agent notes](memory/) - Notes the agent keeps: environment facts, conventions, tool quirks, lessons (1 articles).\n\
             * [User facts](user/) - Facts about the user: name, role, preferences, style (1 articles).\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("memory/index.md")).unwrap(),
            "# Agent notes\n\n* [alpha](alpha.md) - About alpha\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("user/index.md")).unwrap(),
            "# User facts\n\n* [Name](name.md) - About Name\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("log.md")).unwrap(),
            "# Directory Update Log\n\n## 2026-12-11\n* **Deletion**: Removed Zeta (memory/zeta.md).\n* **Creation**: Added [Name](user/name.md).\n\n\
             ## 2026-12-10\n* **Creation**: Added [alpha](memory/alpha.md).\n* **Creation**: Added [Zeta](memory/zeta.md).\n"
        );
    }

    #[test]
    fn files_without_type_are_not_concepts() {
        let dir = tempfile::tempdir().unwrap();
        let okf = Okf::open(dir.path()).unwrap();
        fs::write(dir.path().join("memory/readme.md"), "# just notes\n").unwrap();
        fs::write(
            dir.path().join("memory/untyped.md"),
            "---\ntitle: x\n---\nbody\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("memory/typed.md"),
            "---\ntype: Playbook\ntags: solo\n---\nbody\n",
        )
        .unwrap();
        let all = okf.all();
        assert_eq!(all.len(), 1);
        assert_eq!(
            (
                all[0].id.as_str(),
                all[0].title.as_str(),
                all[0].tags.as_slice()
            ),
            ("typed", "typed", &["solo".to_owned()][..])
        );
    }
}
