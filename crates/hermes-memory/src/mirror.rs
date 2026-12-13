//! Mirror of an article backend into upstream `MEMORY.md` / `USER.md` (so Python Hermes sharing
//! the home sees the memory): the MEMORY index lines and the USER fact bodies as `§` entries up to
//! the char limits. `memories/.mirror-state.json` records what was mirrored; before re-mirroring,
//! entries Python added or changed since are imported as articles.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::articles::{Article, Store, derive_description, derive_title};
use crate::builtin::{ENTRY_DELIMITER, chars, file_name, parse_entries};
use crate::fsutil::{self, FileLock};
use crate::{MemoryConfig, MemoryError, Target};
use hermes_core::fsutil::{Mode, atomic_write};

pub const STATE_FILE: &str = ".mirror-state.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileState {
    /// SHA-256 of the mirrored file bytes.
    sha256: String,
    /// SHA-256 of each mirrored entry.
    entries: Vec<String>,
}

/// Entries mirrored for `target` (longest prefix of the prompt order within the char limit) and
/// the articles left out.
pub(crate) fn mirror_entries(
    store: &Store,
    cfg: &MemoryConfig,
    target: Target,
) -> Result<(Vec<String>, Vec<Article>), MemoryError> {
    let limit = cfg.char_limit(target);
    let mut entries = Vec::new();
    let mut used = 0;
    let mut rest = Vec::new();
    for a in store.sorted(target)? {
        let entry = match target {
            Target::Memory => a.mirror_entry(),
            Target::User => a.body.clone(),
        };
        let add = chars(&entry)
            + if entries.is_empty() {
                0
            } else {
                chars(ENTRY_DELIMITER)
            };
        if rest.is_empty() && used + add <= limit {
            used += add;
            entries.push(entry);
        } else {
            rest.push(a);
        }
    }
    Ok((entries, rest))
}

static INDEX_LINE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\[([^\]\n]+)\] ([^\n]+?)(?: — ([^\n]*))?$").unwrap());

/// Import one `§` entry written by Python: an edited index line updates its article's title and
/// description, anything else becomes a new article.
fn import_entry(
    store: &mut Store,
    target: Target,
    entry: &str,
    now: &str,
) -> Result<(), MemoryError> {
    if target == Target::Memory
        && let Some(c) = INDEX_LINE.captures(entry)
        && let Some(mut a) = store.get(&c[1])?.filter(|a| a.target == Target::Memory)
    {
        let (title, description) = (
            c[2].trim().to_owned(),
            c.get(3).map_or("", |m| m.as_str()).trim().to_owned(),
        );
        if a.title != title || a.description != description {
            a.title = title;
            a.description = description;
            store.update(&a, now)?;
        }
        return Ok(());
    }
    if store
        .all()?
        .iter()
        .any(|a| a.target == target && a.body == entry)
    {
        return Ok(());
    }
    let a = Article {
        target,
        title: derive_title(entry),
        description: derive_description(entry),
        body: entry.to_owned(),
        ..Article::default()
    };
    store.insert(&a, now)?;
    Ok(())
}

/// Import Python-side changes (when `import`), then rewrite both mirror files and the state.
/// Each file is handled under its upstream `.lock`; an unreadable file is left untouched.
///
/// ponytail: only additions and index-line edits flow back; an entry Python removes from the
/// mirror reappears on the next sync. Map removals to article deletes if users rely on it.
pub(crate) fn sync(
    dir: &Path,
    store: &mut Store,
    cfg: &MemoryConfig,
    now: &str,
    import: bool,
) -> Result<(), MemoryError> {
    let old_state = std::fs::read_to_string(dir.join(STATE_FILE)).ok();
    let mut state: BTreeMap<String, FileState> = old_state
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    for target in [Target::Memory, Target::User] {
        let name = file_name(target);
        let path = dir.join(name);
        let _lock = FileLock::acquire(&path)?;
        let raw = match fsutil::read_utf8_sig(&path) {
            Ok(raw) => raw,
            Err(e) => {
                tracing::warn!("{name} is unreadable ({e}); not mirroring memory into it");
                continue;
            }
        };
        let previous = state.get(name);
        if import
            && let Some(raw) = &raw
            && previous.is_none_or(|p| p.sha256 != hermes_core::sha256_hex(raw))
        {
            let mut known: HashSet<String> = previous
                .map(|p| p.entries.iter().cloned().collect())
                .unwrap_or_default();
            known.extend(
                mirror_entries(store, cfg, target)?
                    .0
                    .iter()
                    .map(hermes_core::sha256_hex),
            );
            for entry in parse_entries(raw) {
                if !known.contains(&hermes_core::sha256_hex(&entry)) {
                    import_entry(store, target, &entry, now)?;
                }
            }
        }
        let (entries, _) = mirror_entries(store, cfg, target)?;
        let text = entries.join(ENTRY_DELIMITER);
        if raw.as_deref() != Some(text.as_str()) && (raw.is_some() || !text.is_empty()) {
            atomic_write(&path, text.as_bytes(), Mode::OverwriteAs(0o600))?;
        }
        state.insert(
            name.to_owned(),
            FileState {
                sha256: hermes_core::sha256_hex(&text),
                entries: entries.iter().map(hermes_core::sha256_hex).collect(),
            },
        );
    }
    let json = serde_json::to_string_pretty(&state).map_err(std::io::Error::other)?;
    if old_state.as_deref() != Some(json.as_str()) {
        atomic_write(
            &dir.join(STATE_FILE),
            json.as_bytes(),
            Mode::OverwriteAs(0o600),
        )?;
    }
    Ok(())
}
