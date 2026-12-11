//! Filesystem checkpoints (upstream `agent/checkpoints/manager.py`, `pruning.py`, `refs.py`):
//! transparent snapshots of a working directory in one shared shadow git store under
//! `<home>/checkpoints/store`, taken once per turn before `write_file` / `patch` / destructive
//! terminal commands, listed, diffed and restored by `/rollback` and `/diff session`.
//!
//! Layout (byte-compatible with upstream): `store/` is a bare repo with `refs/hermes/<hash16>` per
//! project, `indexes/<hash16>` per-project index, `projects/<hash16>.json` metadata and
//! `ledgers/<hash16>.json` (agent-write ledger for safe restores); `info/exclude` holds
//! [`DEFAULT_EXCLUDES`]. Git runs with `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE` and the user's
//! global/system config disabled, so nothing leaks into the project.

use crate::files::tracking::hex;
use crate::files::v4a::py_repr;
use hermes_core::Config;
use hermes_state::now;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const STORE_DIRNAME: &str = "store";
const REFS_PREFIX: &str = "refs/hermes";
/// Commit-body line carrying a snapshot's exact take time.
pub const TAKEN_AT_TRAILER: &str = "Hermes-Taken-At";
const LEGACY_PREFIX: &str = "legacy-";
const PRUNE_MARKER_NAME: &str = ".last_prune";
const GC_PENDING_NAME: &str = ".gc-pending";
const LEDGER_MAX_ENTRIES: usize = 2000;
const MAX_FILES: usize = 50_000;
const MIN_HASH: usize = 4;

/// `DEFAULT_EXCLUDES` (written to the store's `info/exclude`).
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "node_modules/",
    "dist/",
    "build/",
    "target/",
    "out/",
    ".next/",
    ".nuxt/",
    "__pycache__/",
    "*.pyc",
    "*.pyo",
    ".cache/",
    ".pytest_cache/",
    ".mypy_cache/",
    ".ruff_cache/",
    "coverage/",
    ".coverage",
    ".venv/",
    "venv/",
    "env/",
    ".git/",
    ".hg/",
    ".svn/",
    ".worktrees/",
    "*.so",
    "*.dylib",
    "*.dll",
    "*.o",
    "*.a",
    "*.jar",
    "*.class",
    "*.exe",
    "*.obj",
    "*.mp4",
    "*.mov",
    "*.mkv",
    "*.webm",
    "*.zip",
    "*.tar",
    "*.tar.gz",
    "*.tgz",
    "*.7z",
    "*.rar",
    "*.iso",
    ".env",
    ".env.*",
    ".env.local",
    ".env.*.local",
    ".DS_Store",
    "Thumbs.db",
    "*.log",
    "chrome_cdp_profile/",
    "agent-browser-chrome-*/",
];

fn git_timeout() -> Duration {
    let secs = std::env::var("HERMES_CHECKPOINT_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30);
    Duration::from_secs(secs.clamp(10, 60))
}

// ── validation ────────────────────────────────────────────────────────────────────────────

/// `_validate_commit_hash`: an error string, or None for a usable 4–64 hex hash.
pub fn validate_commit_hash(h: &str) -> Option<String> {
    if h.trim().is_empty() {
        return Some("Empty commit hash".into());
    }
    if h.starts_with('-') {
        return Some(format!(
            "Invalid commit hash (must not start with '-'): {}",
            py_repr(h)
        ));
    }
    if !(4..=64).contains(&h.len()) || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!(
            "Invalid commit hash (expected 4-64 hex characters): {}",
            py_repr(h)
        ));
    }
    None
}

/// `_validate_file_path`: relative and confined to `working_dir`.
pub fn validate_file_path(file_path: &str, working_dir: &Path) -> Option<String> {
    if file_path.trim().is_empty() {
        return Some("Empty file path".into());
    }
    if Path::new(file_path).is_absolute() {
        return Some(format!(
            "File path must be relative, got absolute path: {}",
            py_repr(file_path)
        ));
    }
    let root = normalize(working_dir);
    if !normalize(&root.join(file_path)).starts_with(&root) {
        return Some(format!(
            "File path escapes the working directory via traversal: {}",
            py_repr(file_path)
        ));
    }
    None
}

// ── paths ─────────────────────────────────────────────────────────────────────────────────

/// `Path.expanduser().resolve()` (lenient: a missing tail is normalized lexically).
fn normalize(p: &Path) -> PathBuf {
    let expanded = crate::terminal::env::expand_tilde(&p.to_string_lossy());
    crate::files::safety::resolve_lenient(Path::new(&expanded))
}

/// `_project_hash`: `sha256(abs_path)[:16]`.
pub fn project_hash(working_dir: &Path) -> String {
    let d = Sha256::digest(normalize(working_dir).to_string_lossy().as_bytes());
    hex(&d)[..16].to_string()
}

fn ref_name(dir_hash: &str) -> String {
    format!("{REFS_PREFIX}/{dir_hash}")
}

fn hash_file(p: &Path) -> Option<String> {
    let mut f = fs::File::open(p).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(hex(&h.finalize()))
}

/// `_store_pathspecs`: the base and its lock file relative to `working_dir` (empty when outside).
fn store_pathspecs(base: &Path, working_dir: &Path) -> Vec<String> {
    let (base, wd) = (normalize(base), normalize(working_dir));
    let Ok(rel) = base.strip_prefix(&wd) else {
        return Vec::new();
    };
    if rel.as_os_str().is_empty() {
        return Vec::new();
    }
    let name = rel
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lock = rel.with_file_name(format!(".{name}.lock"));
    vec![posix(rel), posix(&lock)]
}

