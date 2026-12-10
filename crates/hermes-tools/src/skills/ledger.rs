//! Per-mutation skill audit ledger `skills/.curator_ledger.jsonl` with content-addressed blobs
//! under `.curator_backups/blobs/` (`tools/skill_ledger.py`). Telemetry, never a gate: every
//! write path swallows failures, except [`rollback_entry`] which fails closed.
//!
// ponytail: the curator-backup tarball fill (`fill_snapshot_from_curator_backup`) is out with the
// curator; delete captures are the on-disk package only.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::usage::skill_file_lock;
use super::util::*;

const DEFAULT_LEDGER_MAX_BYTES: i64 = 5 * 1024 * 1024;
const TRIM_LOW_WATER: f64 = 0.8;
const BLOB_GC_GRACE_SECS: u64 = 3600;
const VALID_ACTORS: &[&str] = &["curator", "agent", "user"];
const TRANSIENT_DIRS: &[&str] = &[
    ".venv",
    "venv",
    "env",
    ".env",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".git",
];

/// `{path, sha256}` manifest items.
pub type Manifest = Vec<Value>;

pub fn ledger_path(env: &Env) -> PathBuf {
    env.skills_dir().join(".curator_ledger.jsonl")
}

pub fn blobs_dir(env: &Env) -> PathBuf {
    env.home.join(".curator_backups").join("blobs")
}

fn ledger_lock(env: &Env) -> std::io::Result<super::usage::SkillLock> {
    skill_file_lock(&env.skills_dir().join(".locks").join("ledger.lock"))
}

pub fn ledger_enabled(env: &Env) -> bool {
    env.skills_cfg("ledger")
        .is_none_or(hermes_core::config::truthy)
}

fn max_ledger_bytes(env: &Env) -> i64 {
    env.skills_cfg("ledger_max_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_LEDGER_MAX_BYTES)
}

/// `derive_actor`: background review → curator, else agent.
pub fn derive_actor(env: &Env) -> &'static str {
    if env.background_review {
        "curator"
    } else {
        "agent"
    }
}

fn store_blob(env: &Env, data: &[u8]) -> std::io::Result<String> {
    let digest = hex(&Sha256::digest(data));
    let dest = blobs_dir(env).join(&digest);
    if !dest.exists() {
        fs::create_dir_all(blobs_dir(env))?;
        let tmp = dest.with_file_name(format!(".tmp-{}-{digest}", uuid8()));
        fs::write(&tmp, data)?;
        fs::rename(&tmp, &dest)?;
    }
    Ok(digest)
}

