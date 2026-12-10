//! Skill usage sidecar `skills/.usage.json` + cross-process skill locks (`tools/skill_usage.py`).
//! Curator reporting/lifecycle is out of scope; this keeps the writes skill_view/skill_manage make
//! and the reads their guards need.

use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::util::*;

thread_local! {
    static HELD: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
}

/// Exclusive `flock` on `lock_path`, re-entrant within one thread (`skill_file_lock`).
pub struct SkillLock {
    path: Option<PathBuf>,
    _lock: Option<hermes_core::fsutil::FileLock>,
}

impl Drop for SkillLock {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            HELD.with(|h| h.borrow_mut().remove(&p));
        }
    }
}

pub fn is_held(path: &Path) -> bool {
    HELD.with(|h| h.borrow().contains(path))
}

pub fn skill_file_lock(lock_path: &Path) -> std::io::Result<SkillLock> {
    if is_held(lock_path) {
        return Ok(SkillLock {
            path: None,
            _lock: None,
        });
    }
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // ponytail: upstream blocks forever on flock; a 10 min ceiling turns a wedged peer into an error.
    let lock = hermes_core::fsutil::lock_exclusive(
        lock_path,
        Duration::from_secs(600),
        &format!("timed out waiting for {}", lock_path.display()),
    )?;
    HELD.with(|h| h.borrow_mut().insert(lock_path.to_path_buf()));
    Ok(SkillLock {
        path: Some(lock_path.to_path_buf()),
        _lock: Some(lock),
    })
}

pub fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
        .to_string()
}

fn usage_file(env: &Env) -> PathBuf {
    env.skills_dir().join(".usage.json")
}

fn empty_record() -> Map<String, Value> {
    let v = json!({"created_by": null, "use_count": 0, "view_count": 0, "last_used_at": null,
        "last_viewed_at": null, "patch_count": 0, "patch_generation": 0,
        "last_reused_patch_generation": 0, "last_patched_at": null, "created_at": now_iso(),
        "state": "active", "pinned": false, "archived_at": null, "first_seen_at": null});
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

/// Strict read: missing file → `{}`, damage → error.
fn load_strict(env: &Env) -> Result<Map<String, Value>, String> {
    let p = usage_file(env);
    if !p.exists() {
        return Ok(Map::new());
    }
    let text = hermes_core::fsutil::read_utf8_sig(&p).map_err(|e| e.to_string())?;
    match serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())? {
        Value::Object(m) => Ok(m.into_iter().filter(|(_, v)| v.is_object()).collect()),
        other => Err(format!(
            "{} holds a JSON {}, not an object",
            p.display(),
            type_name(&other)
        )),
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Array(_) => "list",
        Value::String(_) => "str",
        Value::Number(_) => "int",
        Value::Bool(_) => "bool",
        Value::Null => "NoneType",
        Value::Object(_) => "dict",
    }
}

pub fn load_usage(env: &Env) -> Map<String, Value> {
    load_strict(env).unwrap_or_default()
}

fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        o => o.clone(),
    }
}

fn save_usage(env: &Env, data: &Map<String, Value>) -> bool {
    let text =
        serde_json::to_string_pretty(&sorted(&Value::Object(data.clone()))).unwrap_or_default();
    hermes_core::fsutil::atomic_write(
        &usage_file(env),
        text.as_bytes(),
        hermes_core::fsutil::Mode::PreserveOr(0o644),
    )
    .is_ok()
}

fn locked_update<R>(env: &Env, op: impl FnOnce(&mut Map<String, Value>) -> (R, bool)) -> Option<R> {
    let _g = skill_file_lock(&usage_file(env).with_extension("json.lock")).ok()?;
    let mut data = load_strict(env).ok()?;
    let (r, dirty) = op(&mut data);
    if dirty && !save_usage(env, &data) {
        return None;
    }
    Some(r)
}

fn mutate<R>(env: &Env, name: &str, f: impl FnOnce(&mut Map<String, Value>) -> R) -> Option<R> {
    if name.is_empty() {
        return None;
    }
    locked_update(env, |data| {
        let rec = data
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(empty_record()));
        (f(rec.as_object_mut().expect("records are objects")), true)
    })
}

fn nn_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Bool(_)) | None => 0,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

fn bump(rec: &mut Map<String, Value>, count: &str, ts: &str) {
    let n = nn_int(rec.get(count)) + 1;
    rec.insert(count.into(), json!(n));
    rec.insert(ts.into(), Value::String(now_iso()));
}

pub fn bump_view(env: &Env, name: &str) {
    mutate(env, name, |r| bump(r, "view_count", "last_viewed_at"));
}

pub fn bump_use(env: &Env, name: &str) {
    mutate(env, name, |r| {
        let uses = nn_int(r.get("use_count"));
        let gen_ = nn_int(r.get("patch_generation"));
        let last = nn_int(r.get("last_reused_patch_generation")).min(gen_);
        let reuse_after_patch = uses > 0 && gen_ > last;
        r.insert("use_count".into(), json!(uses + 1));
        r.insert("last_used_at".into(), Value::String(now_iso()));
        r.insert("patch_generation".into(), json!(gen_));
        r.insert(
            "last_reused_patch_generation".into(),
            json!(if reuse_after_patch { gen_ } else { last }),
        );
    });
}

pub fn bump_patch(env: &Env, name: &str) {
    mutate(env, name, |r| {
        bump(r, "patch_count", "last_patched_at");
        let g = nn_int(r.get("patch_generation")) + 1;
        r.insert("patch_generation".into(), json!(g));
    });
}