fn posix(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn exclude_store_args(base: &Path, working_dir: &Path) -> Vec<String> {
    let paths = store_pathspecs(base, working_dir);
    if paths.is_empty() {
        return Vec::new();
    }
    std::iter::once("--".to_string())
        .chain(paths.into_iter().map(|p| format!(":(exclude){p}")))
        .collect()
}

fn stage_all_args(base: &Path, working_dir: &Path) -> Vec<String> {
    let mut a = vec!["add".to_string(), "-A".to_string()];
    a.extend(exclude_store_args(base, working_dir));
    a
}

/// `_gitlink_paths` from `ls-tree -r -z` output.
fn gitlink_paths(ls_tree_z: &str) -> Vec<String> {
    ls_tree_z
        .split('\0')
        .filter(|r| r.starts_with("160000 commit "))
        .filter_map(|r| r.split_once('\t').map(|(_, p)| p.to_string()))
        .collect()
}

fn uncaptured_note(nested: &[String]) -> String {
    let shown = nested
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = if nested.len() > 3 {
        format!(" (+{})", nested.len() - 3)
    } else {
        String::new()
    };
    format!(" [nested git repos not captured: {shown}{more}]")
}

/// `_too_broad`: `/`, the user's home and every ancestor of it.
fn too_broad(abs_dir: &Path) -> bool {
    if abs_dir == Path::new("/") {
        return true;
    }
    let Some(home) = std::env::var_os("HOME").map(|h| normalize(Path::new(&h))) else {
        return false;
    };
    home.ancestors().any(|a| a == abs_dir)
}

/// Minimal `fnmatch.fnmatchcase` (`*`, `?`) for the default exclude patterns.
fn fnmatch(name: &str, pat: &str) -> bool {
    let (n, p): (Vec<char>, Vec<char>) = (name.chars().collect(), pat.chars().collect());
    let (mut i, mut j, mut star, mut mark) = (0usize, 0usize, None::<usize>, 0usize);
    while i < n.len() {
        if j < p.len() && (p[j] == '?' || p[j] == n[i]) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == '*' {
            star = Some(j);
            mark = i;
            j += 1;
        } else if let Some(s) = star {
            j = s + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < p.len() && p[j] == '*' {
        j += 1;
    }
    j == p.len()
}

/// `_dir_file_count`: checkpoint candidates, pruning the default excludes (stops past the cap).
fn dir_file_count(root: &Path) -> usize {
    let dirs: Vec<&str> = DEFAULT_EXCLUDES
        .iter()
        .filter_map(|p| p.strip_suffix('/'))
        .collect();
    let files: Vec<&str> = DEFAULT_EXCLUDES
        .iter()
        .copied()
        .filter(|p| !p.ends_with('/'))
        .collect();
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !dirs.iter().chain(&files).any(|p| fnmatch(&name, p)) {
                    stack.push(e.path());
                }
            } else if !files.iter().any(|p| fnmatch(&name, p)) {
                count += 1;
            }
            if count > MAX_FILES {
                return count;
            }
        }
    }
    count
}

fn dir_size_bytes(p: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

// ── git ───────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Git<'a> {
    store: &'a Path,
    wd: &'a Path,
    index: Option<&'a Path>,
    extra: &'a [(&'a str, &'a str)],
    timeout: Duration,
}

impl<'a> Git<'a> {
    fn new(store: &'a Path, wd: &'a Path) -> Self {
        Git {
            store,
            wd,
            index: None,
            extra: &[],
            timeout: git_timeout(),
        }
    }
    fn index(mut self, i: &'a Path) -> Self {
        self.index = Some(i);
        self
    }
    fn env(mut self, e: &'a [(&'a str, &'a str)]) -> Self {
        self.extra = e;
        self
    }
    fn long(mut self) -> Self {
        self.timeout *= 2;
        self
    }

    /// `_run_git`: `(ok, stdout, stderr)`; stdout is trimmed unless the call is `-z`.
    fn run<S: AsRef<str>>(&self, args: &[S]) -> (bool, String, String) {
        let wd = normalize(self.wd);
        if !wd.is_dir() {
            let msg = if wd.exists() {
                format!("working directory is not a directory: {}", wd.display())
            } else {
                format!("working directory not found: {}", wd.display())
            };
            return (false, String::new(), msg);
        }
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let mut cmd = Command::new("git");
        cmd.args(&args)
            .current_dir(&wd)
            .env("GIT_DIR", self.store)
            .env("GIT_WORK_TREE", &wd)
            .env_remove("GIT_NAMESPACE")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env("GIT_CONFIG_GLOBAL", null_device())
            .env("GIT_CONFIG_SYSTEM", null_device())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match self.index {
            Some(i) => cmd.env("GIT_INDEX_FILE", i),
            None => cmd.env_remove("GIT_INDEX_FILE"),
        };
        for (k, v) in self.extra {
            cmd.env(k, v);
        }
        let z = args.contains(&"-z");
        run_with_timeout(cmd, self.timeout, z, &args)
    }
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn run_with_timeout(
    mut cmd: Command,
    timeout: Duration,
    z: bool,
    args: &[&str],
) -> (bool, String, String) {
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                false,
                String::new(),
                "git is not installed or not on PATH".into(),
            );
        }
        Err(e) => return (false, String::new(), e.to_string()),
    };
    fn drain<R: Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    }
    let (so, se) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let out = String::from_utf8_lossy(&so.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&se.join().unwrap_or_default())
        .trim()
        .to_string();
    let Some(status) = status else {
        return (
            false,
            String::new(),
            format!(
                "git timed out after {}s: git {}",
                timeout.as_secs(),
                args.join(" ")
            ),
        );
    };
    let out = if z { out } else { out.trim().to_string() };
    if !status.success() {
        tracing::debug!("checkpoint git {} failed: {err}", args.join(" "));
    }
    (status.success(), out, err)
}

// ── store ─────────────────────────────────────────────────────────────────────────────────

/// `_migrate_legacy_store`: move pre-v2 per-project repos into `legacy-<ts>/`.
fn migrate_legacy_store(base: &Path) {
    let Ok(rd) = fs::read_dir(base) else { return };
    let mut legacy: Option<PathBuf> = None;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == STORE_DIRNAME || name == PRUNE_MARKER_NAME || name.starts_with(LEGACY_PREFIX) {
            continue;
        }
        let root = legacy.get_or_insert_with(|| {
            let dir = base.join(format!(
                "{LEGACY_PREFIX}{}",
                chrono::Local::now().format("%Y%m%d-%H%M%S")
            ));
            let _ = fs::create_dir_all(&dir);
            dir
        });
        if let Err(err) = fs::rename(e.path(), root.join(&name)) {
            tracing::warn!("Could not archive legacy checkpoint {name}: {err}");
        }
    }
}

fn write_default_excludes(store: &Path) {
    let p = store.join("info").join("exclude");
    let text = DEFAULT_EXCLUDES.join("\n") + "\n";
    if fs::read_to_string(&p).ok().as_deref() == Some(text.as_str()) {
        return;
    }
    let _ = fs::create_dir_all(store.join("info"));
    let _ = fs::write(&p, text);
}

/// `_init_store`: an error string, or None once the store is usable.
fn init_store(store: &Path) -> Option<String> {
    let base = store.parent().unwrap_or(store);
    if !store.exists() {
        if let Err(e) = fs::create_dir_all(base) {
            return Some(format!("Could not create checkpoint base: {e}"));
        }
        migrate_legacy_store(base);
    }
    if store.join("HEAD").exists() {
        write_default_excludes(store);
        return None;
    }
    let _ = fs::create_dir_all(store.join("indexes"));
    let _ = fs::create_dir_all(store.join("projects"));
    let mut cmd = Command::new("git");
    cmd.arg("init")
        .arg("--bare")
        .arg(store)
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_SYSTEM", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for k in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(k);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (ok, _, err) = run_with_timeout(cmd, git_timeout(), false, &["init", "--bare"]);
    if !ok {
        return Some(format!("Shadow store init failed: {err}"));
    }
    let g = Git::new(store, base);
    for (k, v) in [
        ("user.email", "hermes@local"),
        ("user.name", "Hermes Checkpoint"),
        ("commit.gpgsign", "false"),
        ("tag.gpgSign", "false"),
        ("gc.auto", "0"),
    ] {
        g.run(&["config", k, v]);
    }
    write_default_excludes(store);
    None
}