fn uuid8() -> String {
    hex(&Sha256::digest(
        format!("{:?}{}", std::time::SystemTime::now(), std::process::id()).as_bytes(),
    ))[..8]
        .to_owned()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A fresh 12-hex id (`uuid4().hex[:12]`).
pub fn new_id() -> String {
    let mut buf = [0u8; 16];
    if getrandom(&mut buf).is_err() {
        return uuid8() + &uuid8()[..4];
    }
    hex(&buf)[..12].to_owned()
}

fn getrandom(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    #[cfg(unix)]
    {
        fs::File::open("/dev/urandom")?.read_exact(buf)
    }
    #[cfg(not(unix))]
    {
        let s = Sha256::digest(
            format!(
                "{:?}{:?}",
                std::time::SystemTime::now(),
                std::thread::current().id()
            )
            .as_bytes(),
        );
        buf.copy_from_slice(&s[..buf.len()]);
        Ok(())
    }
}

pub fn read_blob(env: &Env, sha: &str) -> Option<Vec<u8>> {
    if sha.is_empty() || !sha.chars().all(|c| "0123456789abcdef".contains(c)) {
        return None;
    }
    fs::read(blobs_dir(env).join(sha)).ok()
}

/// `snapshot_paths`: every file under `root` (transient dirs skipped), stored as blobs.
pub fn snapshot_paths(env: &Env, root: Option<&Path>) -> std::io::Result<Manifest> {
    let Some(root) = root else { return Ok(vec![]) };
    let files: Vec<PathBuf> = if root.is_file() {
        vec![root.to_path_buf()]
    } else if root.is_dir() {
        rglob_files(root)
            .into_iter()
            .filter(|p| {
                let rel = p.strip_prefix(root).unwrap_or(p);
                let parts = path_parts(rel);
                !parts[..parts.len().saturating_sub(1)]
                    .iter()
                    .any(|x| TRANSIENT_DIRS.contains(&x.as_str()))
            })
            .collect()
    } else {
        vec![]
    };
    files
        .iter()
        .map(|f| {
            Ok(json!({"path": f.to_string_lossy(), "sha256": store_blob(env, &fs::read(f)?)?}))
        })
        .collect()
}

/// `capture_before`: best-effort pre-mutation capture; `None` on failure or when disabled.
pub fn capture_before(env: &Env, root: Option<&Path>) -> Option<Manifest> {
    if !ledger_enabled(env) {
        return None;
    }
    snapshot_paths(env, root)
        .inspect_err(|e| {
            tracing::warn!("skill_ledger: before-capture failed ({e}) — mutation unaffected")
        })
        .ok()
}

fn path_of(v: &Value) -> String {
    v.get("path").map(py_str).unwrap_or_default()
}

/// `_delta`: drop paths whose hash is identical on both sides.
pub fn delta(before: &[Value], after: &[Value]) -> (Manifest, Manifest) {
    let b: HashMap<String, Option<&Value>> = before
        .iter()
        .map(|i| (path_of(i), i.get("sha256")))
        .collect();
    let a: HashMap<String, Option<&Value>> = after
        .iter()
        .map(|i| (path_of(i), i.get("sha256")))
        .collect();
    let same: HashSet<&String> = b
        .iter()
        .filter(|(p, s)| a.get(*p) == Some(s))
        .map(|(p, _)| p)
        .collect();
    (
        before
            .iter()
            .filter(|i| !same.contains(&path_of(i)))
            .cloned()
            .collect(),
        after
            .iter()
            .filter(|i| !same.contains(&path_of(i)))
            .cloned()
            .collect(),
    )
}

/// `append_entry`: id, or `None` when disabled or the write failed.
pub fn append_entry(
    env: &Env,
    action: &str,
    skill: &str,
    before: Manifest,
    after: Manifest,
    actor: Option<&str>,
    evidence: Map<String, Value>,
) -> Option<String> {
    if !ledger_enabled(env) {
        return None;
    }
    let (before, after) = if action == "pre-rollback" {
        (before, after)
    } else {
        delta(&before, &after)
    };
    let entry = json!({
        "id": new_id(), "ts": super::usage::now_iso(),
        "actor": actor.filter(|a| VALID_ACTORS.contains(a)).unwrap_or(derive_actor(env)),
        "action": action, "skill": skill, "evidence": evidence, "before": before, "after": after});
    let result = (|| -> std::io::Result<()> {
        let path = ledger_path(env);
        fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        let _g = ledger_lock(env)?;
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        f.write_all((crate::pyjson::to_string(&entry) + "\n").as_bytes())?;
        drop(f);
        maintain_size(env);
        Ok(())
    })();
    match result {
        Ok(()) => entry["id"].as_str().map(str::to_owned),
        Err(e) => {
            tracing::warn!("skill_ledger: failed to append entry ({e}) — mutation unaffected");
            None
        }
    }
}

/// `record_mutation`: after-state from `after_root`, then append.
pub fn record_mutation(
    env: &Env,
    action: &str,
    skill: &str,
    before: Manifest,
    after_root: Option<&Path>,
    evidence: Map<String, Value>,
) -> Option<String> {
    if !ledger_enabled(env) {
        return None;
    }
    match snapshot_paths(env, after_root) {
        Ok(after) => append_entry(env, action, skill, before, after, None, evidence),
        Err(e) => {
            tracing::warn!("skill_ledger: record_mutation failed ({e}) — mutation unaffected");
            None
        }
    }
}

fn read_ledger(env: &Env) -> Option<Vec<u8>> {
    let raw = fs::read(ledger_path(env)).ok()?;
    let s = std::str::from_utf8(&raw).ok()?;
    Some(s.strip_prefix('\u{feff}').unwrap_or(s).as_bytes().to_vec())
}

fn rewrite_ledger(path: &Path, lines: &[Vec<u8>], op: &str) -> std::io::Result<usize> {
    let mut data = lines.join(&b"\n"[..]);
    if !lines.is_empty() {
        data.push(b'\n');
    }
    let tmp = path.with_file_name(format!(
        "{}.{op}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    fs::write(&tmp, &data)?;
    fs::rename(&tmp, path)?;
    Ok(data.len())
}

fn maintain_size(env: &Env) {
    let max = max_ledger_bytes(env);
    if max <= 0 {
        return;
    }
    let size = fs::metadata(ledger_path(env))
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    if size <= max {
        return;
    }
    let (_, _, after) = compact_locked(env);
    let low = (max as f64 * TRIM_LOW_WATER) as i64;
    if after as i64 > low && trim_oldest_locked(env, low as usize) > 0 {
        gc_blobs_locked(env);
    }
}

/// `compact_ledger`: `(entries, bytes_before, bytes_after)`.
pub fn compact_ledger(env: &Env) -> (usize, usize, usize) {
    let Ok(_g) = ledger_lock(env) else {
        return (0, 0, 0);
    };
    compact_locked(env)
}

fn compact_locked(env: &Env) -> (usize, usize, usize) {
    let Some(raw) = read_ledger(env) else {
        return (0, 0, 0);
    };
    let text = String::from_utf8_lossy(&raw).into_owned();
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut kept = 0;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Err(_) => out.push(line.as_bytes().to_vec()),
            Ok(mut row) => {
                if row.is_object()
                    && row.get("action").and_then(Value::as_str) != Some("pre-rollback")
                {
                    let b = row
                        .get("before")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let a = row
                        .get("after")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let (b, a) = delta(&b, &a);
                    row["before"] = Value::Array(b);
                    row["after"] = Value::Array(a);
                    out.push(crate::pyjson::to_string(&row).into_bytes());
                } else {
                    out.push(line.as_bytes().to_vec());
                }
                kept += 1;
            }
        }
    }
    let mut joined = out.join(&b"\n"[..]);
    if !out.is_empty() {
        joined.push(b'\n');
    }
    if joined == raw {
        return (kept, raw.len(), raw.len());
    }
    match rewrite_ledger(&ledger_path(env), &out, "compact") {
        Ok(n) => (kept, raw.len(), n),
        Err(_) => (kept, raw.len(), raw.len()),
    }
}

fn trim_oldest_locked(env: &Env, max_bytes: usize) -> usize {
    let Some(raw) = read_ledger(env) else {
        return 0;
    };
    let mut lines: Vec<&[u8]> = raw.split(|b| *b == b'\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let mut kept: Vec<Vec<u8>> = Vec::new();
    let mut size = 0;
    for line in lines.iter().rev() {
        let add = line.len() + 1;
        if !kept.is_empty() && size + add > max_bytes {
            break;
        }
        kept.push(line.to_vec());
        size += add;
    }
    kept.reverse();
    let dropped = lines.len() - kept.len();
    if dropped == 0 || rewrite_ledger(&ledger_path(env), &kept, "trim").is_err() {
        return 0;
    }
    dropped
}

/// `gc_blobs`: delete unreferenced blobs older than the grace period.
pub fn gc_blobs(env: &Env) -> (usize, u64) {
    let Ok(_g) = ledger_lock(env) else {
        return (0, 0);
    };
    gc_blobs_locked(env)
}

fn gc_blobs_locked(env: &Env) -> (usize, u64) {
    let blobs = blobs_dir(env);
    if !blobs.is_dir() {
        return (0, 0);
    }
    let Some(raw) = read_ledger(env) else {
        return (0, 0);
    };
    let mut referenced = HashSet::new();
    for line in String::from_utf8_lossy(&raw)
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
            tracing::warn!("skill_ledger: malformed ledger line; blob GC skipped");
            return (0, 0);
        };
        for k in ["before", "after"] {
            for i in row.get(k).and_then(Value::as_array).into_iter().flatten() {
                referenced.insert(i.get("sha256").map(py_str).unwrap_or_default());
            }
        }
    }
    let fresh_after =
        std::time::SystemTime::now() - std::time::Duration::from_secs(BLOB_GC_GRACE_SECS);
    let (mut deleted, mut freed) = (0, 0);
    for e in fs::read_dir(&blobs).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file()
            || referenced.contains(&name)
            || md.modified().is_ok_and(|m| m > fresh_after)
        {
            continue;
        }
        if fs::remove_file(e.path()).is_ok() {
            deleted += 1;
            freed += md.len();
        }
    }
    (deleted, freed)
}