/// Creation provenance: `agent` (background review, curator-managed) or `learn` (foreground).
pub fn record_created(env: &Env, name: &str, agent_created: bool) {
    mutate(env, name, |r| {
        *r = empty_record();
        r.insert(
            "created_by".into(),
            Value::String(if agent_created { "agent" } else { "learn" }.into()),
        );
    });
}

pub fn forget(env: &Env, name: &str) {
    if !name.is_empty() {
        locked_update(env, |d| ((), d.remove(name).is_some()));
    }
}

/// `get_record(...).get("pinned")`; `None` when the sidecar is unreadable.
pub fn is_pinned(env: &Env, name: &str) -> Option<bool> {
    let data = load_strict(env).ok()?;
    Some(
        data.get(name)
            .and_then(|r| r.get("pinned"))
            .is_some_and(hermes_core::config::truthy),
    )
}

/// Strict `locked` flag: an unreadable sidecar is an error, never "unlocked".
pub fn is_locked(env: &Env, name: &str) -> Result<bool, String> {
    Ok(load_strict(env)?
        .get(name)
        .and_then(|r| r.get("locked"))
        .is_some_and(hermes_core::config::truthy))
}

pub fn is_curator_managed_record(rec: Option<&Value>) -> bool {
    rec.is_some_and(|r| {
        r.get("created_by").and_then(Value::as_str) == Some("agent")
            || r.get("agent_created") == Some(&Value::Bool(true))
    })
}

fn read_lines(p: &Path) -> Vec<String> {
    hermes_core::fsutil::read_utf8_sig(p)
        .map(|t| {
            t.lines()
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// `read_skill_name`: frontmatter `name:` from the first 4000 chars, else `fallback`.
pub fn read_skill_name(skill_md: &Path, fallback: &str) -> String {
    let Ok(text) = read_skill_text(skill_md) else {
        return fallback.to_owned();
    };
    let lines: Vec<&str> = char_prefix(&text, 4000)
        .split('\n')
        .map(str::trim)
        .collect();
    let Some(start) = lines.iter().position(|l| *l == "---") else {
        return fallback.to_owned();
    };
    let block = &lines[start + 1..];
    let block = match block.iter().position(|l| *l == "---") {
        Some(e) => &block[..e],
        None => block,
    };
    block
        .iter()
        .filter_map(|l| l.strip_prefix("name:"))
        .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\''))
        .find(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback.to_owned())
}

pub fn is_bundled(env: &Env, name: &str) -> bool {
    let sk = env.skills_dir();
    read_lines(&sk.join(".bundled_manifest"))
        .iter()
        .any(|l| l.split(':').next().unwrap_or("").trim() == name)
        || read_lines(&sk.join(".curator_suppressed"))
            .iter()
            .any(|l| !l.starts_with('#') && l == name)
}

pub fn is_hub_installed(env: &Env, name: &str) -> bool {
    let sk = env.skills_dir();
    let Ok(raw) = std::fs::read(sk.join(".hub").join("lock.json")) else {
        return false;
    };
    let Some(installed) = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("installed").and_then(Value::as_object).cloned())
    else {
        return false;
    };
    if installed.contains_key(name) {
        return true;
    }
    installed
        .values()
        .filter_map(|e| e.get("install_path")?.as_str())
        .any(|ip| {
            let r = resolve(&sk.join(ip));
            r.starts_with(resolve(&sk))
                && r.join("SKILL.md").exists()
                && read_skill_name(
                    &r.join("SKILL.md"),
                    &r.file_name().unwrap_or_default().to_string_lossy(),
                ) == name
        })
}

/// Local (non-external) skill dir by frontmatter name.
fn find_skill_dir(env: &Env, name: &str) -> Option<PathBuf> {
    iter_skill_index_files(&env.skills_dir(), "SKILL.md")
        .into_iter()
        .filter(|p| !is_external_skill_path(env, p))
        .find(|p| {
            read_skill_name(
                p,
                &p.parent()
                    .and_then(|d| d.file_name())
                    .unwrap_or_default()
                    .to_string_lossy(),
            ) == name
        })
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// `archive_skill`: move a curator-managed skill to `.archive/` (background-review delete).
pub fn archive_skill(env: &Env, name: &str) -> (bool, String) {
    if is_hub_installed(env, name) {
        return (
            false,
            format!("skill '{name}' is hub-installed; never archive"),
        );
    }
    if is_bundled(env, name)
        && !env
            .config
            .get_bool("curator.prune_builtins")
            .unwrap_or(false)
    {
        return (
            false,
            format!(
                "skill '{name}' is a bundled built-in; enable curator.prune_builtins to allow pruning it"
            ),
        );
    }
    let Some(dir) = find_skill_dir(env, name) else {
        return (false, format!("skill '{name}' not found"));
    };
    let archive = env.skills_dir().join(".archive");
    if let Err(e) = std::fs::create_dir_all(&archive) {
        return (false, format!("failed to create archive dir: {e}"));
    }
    let mut dest = archive.join(name);
    if dest.exists() {
        dest = archive.join(format!(
            "{}-{}",
            dir.file_name().unwrap_or_default().to_string_lossy(),
            chrono::Utc::now().format("%Y%m%d%H%M%S")
        ));
    }
    let before = super::ledger::capture_before(env, Some(&dir));
    if let Err(e) = std::fs::rename(&dir, &dest) {
        return (false, format!("failed to archive: {e}"));
    }
    mutate(env, name, |r| {
        if r.get("state").and_then(Value::as_str) != Some("archived") {
            r.insert("state".into(), Value::String("archived".into()));
            r.insert("archived_at".into(), Value::String(now_iso()));
        }
    });
    super::ledger::record_mutation(
        env,
        "archive",
        name,
        before.unwrap_or_default(),
        Some(&dest),
        Map::new(),
    );
    (true, format!("archived to {}", dest.display()))
}