fn meta_path(store: &Path, dir_hash: &str) -> PathBuf {
    store.join("projects").join(format!("{dir_hash}.json"))
}

#[cfg(unix)]
fn volume_evidence(wd: &Path) -> Map<String, Value> {
    use std::os::unix::fs::MetadataExt;
    let mut m = Map::new();
    if wd.exists()
        && let Some(md) = wd.parent().and_then(|p| fs::metadata(p).ok())
        && md.dev() != 0
        && md.ino() != 0
    {
        m.insert("workdir_parent_dev".into(), md.dev().into());
        m.insert("workdir_parent_ino".into(), md.ino().into());
    }
    m
}

#[cfg(not(unix))]
fn volume_evidence(_: &Path) -> Map<String, Value> {
    // ponytail: no directory identity on Windows (upstream reads zero st_ino there too).
    Map::new()
}

/// `_touch_project` / `_register_project`: `projects/<hash>.json` with workdir and timestamps.
fn touch_project(store: &Path, wd: &Path) {
    let p = meta_path(store, &project_hash(wd));
    let mut meta: Map<String, Value> = fs::read_to_string(&p)
        .ok()
        .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    let t = now();
    meta.insert("workdir".into(), normalize(wd).to_string_lossy().into());
    meta.insert("last_touch".into(), t.into());
    meta.entry("created_at").or_insert(t.into());
    meta.extend(volume_evidence(&normalize(wd)));
    let _ = fs::create_dir_all(store.join("projects"));
    let _ = fs::write(&p, Value::Object(meta).to_string());
}

fn list_projects(store: &Path) -> Vec<Map<String, Value>> {
    let Ok(rd) = fs::read_dir(store.join("projects")) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let mut m: Map<String, Value> =
                serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok()?;
            let stem = e.path().file_stem()?.to_string_lossy().into_owned();
            m.insert("_hash".into(), stem.into());
            Some(m)
        })
        .collect()
}

fn ledger_path(store: &Path, dir_hash: &str) -> PathBuf {
    store.join("ledgers").join(format!("{dir_hash}.json"))
}

fn load_ledger(store: &Path, dir_hash: &str) -> Map<String, Value> {
    fs::read_to_string(ledger_path(store, dir_hash))
        .ok()
        .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_ledger(store: &Path, dir_hash: &str, mut ledger: Map<String, Value>) {
    if ledger.len() > LEDGER_MAX_ENTRIES {
        let mut items: Vec<(String, Value)> = ledger.into_iter().collect();
        let ts = |v: &Value| v.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        items.sort_by(|a, b| ts(&b.1).total_cmp(&ts(&a.1)));
        items.truncate(LEDGER_MAX_ENTRIES);
        ledger = items.into_iter().collect();
    }
    let p = ledger_path(store, dir_hash);
    let _ = fs::create_dir_all(p.parent().unwrap_or(store));
    let tmp = p.with_extension("json.tmp");
    if fs::write(&tmp, Value::Object(ledger).to_string()).is_ok() {
        let _ = fs::rename(&tmp, &p);
    }
}

/// `store_lock`: one whole operation at a time across processes (non-blocking; busy → error).
fn store_lock(base: &Path) -> Result<fs::File, String> {
    let base = normalize(base);
    let parent = base.parent().unwrap_or(Path::new("."));
    let _ = fs::create_dir_all(parent);
    let name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join(format!(".{name}.lock")))
        .map_err(|e| e.to_string())?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(fs::TryLockError::WouldBlock) => {
            Err(format!("checkpoint store is busy: {}", base.display()))
        }
        Err(fs::TryLockError::Error(e)) => Err(e.to_string()),
    }
}

// ── pruning ───────────────────────────────────────────────────────────────────────────────

struct Pruner<'a> {
    store: &'a Path,
    wd: &'a Path,
}

impl Pruner<'_> {
    fn git(&self, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
        let (ok, out, err) = Git::new(self.store, self.wd).env(env).run(args);
        if ok {
            Ok(out)
        } else {
            Err(format!("checkpoint {} failed: {err}", args[0]))
        }
    }

    fn commits(&self, r: &str) -> Result<Vec<String>, String> {
        let c: Vec<String> = self
            .git(&["rev-list", "--reverse", r], &[])?
            .lines()
            .map(str::to_owned)
            .collect();
        if c.is_empty() {
            return Err(format!("checkpoint ref has no readable history: {r}"));
        }
        Ok(c)
    }

    fn rewrite(&self, r: &str, original: &[String], keep: &[String]) -> Result<(), String> {
        let mut parent: Option<String> = None;
        for sha in keep {
            let meta = self.git(&["log", "-1", "--format=%T%x00%aI%x00%cI%x00%B", sha], &[])?;
            let f: Vec<&str> = meta.splitn(4, '\0').collect();
            let [tree, ad, cd, msg] = f[..] else {
                return Err(format!("invalid checkpoint metadata: {sha}"));
            };
            let mut args = vec!["commit-tree", tree, "--no-gpg-sign", "-m", msg];
            if let Some(p) = &parent {
                args.extend(["-p", p.as_str()]);
            }
            let made = self.git(
                &args,
                &[("GIT_AUTHOR_DATE", ad), ("GIT_COMMITTER_DATE", cd)],
            )?;
            if made.is_empty() {
                return Err("commit-tree returned no checkpoint identity".into());
            }
            parent = Some(made);
        }
        let Some(tip) = parent else {
            return Err("cannot remove a project's last snapshot".into());
        };
        self.git(&["update-ref", r, &tip, &original[original.len() - 1]], &[])?;
        let _ = fs::File::create(self.store.join(GC_PENDING_NAME));
        Ok(())
    }

    /// Snapshot-count budget on the take path (gc deferred to the periodic prune).
    fn trim(&self, r: &str, keep: usize) -> Result<(), String> {
        let c = self.commits(r)?;
        let keep = keep.max(1);
        if c.len() > keep {
            self.rewrite(r, &c, &c[c.len() - keep..])?;
        }
        Ok(())
    }

    /// Over the size cap: drop the oldest snapshot of every project once (never while a gc is pending).
    fn drop_one_round(&self, cap: u64) -> Result<bool, String> {
        if cap == 0
            || self.store.join(GC_PENDING_NAME).exists()
            || dir_size_bytes(self.store) <= cap
        {
            return Ok(false);
        }
        let mut changed = false;
        for r in self
            .git(&["for-each-ref", "--format=%(refname)", REFS_PREFIX], &[])?
            .lines()
        {
            let c = self.commits(r)?;
            if c.len() > 1 {
                self.rewrite(r, &c, &c[1..])?;
                changed = true;
            }
        }
        Ok(changed)
    }
}

// ── manager ───────────────────────────────────────────────────────────────────────────────

/// One agent's checkpoint manager (`CheckpointManager`).
pub struct CheckpointManager {
    pub enabled: bool,
    pub max_snapshots: usize,
    pub max_total_size_mb: u64,
    pub max_file_size_mb: u64,
    /// `<home>/checkpoints`.
    pub base: PathBuf,
    checkpointed: Mutex<HashSet<PathBuf>>,
}