/// `list_entries`: newest first.
pub fn list_entries(env: &Env, skill: Option<&str>, limit: Option<usize>) -> Vec<Value> {
    let Some(raw) = read_ledger(env) else {
        return vec![];
    };
    let mut rows: Vec<Value> = String::from_utf8_lossy(&raw)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| {
            r.is_object() && skill.is_none_or(|s| r.get("skill").and_then(Value::as_str) == Some(s))
        })
        .collect();
    rows.reverse();
    if let Some(n) = limit {
        rows.truncate(n);
    }
    rows
}

fn within(root: &Path, p: &Path) -> bool {
    hermes_core::home::apply_pardir(p).starts_with(hermes_core::home::apply_pardir(root))
}

/// `rollback_entry`: restore the before-state of one entry (fail closed).
pub fn rollback_entry(env: &Env, entry_id: &str) -> (bool, String) {
    let Some(entry) = list_entries(env, None, None)
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(entry_id))
    else {
        return (false, format!("no ledger entry with id '{entry_id}'"));
    };
    let before = entry
        .get("before")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let after = entry
        .get("after")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for i in before.iter().chain(&after) {
        let p = PathBuf::from(path_of(i));
        if !within(&env.home, &p) {
            return (
                false,
                format!(
                    "refusing rollback: entry references a path outside {}: {}",
                    env.home.display(),
                    p.display()
                ),
            );
        }
    }
    for i in &before {
        let sha = i.get("sha256").map(py_str).unwrap_or_default();
        if read_blob(env, &sha).is_none() {
            return (
                false,
                format!(
                    "missing blob {sha} for {}; rollback aborted, nothing was changed",
                    path_of(i)
                ),
            );
        }
    }
    let skill = entry.get("skill").map(py_str).unwrap_or_else(|| "?".into());
    let mut touched: Vec<String> = before
        .iter()
        .chain(&after)
        .map(path_of)
        .filter(|p| !p.is_empty())
        .collect();
    touched.sort();
    touched.dedup();
    let safety: Result<Manifest, std::io::Error> = touched
        .iter()
        .filter(|p| Path::new(p).is_file())
        .map(|p| Ok(json!({"path": p, "sha256": store_blob(env, &fs::read(p)?)?})))
        .collect();
    let safety = match safety {
        Ok(s) => s,
        Err(e) => {
            return (
                false,
                format!(
                    "pre-rollback safety capture failed ({e}); rollback aborted and current skills were not changed"
                ),
            );
        }
    };
    let mut ev = Map::new();
    ev.insert("rollback_target".into(), Value::String(entry_id.into()));
    let Some(safety_id) = append_entry(
        env,
        "pre-rollback",
        &skill,
        safety.clone(),
        safety.clone(),
        None,
        ev.clone(),
    ) else {
        return (false, "pre-rollback safety capture failed (ledger disabled or unwritable); rollback aborted and current skills were not changed".into());
    };
    let before_paths: HashSet<String> = before.iter().map(path_of).collect();
    for i in &before {
        let p = PathBuf::from(path_of(i));
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let blob =
            read_blob(env, &i.get("sha256").map(py_str).unwrap_or_default()).unwrap_or_default();
        let _ = fs::write(&p, blob);
    }
    let mut removed = 0;
    for i in &after {
        let p = path_of(i);
        if !p.is_empty()
            && !before_paths.contains(&p)
            && Path::new(&p).is_file()
            && fs::remove_file(&p).is_ok()
        {
            removed += 1;
        }
    }
    ev.insert("restored".into(), json!(before.len()));
    ev.insert("removed".into(), json!(removed));
    append_entry(env, "rollback", &skill, safety, before.clone(), None, ev);
    (
        true,
        format!(
            "rolled back entry {entry_id} ({} on '{skill}'): {} file(s) restored, {removed} removed. Safety entry {safety_id} captured the pre-rollback state.",
            entry.get("action").map(py_str).unwrap_or_default(),
            before.len()
        ),
    )
}
