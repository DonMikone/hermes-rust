//! Switching the memory backend (`hermes-rs memory backend <builtin|okf|sqlite>`): originals are
//! backed up to `memories/backup-<YYYYmmddTHHMMSS>/`, existing entries/articles optionally
//! imported, and the `MEMORY.md`/`USER.md` mirror rewritten. The caller then sets
//! `hermes_rs.memory.backend`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::articles::{self, Article, Store, derive_description, derive_title};
use crate::builtin::{self, ENTRY_DELIMITER, chars, file_name};
use crate::fsutil::FileLock;
use crate::{Backend, MemoryConfig, MemoryError, Target, memories_dir, mirror};
use hermes_core::fsutil::{Mode, atomic_write};

/// Outcome of [`switch_backend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchReport {
    pub backup_dir: PathBuf,
    /// Entries/articles brought into the new backend.
    pub imported: usize,
    /// Articles that did not fit the builtin char limits (switch to builtin only).
    pub warnings: Vec<String>,
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

/// Copy `MEMORY.md`, `USER.md`, `wiki/` and `memory.db` (consistent snapshot) into a fresh
/// `backup-<stamp>` directory.
fn backup(dir: &Path, stamp: &str) -> Result<PathBuf, MemoryError> {
    let mut dest = dir.join(format!("backup-{stamp}"));
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("backup-{stamp}-{n}"));
        n += 1;
    }
    fs::create_dir_all(&dest)?;
    for name in ["MEMORY.md", "USER.md"] {
        if dir.join(name).is_file() {
            fs::copy(dir.join(name), dest.join(name))?;
        }
    }
    if dir.join("wiki").is_dir() {
        copy_dir(&dir.join("wiki"), &dest.join("wiki"))?;
    }
    if dir.join("memory.db").is_file() {
        crate::sqlite::Db::open(&dir.join("memory.db"))?.backup_to(&dest.join("memory.db"))?;
    }
    Ok(dest)
}

/// Switch from `cfg.backend` to `to`. With `import`, builtin entries become articles (or
/// articles become builtin entries up to the char limits; the rest is reported in
/// `warnings`). Without it an article store starts from its own current contents and builtin
/// starts empty (the old `MEMORY.md`/`USER.md` are only in the backup).
pub fn switch_backend(
    home: &Path,
    cfg: &MemoryConfig,
    to: Backend,
    import: bool,
) -> Result<SwitchReport, MemoryError> {
    let from = cfg.backend;
    if from == to {
        return Err(MemoryError::Other(format!(
            "memory backend is already {}",
            to.as_str()
        )));
    }
    let dir = memories_dir(home);
    hermes_core::home::mkdir_under_process_home(&dir)?;
    let now = chrono::Utc::now();
    let stamp = articles::fmt_ts(now);
    let backup_dir = backup(&dir, &now.format("%Y%m%dT%H%M%S").to_string())?;
    let _lock = FileLock::acquire(&dir.join(".articles"))?;

    // Source content, with Python-side drift folded in first for article backends.
    let mut source: Vec<Article> = Vec::new();
    if from == Backend::Builtin {
        for target in [Target::Memory, Target::User] {
            let entries = builtin::dedupe(builtin::read_file(&dir.join(file_name(target))));
            let n = entries.len() as i64;
            // Later entries are newer: keep the file order under newest-first sorting.
            source.extend(entries.into_iter().enumerate().map(|(i, body)| Article {
                target,
                title: derive_title(&body),
                description: derive_description(&body),
                updated_at: Some(articles::fmt_ts(
                    now - chrono::Duration::milliseconds(n - i as i64),
                )),
                body,
                ..Article::default()
            }));
        }
    } else {
        let mut store = Store::open(&dir, from)?;
        mirror::sync(&dir, &mut store, cfg, &stamp, true)?;
        for target in [Target::Memory, Target::User] {
            source.extend(store.sorted(target)?);
        }
    }

    let mut report = SwitchReport {
        backup_dir,
        imported: 0,
        warnings: Vec::new(),
    };
    if to == Backend::Builtin {
        for target in [Target::Memory, Target::User] {
            let limit = cfg.char_limit(target);
            let mut entries: Vec<String> = Vec::new();
            let mut used = 0;
            if import {
                for a in source.iter().filter(|a| a.target == target) {
                    let entry = if target == Target::Memory && !a.body.contains(&a.title) {
                        format!("{} — {}", a.title, a.body)
                    } else {
                        a.body.clone()
                    };
                    let add = chars(&entry)
                        + if entries.is_empty() {
                            0
                        } else {
                            chars(ENTRY_DELIMITER)
                        };
                    if entries.contains(&entry) {
                        continue;
                    }
                    if used + add <= limit {
                        used += add;
                        entries.push(entry);
                        report.imported += 1;
                    } else {
                        report.warnings.push(format!(
                            "{} article {} \"{}\" not converted: {} ({limit} chars) reached",
                            target.as_str(),
                            a.id,
                            a.title,
                            if target == Target::Memory {
                                "memory.memory_char_limit"
                            } else {
                                "memory.user_char_limit"
                            }
                        ));
                    }
                }
            }
            // Selection runs newest-first so the limit keeps recent facts; builtin files are
            // append-ordered (oldest first) like upstream, so a round trip is byte-identical.
            entries.reverse();
            let path = dir.join(file_name(target));
            let _file_lock = FileLock::acquire(&path)?;
            atomic_write(
                &path,
                entries.join(ENTRY_DELIMITER).as_bytes(),
                Mode::OverwriteAs(0o600),
            )?;
        }
        let _ = fs::remove_file(dir.join(mirror::STATE_FILE));
        return Ok(report);
    }

    let mut store = Store::open(&dir, to)?;
    if import {
        let existing = store.all()?;
        for a in &source {
            // A builtin round trip stores memory notes as `<title> — <body>`.
            if existing.iter().any(|e| {
                e.target == a.target
                    && (e.body == a.body || format!("{} — {}", e.title, e.body) == a.body)
            }) {
                continue;
            }
            store.insert(a, &stamp)?;
            report.imported += 1;
        }
    }
    mirror::sync(&dir, &mut store, cfg, &stamp, false)?;
    Ok(report)
}