/// A config number (int or numeric string) or `default`.
fn num(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

impl CheckpointManager {
    pub fn new(
        home: &Path,
        enabled: bool,
        max_snapshots: i64,
        max_total_size_mb: i64,
        max_file_size_mb: i64,
    ) -> Self {
        CheckpointManager {
            enabled,
            max_snapshots: max_snapshots.max(1) as usize,
            max_total_size_mb: max_total_size_mb.max(0) as u64,
            max_file_size_mb: max_file_size_mb.max(0) as u64,
            base: home.join("checkpoints"),
            checkpointed: Mutex::new(HashSet::new()),
        }
    }

    /// `checkpoint_agent_kwargs` + `resolve_checkpoints_enabled`: the `checkpoints` section (the
    /// legacy bare bool too) with `HERMES_TUI_CHECKPOINTS` winning when set.
    pub fn from_config(config: &Config, home: &Path) -> Self {
        let section = config.get("checkpoints");
        let (enabled, cfg) = match section {
            Some(Value::Bool(b)) => (*b, None),
            Some(Value::Object(m)) => (
                m.get("enabled").is_some_and(hermes_core::config::truthy),
                Some(m),
            ),
            _ => (false, None),
        };
        let enabled = match std::env::var("HERMES_TUI_CHECKPOINTS") {
            Ok(v) => matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Err(_) => enabled,
        };
        let get = |k: &str, d: i64| num(cfg.and_then(|m| m.get(k)), d);
        Self::new(
            home,
            enabled,
            get("max_snapshots", 20),
            get("max_total_size_mb", 500),
            get("max_file_size_mb", 10),
        )
    }

    fn store(&self) -> PathBuf {
        self.base.join(STORE_DIRNAME)
    }

    /// Reset the per-turn dedup (once per turn).
    pub fn new_turn(&self) {
        self.checkpointed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// `unsupported_backend_reason`: host checkpoints refused for a container terminal backend.
    pub fn unsupported_backend_reason(config: &Config) -> Option<String> {
        let backend = std::env::var("TERMINAL_ENV").ok().unwrap_or_else(|| {
            config
                .get_str("terminal.backend")
                .unwrap_or("local")
                .to_string()
        });
        crate::terminal::env::is_container_backend(&backend).then(|| {
            format!(
                "Checkpoints are not taken for terminal.backend={backend}: file paths belong to the container, not this host."
            )
        })
    }

    /// `ensure_checkpoint`: snapshot `working_dir` once per turn; never fails the caller.
    pub fn ensure_checkpoint(&self, working_dir: &Path, reason: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let abs = normalize(working_dir);
        if too_broad(&abs) {
            return false;
        }
        if !self
            .checkpointed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(abs.clone())
        {
            return false;
        }
        match store_lock(&self.base) {
            Ok(_lock) => self.take(&abs, reason, true),
            Err(e) => {
                tracing::debug!("Checkpoint failed (non-fatal): {e}");
                false
            }
        }
    }

    /// `record_agent_write`: the content hash of a file Hermes just wrote (agent-write ledger).
    pub fn record_agent_write(&self, file_path: &Path) {
        if !self.enabled {
            return;
        }
        let path = normalize(file_path);
        let Some(digest) = hash_file(&path) else {
            return;
        };
        let Ok(_lock) = store_lock(&self.base) else {
            return;
        };
        let store = self.store();
        let key = self.ledger_key(&path);
        let mut ledger = load_ledger(&store, &key);
        ledger.insert(
            path.to_string_lossy().into(),
            json!({"sha256": digest, "ts": now()}),
        );
        save_ledger(&store, &key, ledger);
    }

    fn ledger_key(&self, path: &Path) -> String {
        project_hash(&self.get_working_dir_for_path(path))
    }

    /// `get_working_dir_for_path`: the nearest checkpointed root, else the nearest project marker
    /// below the home directory, else the file's directory.
    pub fn get_working_dir_for_path(&self, file_path: &Path) -> PathBuf {
        let path = normalize(file_path);
        let candidate = if path.is_dir() {
            path.clone()
        } else {
            path.parent().map(Path::to_path_buf).unwrap_or(path.clone())
        };
        let owner = list_projects(&self.store())
            .into_iter()
            .filter_map(|m| m.get("workdir").and_then(Value::as_str).map(PathBuf::from))
            .filter(|r| candidate.starts_with(r))
            .max_by_key(|r| r.components().count());
        if let Some(o) = owner {
            return o;
        }
        const MARKERS: &[&str] = &[
            ".git",
            "pyproject.toml",
            "package.json",
            "Cargo.toml",
            "go.mod",
            "Makefile",
            "pom.xml",
            ".hg",
            "Gemfile",
        ];
        let home = std::env::var_os("HOME").map(|h| normalize(Path::new(&h)));
        let broad = |p: &Path| home.as_ref().is_some_and(|h| h.ancestors().any(|a| a == p));
        let mut check = candidate.clone();
        while let Some(parent) = check.parent().map(Path::to_path_buf) {
            if broad(&check) {
                break;
            }
            if MARKERS.iter().any(|m| check.join(m).exists()) {
                return check;
            }
            check = parent;
        }
        candidate
    }

    /// `checkpoint_taken_at` (`undo_hint.py`): `(when, exact)` from the commit's take-time line,
    /// else its git author second (`exact` false); None when unreadable.
    pub fn checkpoint_taken_at(&self, cwd: &Path, commit: &str) -> Option<(f64, bool)> {
        let store = self.store();
        if commit.is_empty() || !store.join("HEAD").exists() {
            return None;
        }
        let abs = normalize(cwd);
        let (ok, out, _) = Git::new(&store, &abs).run(&["log", "-1", "--format=%at%x00%B", commit]);
        if !ok {
            return None;
        }
        let (second, body) = out.split_once('\0').unwrap_or((out.as_str(), ""));
        for line in body.lines() {
            if let Some((k, v)) = line.split_once(':')
                && k.trim() == TAKEN_AT_TRAILER
                && let Ok(when) = v.trim().parse::<f64>()
            {
                return Some((when, true));
            }
        }
        second.trim().parse::<u64>().ok().map(|s| (s as f64, false))
    }

    /// `list_checkpoints`: newest first, `max_snapshots` at most.
    pub fn list_checkpoints(&self, working_dir: &Path) -> Vec<Map<String, Value>> {
        let abs = normalize(working_dir);
        let store = self.store();
        if !store.join("HEAD").exists() {
            return Vec::new();
        }
        let g = Git::new(&store, &abs);
        let r = ref_name(&project_hash(&abs));
        let n = self.max_snapshots.to_string();
        let (ok, out, _) = g.run(&["log", &r, "--format=%H|%h|%aI|%s", "-n", &n]);
        if !ok || out.is_empty() {
            return Vec::new();
        }
        out.lines()
            .filter_map(|line| {
                let p: Vec<&str> = line.splitn(4, '|').collect();
                let [h, short, ts, reason] = p[..] else {
                    return None;
                };
                let mut e = Map::new();
                e.insert("hash".into(), h.into());
                e.insert("short_hash".into(), short.into());
                e.insert("timestamp".into(), ts.into());
                e.insert("reason".into(), reason.into());
                e.insert("files_changed".into(), 0.into());
                e.insert("insertions".into(), 0.into());
                e.insert("deletions".into(), 0.into());
                let (sok, stat, _) = g.run(&["diff", "--shortstat", &format!("{h}~1"), h]);
                if sok && !stat.is_empty() {
                    parse_shortstat(&stat, &mut e);
                }
                Some(e)
            })
            .collect()
    }

    /// `list_all_checkpoints`: every registered project, newest first, with `workdir`.
    pub fn list_all_checkpoints(&self) -> Vec<Map<String, Value>> {
        let mut out = Vec::new();
        for meta in list_projects(&self.store()) {
            let Some(wd) = meta
                .get("workdir")
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
            else {
                continue;
            };
            for mut e in self.list_checkpoints(Path::new(wd)) {
                e.insert("workdir".into(), wd.into());
                out.push(e);
            }
        }
        out.sort_by(|a, b| {
            let ts = |m: &Map<String, Value>| {
                m.get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            ts(b).cmp(&ts(a))
        });
        out
    }

    /// `diff`: a checkpoint against the working tree (`{success, stat, diff}` or `{success, error}`).
    pub fn diff(&self, working_dir: &Path, commit_hash: &str) -> Map<String, Value> {
        match store_lock(&self.base) {
            Ok(_lock) => self.diff_locked(working_dir, commit_hash),
            Err(e) => fail(&e),
        }
    }

    fn diff_locked(&self, working_dir: &Path, commit_hash: &str) -> Map<String, Value> {
        if let Some(e) = validate_commit_hash(commit_hash) {
            return fail(&e);
        }
        let abs = normalize(working_dir);
        let store = self.store();
        if !store.join("HEAD").exists() {
            return fail("No checkpoints exist for this directory");
        }
        let g = Git::new(&store, &abs);
        if !g.run(&["cat-file", "-t", commit_hash]).0 {
            return fail(&format!("Checkpoint '{commit_hash}' not found"));
        }
        let dh = project_hash(&abs);
        let index = store.join("indexes").join(&dh);
        let gi = Git::new(&store, &abs).index(&index);
        gi.long().run(&stage_all_args(&self.base, &abs));
        let excl = exclude_store_args(&self.base, &abs);
        let mut stat_args = vec![
            "diff".into(),
            "--stat".into(),
            commit_hash.to_string(),
            "--cached".into(),
        ];
        stat_args.extend(excl.iter().cloned());
        let (ok_stat, stat, _) = gi.run(&stat_args);
        let mut diff_args = vec![
            "diff".into(),
            commit_hash.to_string(),
            "--cached".into(),
            "--no-color".into(),
        ];
        diff_args.extend(excl);
        let (ok_diff, diff, _) = gi.run(&diff_args);
        gi.run(&["read-tree", &ref_name(&dh)]);
        if !ok_stat && !ok_diff {
            return fail("Could not generate diff");
        }
        let mut m = Map::new();
        m.insert("success".into(), true.into());
        m.insert(
            "stat".into(),
            if ok_stat { stat } else { String::new() }.into(),
        );
        m.insert(
            "diff".into(),
            if ok_diff { diff } else { String::new() }.into(),
        );
        m
    }

    /// `session_diff` (`/diff session`): the earliest retained checkpoint against the tree;
    /// `empty: true` when nothing was checkpointed or nothing changed.
    pub fn session_diff(&self, working_dir: &Path) -> Map<String, Value> {
        let cps = self.list_checkpoints(working_dir);
        let Some(baseline) = cps
            .last()
            .and_then(|c| c.get("hash").and_then(Value::as_str))
            .map(str::to_owned)
        else {
            let mut m = Map::new();
            m.insert("success".into(), true.into());
            m.insert("stat".into(), "".into());
            m.insert("diff".into(), "".into());
            m.insert("empty".into(), true.into());
            return m;
        };
        let mut r = self.diff(working_dir, &baseline);
        if r.get("success") == Some(&Value::Bool(true)) {
            r.entry("baseline").or_insert(baseline.into());
            let blank = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").is_empty();
            if blank("stat") && blank("diff") {
                r.insert("empty".into(), true.into());
            }
        }
        r
    }

    /// `restore`: files back to a checkpoint. `safe` (whole-tree only) keeps files the user
    /// hand-edited after Hermes' last write (`skipped_user_edits`).
    pub fn restore(
        &self,
        working_dir: &Path,
        commit_hash: &str,
        file_path: Option<&str>,
        safe: bool,
    ) -> Map<String, Value> {
        match store_lock(&self.base) {
            Ok(_lock) => self.restore_locked(working_dir, commit_hash, file_path, safe),
            Err(e) => fail(&e),
        }
    }

    fn safe_restore_plan(&self, abs: &Path, commit_hash: &str) -> Result<SafePlan, String> {
        let store = self.store();
        let dh = project_hash(abs);
        let index = store.join("indexes").join(&dh);
        let gi = Git::new(&store, abs).index(&index);
        gi.long().run(&stage_all_args(&self.base, abs));
        let mut args = vec![
            "diff".to_string(),
            "--name-only".into(),
            "-z".into(),
            commit_hash.into(),
            "--cached".into(),
        ];
        args.extend(exclude_store_args(&self.base, abs));
        let (ok, names, err) = gi.run(&args);
        gi.run(&["read-tree", &ref_name(&dh)]);
        if !ok {
            return Err(format!("Could not compute changed files: {err}"));
        }
        let ledger = load_ledger(&store, &self.ledger_key(abs));
        if ledger.is_empty() {
            return Ok(SafePlan::LedgerEmpty);
        }
        let (mut restore, mut skipped) = (Vec::new(), Vec::new());
        for rel in names.split('\0').filter(|s| !s.is_empty()) {
            let p = abs.join(rel);
            let recorded = ledger
                .get(&*p.to_string_lossy())
                .and_then(|e| e.get("sha256"))
                .and_then(Value::as_str);
            match (recorded, hash_file(&p)) {
                (None, _) => skipped.push(rel.to_string()),
                (Some(_), None) => restore.push(rel.to_string()),
                (Some(r), Some(cur)) if r == cur => restore.push(rel.to_string()),
                _ => skipped.push(rel.to_string()),
            }
        }
        Ok(SafePlan::Plan(restore, skipped))
    }

    fn exceeds_size_cap(&self, p: &Path) -> bool {
        let cap = self.max_file_size_mb * 1024 * 1024;
        cap > 0 && fs::metadata(p).is_ok_and(|m| m.len() > cap)
    }

    fn restore_locked(
        &self,
        working_dir: &Path,
        commit_hash: &str,
        file_path: Option<&str>,
        safe: bool,
    ) -> Map<String, Value> {
        if let Some(e) = validate_commit_hash(commit_hash) {
            return fail(&e);
        }
        let abs = normalize(working_dir);
        if let Some(fp) = file_path
            && let Some(e) = validate_file_path(fp, &abs)
        {
            return fail(&e);
        }
        let store = self.store();
        if !store.join("HEAD").exists() {
            return fail("No checkpoints exist for this directory");
        }
        let g = Git::new(&store, &abs);
        let (ok, _, err) = g.run(&["cat-file", "-t", commit_hash]);
        if !ok {
            return fail_debug(&format!("Checkpoint '{commit_hash}' not found"), err);
        }
        let (ok, tree, err) = g.run(&["ls-tree", "-r", "-z", commit_hash]);
        if !ok {
            return fail(&format!("Could not inspect checkpoint: {err}"));
        }
        let nested = gitlink_paths(&tree);
        // ponytail: a file-scoped restore checks nested repos by path prefix; upstream also
        // resolves git pathspec magic (globs, `:(exclude)`) through a scratch index.
        let blocked: Vec<String> = match file_path {
            None => nested,
            Some(fp) => {
                let want: Vec<String> = Path::new(fp)
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect();
                nested
                    .into_iter()
                    .filter(|r| {
                        let rp: Vec<&str> = r.split('/').collect();
                        let n = rp.len().min(want.len());
                        rp[..n].iter().zip(&want[..n]).all(|(a, b)| a == b)
                    })
                    .collect()
            }
        };
        if !blocked.is_empty() {
            let mut m = fail(&format!(
                "Checkpoint contains nested git repositories that were not captured ({}); rollback was not performed",
                blocked.join(", ")
            ));
            m.insert("nested_repositories".into(), json!(blocked));
            return m;
        }
        let (mut skipped_user, mut kept_oversize, mut failed_deletes) =
            (Vec::new(), Vec::new(), Vec::new());
        let mut restore_paths: Option<Vec<String>> = None;
        if safe && file_path.is_none() {
            match self.safe_restore_plan(&abs, commit_hash) {
                Err(e) => return fail(&e),
                Ok(SafePlan::LedgerEmpty) => {}
                Ok(SafePlan::Plan(restore, skipped)) => {
                    skipped_user = skipped;
                    if restore.is_empty() {
                        let mut m = Map::new();
                        m.insert("success".into(), true.into());
                        m.insert(
                            "restored_to".into(),
                            commit_hash[..8.min(commit_hash.len())].into(),
                        );
                        m.insert(
                            "reason".into(),
                            "nothing to restore (all changed files were user-edited)".into(),
                        );
                        m.insert("directory".into(), abs.to_string_lossy().into());
                        m.insert("restored_files".into(), json!([]));
                        m.insert("skipped_user_edits".into(), json!(skipped_user));
                        m.insert("skipped_oversize".into(), json!([]));
                        return m;
                    }
                    restore_paths = Some(restore);
                }
            }
        }
        let short = &commit_hash[..8.min(commit_hash.len())];
        self.take(
            &abs,
            &format!("pre-rollback snapshot (restoring to {short})"),
            false,
        );
        let dh = project_hash(&abs);
        let index = store.join("indexes").join(&dh);
        let gi = Git::new(&store, &abs).index(&index);
        let (ok, err) = if let Some(paths) = &restore_paths {
            let mut checkout = Vec::new();
            for rel in paths {
                if g.run(&["cat-file", "-e", &format!("{commit_hash}:{rel}")])
                    .0
                {
                    checkout.push(rel.clone());
                } else if self.exceeds_size_cap(&abs.join(rel)) {
                    kept_oversize.push(rel.clone());
                } else {
                    let t = abs.join(rel);
                    if (t.is_file() || t.is_symlink())
                        && let Err(e) = fs::remove_file(&t)
                    {
                        tracing::warn!("Safe restore: could not remove {rel}: {e}");
                        failed_deletes.push(rel.clone());
                    }
                }
            }
            if checkout.is_empty() {
                (true, String::new())
            } else {
                let mut args = vec!["checkout".to_string(), commit_hash.into(), "--".into()];
                args.extend(checkout);
                let (ok, _, err) = gi.long().env(&[("GIT_LITERAL_PATHSPECS", "1")]).run(&args);
                (ok, err)
            }
        } else {
            let mut args = vec![
                "checkout".to_string(),
                commit_hash.into(),
                "--".into(),
                file_path.unwrap_or(".").into(),
            ];
            args.extend(exclude_store_args(&self.base, &abs).into_iter().skip(1));
            let (ok, _, err) = gi.long().run(&args);
            (ok, err)
        };
        if !ok {
            return fail_debug(&format!("Restore failed: {err}"), err);
        }
        let (ok2, reason, _) = g.run(&["log", "--format=%s", "-1", commit_hash]);
        let mut m = Map::new();
        m.insert("success".into(), true.into());
        m.insert("restored_to".into(), short.into());
        m.insert(
            "reason".into(),
            if ok2 { reason } else { "unknown".into() }.into(),
        );
        m.insert("directory".into(), abs.to_string_lossy().into());
        if let Some(fp) = file_path {
            m.insert("file".into(), fp.into());
        }
        if let Some(paths) = &restore_paths {
            let not: HashSet<&String> = kept_oversize.iter().chain(&failed_deletes).collect();
            let restored: Vec<&String> = paths.iter().filter(|p| !not.contains(p)).collect();
            m.insert("restored_files".into(), json!(restored));
            m.insert("skipped_user_edits".into(), json!(skipped_user));
            m.insert("skipped_oversize".into(), json!(kept_oversize));
            if !failed_deletes.is_empty() {
                m.insert("failed_deletes".into(), json!(failed_deletes));
            }
        }
        self.prune(&store, &abs, &ref_name(&dh));
        m
    }

    /// `_take`: one snapshot of `wd` (true when a commit landed).
    fn take(&self, wd: &Path, reason: &str, prune: bool) -> bool {
        let store = self.store();
        if let Some(e) = init_store(&store) {
            tracing::debug!("Checkpoint store init failed: {e}");
            return false;
        }
        touch_project(&store, wd);
        if dir_file_count(wd) > MAX_FILES {
            tracing::debug!("Checkpoint skipped: >{MAX_FILES} files in {}", wd.display());
            return false;
        }
        let dh = project_hash(wd);
        let index = store.join("indexes").join(&dh);
        let r = ref_name(&dh);
        let g = Git::new(&store, wd);
        let gi = Git::new(&store, wd).index(&index);
        let tip = || {
            let (ok, out, _) = g.run(&["rev-parse", "--verify", &format!("{r}^{{commit}}")]);
            (ok && !out.is_empty()).then_some(out)
        };
        if index.exists() {
            match tip() {
                Some(c) => {
                    gi.run(&["read-tree", &c]);
                }
                None => {
                    let _ = fs::remove_file(&index);
                }
            }
        } else {
            let _ = fs::create_dir_all(store.join("indexes"));
        }
        // Drop the store and newly excluded paths an older tree carries before staging.
        let sp = store_pathspecs(&self.base, wd);
        if !sp.is_empty() {
            let mut a: Vec<String> = ["rm", "--cached", "-r", "-f", "-q", "--ignore-unmatch", "--"]
                .map(String::from)
                .to_vec();
            a.extend(sp.iter().cloned());
            gi.run(&a);
        }
        let excl = format!(
            "--exclude-from={}",
            store.join("info").join("exclude").display()
        );
        let (ok, ignored, _) = gi.run(&["ls-files", "--cached", "--ignored", "-z", &excl]);
        if !ok {
            return false;
        }
        let ignored: Vec<&str> = ignored.split('\0').filter(|p| !p.is_empty()).collect();
        for chunk in ignored.chunks(200) {
            let mut a: Vec<&str> = vec!["rm", "--cached", "-f", "-q", "--ignore-unmatch", "--"];
            a.extend(chunk);
            if !gi.env(&[("GIT_LITERAL_PATHSPECS", "1")]).run(&a).0 {
                return false;
            }
        }
        // ponytail: oversize files are dropped from the index after `add -A` (upstream also
        // keeps git from opening them via an exclude pathspec file before staging).
        let (ok, _, err) = gi.long().run(&stage_all_args(&self.base, wd));
        if !ok {
            tracing::debug!("Checkpoint git-add failed: {err}");
            return false;
        }
        if self.max_file_size_mb > 0 {
            let (ok, staged, _) = gi.run(&["ls-files", "--cached", "-z"]);
            if !ok {
                return false;
            }
            let big: Vec<&str> = staged
                .split('\0')
                .filter(|p| !p.is_empty() && self.exceeds_size_cap(&wd.join(p)))
                .collect();
            for chunk in big.chunks(200) {
                let mut a = vec!["update-index", "--force-remove", "--"];
                a.extend(chunk);
                if !gi.run(&a).0 {
                    return false;
                }
            }
        }
        let parent = tip();
        match &parent {
            Some(c) => {
                if gi.run(&["diff-index", "--cached", "--quiet", c]).0 {
                    return false;
                }
            }
            None => {
                let (ok, ls, _) = gi.run(&["ls-files", "--cached"]);
                if ok && ls.trim().is_empty() {
                    return false;
                }
            }
        }
        let (ok, tree, _) = gi.run(&["write-tree"]);
        if !ok || tree.is_empty() {
            return false;
        }
        let (ok_ls, tree_out, _) = g.run(&["ls-tree", "-r", "-z", &tree]);
        let nested = if ok_ls {
            gitlink_paths(&tree_out)
        } else {
            Vec::new()
        };
        let reason = if nested.is_empty() {
            reason.to_string()
        } else {
            reason
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
                + &uncaptured_note(&nested)
        };
        let message = format!("{reason}\n\n{TAKEN_AT_TRAILER}: {:.6}", now());
        let mut args = vec!["commit-tree", tree.as_str()];
        if let Some(p) = &parent {
            args.extend(["-p", p.as_str()]);
        }
        args.extend(["-m", message.as_str(), "--no-gpg-sign"]);
        let (ok, sha, _) = gi.run(&args);
        if !ok || sha.is_empty() {
            return false;
        }
        let mut upd = vec!["update-ref", r.as_str(), sha.as_str()];
        if let Some(p) = &parent {
            upd.push(p.as_str());
        }
        if !g.run(&upd).0 {
            return false;
        }
        if prune {
            self.prune(&store, wd, &r);
        }
        true
    }

    fn prune(&self, store: &Path, wd: &Path, r: &str) {
        let p = Pruner { store, wd };
        let res = p
            .trim(r, self.max_snapshots)
            .and_then(|()| p.drop_one_round(self.max_total_size_mb * 1024 * 1024));
        match res {
            Ok(true) => tracing::warn!(
                "Checkpoint store exceeded checkpoints.max_total_size_mb ({} MB): dropped the oldest snapshot of every project; the next prune reclaims the space",
                self.max_total_size_mb
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!("Checkpoint pruning stopped: {e}"),
        }
    }
}

enum SafePlan {
    LedgerEmpty,
    Plan(Vec<String>, Vec<String>),
}

fn fail(e: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("success".into(), false.into());
    m.insert("error".into(), e.into());
    m
}

/// [`fail`] plus git's stderr as `debug` (null when empty).
fn fail_debug(e: &str, err: String) -> Map<String, Value> {
    let mut m = fail(e);
    m.insert(
        "debug".into(),
        if err.is_empty() {
            Value::Null
        } else {
            err.into()
        },
    );
    m
}

fn parse_shortstat(line: &str, e: &mut Map<String, Value>) {
    let grab = |word: &str| -> Option<i64> {
        let i = line.find(word)?;
        line[..i].split_whitespace().last()?.parse().ok()
    };
    for (word, key) in [
        (" file", "files_changed"),
        (" insertion", "insertions"),
        (" deletion", "deletions"),
    ] {
        if let Some(n) = grab(word) {
            e.insert(key.into(), n.into());
        }
    }
}

/// `resolve_checkpoint_ref` (`agent/checkpoints/refs.py`): a 1-based list number in range, else a
/// hash (passed through; restore/diff validate it). Short out-of-range digits are an error.
pub fn resolve_checkpoint_ref(
    checkpoints: &[Map<String, Value>],
    r: &str,
) -> Result<String, String> {
    let r = r.trim();
    let digits = !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit());
    if digits
        && !r.starts_with('0')
        && let Ok(n) = r.parse::<usize>()
        && (1..=checkpoints.len()).contains(&n)
    {
        return Ok(checkpoints[n - 1]
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or(r)
            .to_string());
    }
    if digits && r.len() < MIN_HASH {
        return Err(format!(
            "Invalid checkpoint number. Use 1-{}.",
            checkpoints.len()
        ));
    }
    Ok(r.to_string())
}

/// `format_checkpoint_list`.
pub fn format_checkpoint_list(checkpoints: &[Map<String, Value>], directory: &str) -> String {
    if checkpoints.is_empty() {
        return format!("No checkpoints found for {directory}");
    }
    let mut lines = vec![format!("📸 Checkpoints for {directory}:\n")];
    for (i, cp) in checkpoints.iter().enumerate() {
        let get = |k: &str| cp.get(k).and_then(Value::as_str).unwrap_or("");
        let raw = get("timestamp");
        let ts = match raw.split_once('T') {
            Some((date, time)) => {
                let t = time.split('+').next().unwrap_or("");
                let t = t.split('-').next().unwrap_or("");
                format!("{date} {}", t.get(..5).unwrap_or(t))
            }
            None => raw.to_string(),
        };
        let n = |k: &str| cp.get(k).and_then(Value::as_i64).unwrap_or(0);
        let files = n("files_changed");
        let stat = if files != 0 {
            format!(
                "  ({files} file{}, +{}/-{})",
                if files != 1 { "s" } else { "" },
                n("insertions"),
                n("deletions")
            )
        } else {
            String::new()
        };
        let wd = get("workdir");
        let place = if !wd.is_empty() && directory == "all directories" {
            let short = Path::new(wd)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| wd.to_string());
            format!("[{short}]  ")
        } else {
            String::new()
        };
        lines.push(format!(
            "  {}. {}  {ts}  {place}{}{stat}",
            i + 1,
            get("short_hash"),
            get("reason")
        ));
    }
    lines.push("\n  /rollback <N>             restore to checkpoint N".into());
    lines.push("  /rollback diff <N>        preview changes since checkpoint N".into());
    lines.push("  /rollback <N> <file>      restore a single file from checkpoint N".into());
    lines.join("\n")
}

/// `_is_destructive_command`: does a terminal command look like it modifies or deletes files?
pub fn is_destructive_command(cmd: &str) -> bool {
    static DESTRUCTIVE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|\s|&&|\|\||;|`)(?:rm\s|rmdir\s|cp\s|install\s|mv\s|sed\s+-i|truncate\s|dd\s|shred\s|git\s+(?:reset|clean|checkout)\s)",
        )
        .unwrap()
    });
    static OVERWRITE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[^>]>[^>]|^>[^>]").unwrap());
    !cmd.is_empty() && (DESTRUCTIVE.is_match(cmd) || OVERWRITE.is_match(cmd))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_ok() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    fn mgr(home: &Path) -> CheckpointManager {
        CheckpointManager::new(home, true, 20, 500, 10)
    }

    #[test]
    fn hash_and_path_validation_match_upstream_messages() {
        assert_eq!(validate_commit_hash(""), Some("Empty commit hash".into()));
        assert_eq!(
            validate_commit_hash("--patch"),
            Some("Invalid commit hash (must not start with '-'): '--patch'".into())
        );
        assert_eq!(
            validate_commit_hash("xyz1"),
            Some("Invalid commit hash (expected 4-64 hex characters): 'xyz1'".into())
        );
        assert_eq!(validate_commit_hash("abcd1234"), None);
        let d = tempfile::tempdir().unwrap();
        assert!(
            validate_file_path("../x", d.path())
                .unwrap()
                .starts_with("File path escapes the working directory")
        );
        assert!(
            validate_file_path("/etc/passwd", d.path())
                .unwrap()
                .starts_with("File path must be relative")
        );
        assert_eq!(validate_file_path("a/b.txt", d.path()), None);
    }

    #[test]
    fn checkpoint_ref_numbers_and_hashes() {
        let cps: Vec<Map<String, Value>> = ["aaaa1111", "bbbb2222"]
            .iter()
            .map(|h| json!({"hash": h}).as_object().cloned().unwrap())
            .collect();
        assert_eq!(resolve_checkpoint_ref(&cps, "2").unwrap(), "bbbb2222");
        assert_eq!(
            resolve_checkpoint_ref(&cps, "7").unwrap_err(),
            "Invalid checkpoint number. Use 1-2."
        );
        // A 4+ digit string is a hash; a leading zero is never a list number.
        assert_eq!(resolve_checkpoint_ref(&cps, "1234").unwrap(), "1234");
        assert_eq!(resolve_checkpoint_ref(&cps, "abcd").unwrap(), "abcd");
    }

    #[test]
    fn destructive_command_heuristic() {
        for c in [
            "rm -rf x",
            "echo a > f",
            "git checkout -- .",
            "ls && mv a b",
            "sed -i s/a/b/ f",
        ] {
            assert!(is_destructive_command(c), "{c}");
        }
        for c in ["ls -la", "echo a >> f", "git status", "cat x"] {
            assert!(!is_destructive_command(c), "{c}");
        }
    }

    #[test]
    fn take_list_diff_and_restore_round_trip() {
        if !git_ok() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let wd = proj.path();
        fs::write(wd.join("a.txt"), "one\n").unwrap();
        let m = mgr(home.path());
        assert!(m.ensure_checkpoint(wd, "before write_file"));
        // Once per turn per directory.
        assert!(!m.ensure_checkpoint(wd, "again"));
        fs::write(wd.join("a.txt"), "two\n").unwrap();
        fs::write(wd.join("new.txt"), "n\n").unwrap();
        m.new_turn();
        assert!(m.ensure_checkpoint(wd, "before patch"));
        let cps = m.list_checkpoints(wd);
        assert_eq!(cps.len(), 2);
        assert_eq!(cps[0]["reason"], "before patch");
        assert_eq!(cps[1]["reason"], "before write_file");
        let d = m.session_diff(wd);
        assert_eq!(d["success"], true);
        assert!(d["diff"].as_str().unwrap().contains("+two"));
        assert!(d["stat"].as_str().unwrap().contains("a.txt"));
        // A whole-tree restore without a ledger falls back to the classic full restore.
        let first = cps[1]["hash"].as_str().unwrap().to_string();
        fs::write(wd.join("a.txt"), "three\n").unwrap();
        let r = m.restore(wd, &first, None, true);
        assert_eq!(r["success"], true, "{r:?}");
        assert_eq!(fs::read_to_string(wd.join("a.txt")).unwrap(), "one\n");
        // The restore took a pre-rollback snapshot first.
        assert!(
            m.list_checkpoints(wd)[0]["reason"]
                .as_str()
                .unwrap()
                .starts_with("pre-rollback snapshot (restoring to ")
        );
        assert_eq!(
            m.restore(wd, "deadbeef", None, false)["error"],
            "Checkpoint 'deadbeef' not found"
        );
    }

    #[test]
    fn safe_restore_keeps_user_edits() {
        if !git_ok() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let wd = proj.path();
        fs::write(wd.join("agent.txt"), "a0\n").unwrap();
        fs::write(wd.join("user.txt"), "u0\n").unwrap();
        let m = mgr(home.path());
        assert!(m.ensure_checkpoint(wd, "before write_file"));
        fs::write(wd.join("agent.txt"), "a1\n").unwrap();
        m.record_agent_write(&wd.join("agent.txt"));
        fs::write(wd.join("user.txt"), "u1\n").unwrap();
        let h = m.list_checkpoints(wd)[0]["hash"]
            .as_str()
            .unwrap()
            .to_string();
        let r = m.restore(wd, &h, None, true);
        assert_eq!(r["restored_files"], json!(["agent.txt"]));
        assert_eq!(r["skipped_user_edits"], json!(["user.txt"]));
        assert_eq!(fs::read_to_string(wd.join("agent.txt")).unwrap(), "a0\n");
        assert_eq!(fs::read_to_string(wd.join("user.txt")).unwrap(), "u1\n");
    }

    #[test]
    fn disabled_or_broad_dirs_never_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let off = CheckpointManager::new(home.path(), false, 20, 500, 10);
        assert!(!off.ensure_checkpoint(home.path(), "x"));
        assert!(!mgr(home.path()).ensure_checkpoint(Path::new("/"), "x"));
        let empty = mgr(home.path()).session_diff(home.path());
        assert_eq!(empty["empty"], true);
    }
}
