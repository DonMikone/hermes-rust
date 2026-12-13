//! Path guards for the file tools (`agent/file_safety.py`, `tools/binary_extensions.py`,
//! `tools/file_tools_write_guards.py` path-only parts).

use std::path::{Component, Path, PathBuf};

/// `BINARY_EXTENSIONS`.
const BINARY_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".ico", ".webp", ".tiff", ".tif", ".mp4", ".mov",
    ".avi", ".mkv", ".webm", ".wmv", ".flv", ".m4v", ".mpeg", ".mpg", ".mp3", ".wav", ".ogg",
    ".flac", ".aac", ".m4a", ".wma", ".aiff", ".opus", ".zip", ".tar", ".gz", ".bz2", ".7z",
    ".rar", ".xz", ".z", ".tgz", ".iso", ".exe", ".dll", ".so", ".dylib", ".bin", ".o", ".a",
    ".obj", ".lib", ".app", ".msi", ".deb", ".rpm", ".doc", ".docx", ".xls", ".xlsx", ".ppt",
    ".pptx", ".odt", ".ods", ".odp", ".ttf", ".otf", ".woff", ".woff2", ".eot", ".pyc", ".pyo",
    ".class", ".jar", ".war", ".ear", ".node", ".wasm", ".rlib", ".sqlite", ".sqlite3", ".db",
    ".mdb", ".idx", ".psd", ".ai", ".eps", ".sketch", ".fig", ".xd", ".blend", ".3ds", ".max",
    ".swf", ".fla", ".lockb", ".dat", ".data",
];

/// `OPAQUE_DOCUMENT_EXTENSIONS`.
const OPAQUE_DOCUMENT_EXTENSIONS: &[&str] = &[
    ".doc", ".docx", ".docm", ".xls", ".xlsx", ".xlsm", ".xlsb", ".ppt", ".pps", ".pot", ".pptx",
    ".pptm", ".ppsx", ".ppsm", ".odt", ".ods", ".odp", ".rtf", ".epub",
];

/// `IMAGE_EXTENSIONS`.
pub const IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".ico"];

const SQLITE_EXTENSIONS: &[&str] = &[".db", ".sqlite", ".sqlite3"];

/// Lower-cased final `.suffix` of the raw string (`binary_extensions._lower_suffix`).
pub fn lower_suffix(path: &str) -> String {
    path.rfind('.')
        .map_or(String::new(), |i| path[i..].to_lowercase())
}

fn strip_sidecar(suffix: &str) -> Option<&str> {
    ["-wal", "-shm", "-journal"].iter().find_map(|m| {
        let base = suffix.strip_suffix(m)?;
        SQLITE_EXTENSIONS.contains(&base).then_some(base)
    })
}

fn has_extension_in(path: &str, set: &[&str]) -> bool {
    let s = lower_suffix(path);
    set.contains(&strip_sidecar(&s).unwrap_or(&s))
}

pub fn has_binary_extension(path: &str) -> bool {
    has_extension_in(path, BINARY_EXTENSIONS)
}

pub fn has_opaque_document_extension(path: &str) -> bool {
    has_extension_in(path, OPAQUE_DOCUMENT_EXTENSIONS)
}

pub fn is_sqlite_database(path: &str) -> bool {
    SQLITE_EXTENSIONS.contains(&lower_suffix(path).as_str())
}

pub fn is_sqlite_sidecar(path: &str) -> bool {
    strip_sidecar(&lower_suffix(path)).is_some()
}

pub fn is_pdf_path(path: &str) -> bool {
    path.to_lowercase().ends_with(".pdf")
}

/// `os.path.splitext(path)[1].lower()` (extension of the last component only).
pub fn splitext_lower(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let trimmed = name.trim_start_matches('.');
    match trimmed.rfind('.') {
        Some(i) => trimmed[i..].to_lowercase(),
        None => String::new(),
    }
}

/// Lexical `os.path.normpath`.
pub fn normpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !p.is_absolute() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// `posixpath.normpath`: archive member names and other `/`-separated paths on every host.
pub fn posix_normpath(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            ".." if abs => {}
            other => out.push(other),
        }
    }
    let s = out.join("/");
    if abs {
        format!("/{s}")
    } else if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

/// `Path.resolve(strict=False)`: canonicalize the longest existing prefix, append the rest.
pub fn resolve_lenient(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    while let Some(parent) = cur.parent().map(Path::to_path_buf) {
        if let Some(name) = cur.file_name() {
            rest.push(name.to_os_string());
        } else {
            break;
        }
        if let Ok(c) = std::fs::canonicalize(&parent) {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return normpath(&out);
        }
        cur = parent;
    }
    normpath(p)
}

/// Raw-string NT/device namespace prefixes (`is_nt_namespace_path`).
pub fn get_nt_namespace_error(path: &str, verb: &str) -> Option<String> {
    let p = path.replace('/', "\\");
    let lower = p.to_lowercase();
    let hit = lower.starts_with("\\??\\")
        || lower.starts_with("\\\\.\\")
        || lower.starts_with("\\\\?\\unc\\")
        || lower.contains("globalroot");
    hit.then(|| {
        format!(
            "{verb} denied: '{path}' uses a Windows NT/device namespace prefix (\\??\\, \\\\.\\, \\\\?\\UNC\\, or GLOBALROOT). These paths bypass normal path normalization and can trigger outbound SMB authentication (NTLM credential leak) merely by being resolved. Use a normal absolute path instead."
        )
    })
}

const BLOCKED_DEVICE_PATHS: &[&str] = &[
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/full",
    "/dev/stdin",
    "/dev/tty",
    "/dev/console",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/fd/0",
    "/dev/fd/1",
    "/dev/fd/2",
];
const BLOCKED_PROC_SUFFIXES: &[&str] = &[
    "/fd/0",
    "/fd/1",
    "/fd/2",
    "/environ",
    "/cmdline",
    "/maps",
    "/smaps",
    "/smaps_rollup",
    "/numa_maps",
    "/mem",
    "/auxv",
    "/pagemap",
];

pub fn is_blocked_device_path(path: &str) -> bool {
    let n = normpath(Path::new(path));
    let n = n.to_string_lossy();
    BLOCKED_DEVICE_PATHS.contains(&n.as_ref())
        || (n.starts_with("/proc/") && BLOCKED_PROC_SUFFIXES.iter().any(|s| n.ends_with(s)))
}

/// `_is_blocked_device`: literal, every symlink hop, then the realpath.
pub fn is_blocked_device(expanded_abs: &Path) -> bool {
    let normalized = normpath(expanded_abs);
    if is_blocked_device_path(&normalized.to_string_lossy()) {
        return true;
    }
    let mut seen = std::collections::HashSet::new();
    let mut current = normalized.clone();
    for _ in 0..20 {
        let Ok(target) = std::fs::read_link(&current) else {
            break;
        };
        let target = if target.is_absolute() {
            target
        } else {
            current.parent().unwrap_or(Path::new("/")).join(target)
        };
        let target = normpath(&target);
        if is_blocked_device_path(&target.to_string_lossy()) {
            return true;
        }
        if !seen.insert(target.clone()) {
            break;
        }
        current = target;
    }
    std::fs::canonicalize(&normalized).is_ok_and(|r| is_blocked_device_path(&r.to_string_lossy()))
}

const DID_SUFFIX: &str =
    " (Defense-in-depth — not a security boundary; the terminal tool can still bypass.)";
const HOME_ENV_FILES: &[&str] = &[".env", ".op.env"];
const SECRET_CACHE_STORES: &[&str] = &[
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
];
const GOOGLE_WORKSPACE_CREDENTIAL_FILES: &[&str] = &[
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
];
const CREDENTIAL_STORE_DIRS: &[&str] = &[
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
];
const PROJECT_ENV_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
];

/// Active home, the Hermes root and every profile home (`_credential_store_dirs`).
pub fn credential_store_dirs(home: &Path) -> Vec<PathBuf> {
    let mut v = vec![resolve_lenient(home)];
    // `<root>/profiles/<name>` → the root also guards its own stores.
    let root = hermes_core::home::profile_layout_root(home);
    let root = resolve_lenient(&root);
    if !v.contains(&root) {
        v.push(root.clone());
    }
    if let Ok(rd) = std::fs::read_dir(root.join("profiles")) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                let p = resolve_lenient(&e.path());
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
    }
    v
}

fn under(p: &Path, base: &Path) -> bool {
    p == base || p.starts_with(base)
}

/// `get_read_block_error(path)`: `resolved` is the task-resolved absolute path.
pub fn get_read_block_error(raw: &str, resolved: &Path, home: &Path) -> Option<String> {
    if let Some(e) = get_nt_namespace_error(raw, "Read") {
        return Some(e);
    }
    let resolved = resolve_lenient(resolved);
    let dirs = credential_store_dirs(home);
    let rs = resolved.to_string_lossy();
    let reason = if is_blocked_device_path(raw) || is_blocked_device_path(&rs) {
        Some(format!(
            "is a device or process file: reading it can hang or leak process state (environment, command line, memory layout).{DID_SUFFIX}"
        ))
    } else if dirs
        .iter()
        .any(|d| under(&resolved, &resolve_lenient(&d.join("skills").join(".hub"))))
    {
        Some("is an internal Hermes cache file and cannot be read directly to prevent prompt injection. Use the skills_list or skill_view tools instead.".to_owned())
    } else if dirs.iter().any(|d| {
        [
            "auth.json",
            "auth.json.corrupt",
            "auth.lock",
            ".anthropic_oauth.json",
            "webhook_subscriptions.json",
            "auth/google_oauth.json",
        ]
        .iter()
        .chain(HOME_ENV_FILES)
        .chain(SECRET_CACHE_STORES)
        .chain(GOOGLE_WORKSPACE_CREDENTIAL_FILES)
        .any(|n| resolve_lenient(&d.join(n)) == resolved)
    }) {
        Some(format!(
            "is a Hermes credential store and cannot be read directly. Provider tools consume these credentials through internal channels.{DID_SUFFIX}"
        ))
    } else {
        let mut denied: Vec<(&str, &str, &str)> = vec![
            (
                "mcp-tokens",
                "is the Hermes MCP token directory and cannot be read directly.",
                "is a Hermes MCP token file and cannot be read directly.",
            ),
            (
                "browser-profile",
                "is the Hermes real-profile browser snapshot directory (copied cookies/logins) and cannot be read directly.",
                "is inside the Hermes real-profile browser snapshot (copied cookies/logins) and cannot be read directly.",
            ),
            (
                "vault",
                "is the Hermes credential vault directory and cannot be read directly (secrets are filled server-side by browser_vault).",
                "is inside the Hermes credential vault (encrypted secrets + local key) and cannot be read directly (browser_vault resolves them server-side).",
            ),
            (
                "webapp",
                "is the Hermes Webapp sign-in directory and cannot be read directly.",
                "is a Hermes Webapp sign-in file (the browser credential or its sign-in records) and cannot be read directly.",
            ),
        ];
        for s in CREDENTIAL_STORE_DIRS {
            if !denied.iter().any(|d| d.0 == *s) {
                denied.push((
                    s,
                    "is a Hermes credential store directory and cannot be read directly.",
                    "is inside a Hermes credential store and cannot be read directly.",
                ));
            }
        }
        let mut reason = None;
        'outer: for (sub, dir_msg, file_msg) in denied {
            for d in &dirs {
                let blocked = resolve_lenient(&d.join(sub));
                if under(&resolved, &blocked) {
                    reason = Some(format!(
                        "{}{DID_SUFFIX}",
                        if resolved == blocked {
                            dir_msg
                        } else {
                            file_msg
                        }
                    ));
                    break 'outer;
                }
            }
        }
        reason.or_else(|| {
            let name = resolved.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            PROJECT_ENV_BASENAMES.contains(&name.as_str()).then(|| {
                format!("is a secret-bearing environment file and cannot be read to prevent credential leakage. If you need to check the file structure, read .env.example instead.{DID_SUFFIX}")
            })
        })
    };
    reason.map(|r| format!("Access denied: {raw} {r}"))
}

const HOME_CREDENTIAL_FILES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
];
const HOME_CREDENTIAL_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".config/gh",
    ".config/gcloud",
];
const HERMES_PROTECTED_SUBPATHS: &[&str] = &[
    "state.db",
    "sessions",
    "browser-profile",
    "webapp",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
];
pub const SHELL_RC_FILES: &[&str] = &[
    ".bashrc",
    ".zshrc",
    ".profile",
    ".bash_profile",
    ".zprofile",
];

/// `_guard_homes` (file_safety.py:140): process home ∪ real home ∪ subprocess
/// home ∪ profile home ∪ a `~name` target's home, each realpath'd.
fn guard_homes(raw: &str, hermes_home: &Path) -> Vec<PathBuf> {
    use hermes_core::home as h;
    let mut homes: Vec<PathBuf> = std::env::var_os("HOME")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    homes.push(h::get_real_home(hermes_home));
    let mode = std::env::var("TERMINAL_HOME_MODE").unwrap_or_else(|_| "auto".into());
    homes.extend(h::get_subprocess_home(hermes_home, &mode));
    homes.extend(h::profile_home_path(hermes_home));
    if let Some(rest) = raw.strip_prefix('~')
        && !rest.is_empty()
        && !rest.starts_with(['/', '\\'])
    {
        let name = rest.split(['/', '\\']).next().unwrap_or_default();
        homes.extend(h::passwd_home(name));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for p in homes.iter().map(|p| resolve_lenient(p)) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn is_pseudo_fs_write_path(p: &str) -> bool {
    let n = normpath(Path::new(p));
    let s = n.to_string_lossy();
    if s == "/dev/shm" || s.starts_with("/dev/shm/") {
        return false;
    }
    ["/dev", "/proc", "/sys"]
        .iter()
        .any(|r| s == *r || s.starts_with(&format!("{r}/")))
}

fn classify_write_denial(path: &Path, home: &Path) -> Option<&'static str> {
    let raw = path.to_string_lossy();
    if get_nt_namespace_error(&raw, "Write").is_some() {
        return Some("nt_namespace");
    }
    if is_pseudo_fs_write_path(&raw) {
        return Some("device");
    }
    let resolved = resolve_lenient(path);
    if is_pseudo_fs_write_path(&resolved.to_string_lossy()) {
        return Some("device");
    }
    let homes = guard_homes(&raw, home);
    let ssh_configs: Vec<PathBuf> = homes
        .iter()
        .map(|uh| resolve_lenient(&uh.join(".ssh/config")))
        .collect();
    if !ssh_configs.contains(&resolved) {
        let mut exact: Vec<PathBuf> = Vec::new();
        for uh in &homes {
            exact.extend(
                [".ssh/authorized_keys", ".ssh/id_rsa", ".ssh/id_ed25519"]
                    .iter()
                    .chain(HOME_CREDENTIAL_FILES)
                    .map(|f| resolve_lenient(&uh.join(f))),
            );
        }
        for d in credential_store_dirs(home) {
            for f in HOME_ENV_FILES
                .iter()
                .chain(&[".anthropic_oauth.json", "auth/google_oauth.json"])
                .chain(GOOGLE_WORKSPACE_CREDENTIAL_FILES)
                .chain(SECRET_CACHE_STORES)
            {
                exact.push(resolve_lenient(&d.join(f)));
            }
        }
        exact.extend(
            ["/etc/sudoers", "/etc/passwd", "/etc/shadow"]
                .iter()
                .map(|p| resolve_lenient(Path::new(p))),
        );
        let prefixes: Vec<PathBuf> = homes
            .iter()
            .flat_map(|uh| {
                HOME_CREDENTIAL_DIRS
                    .iter()
                    .map(|d| resolve_lenient(&uh.join(d)))
            })
            .chain(
                ["/etc/sudoers.d", "/etc/systemd"]
                    .iter()
                    .map(|p| resolve_lenient(Path::new(p))),
            )
            .collect();
        if exact.contains(&resolved)
            || prefixes
                .iter()
                .any(|p| resolved.starts_with(p) && resolved != *p)
        {
            return Some("credential");
        }
    }
    for base in credential_store_dirs(home) {
        for sub in HERMES_PROTECTED_SUBPATHS {
            if under(&resolved, &resolve_lenient(&base.join(sub))) {
                return Some("credential");
            }
        }
    }
    let roots: Vec<PathBuf> = safe_root_entries()
        .into_iter()
        .map(|s| {
            resolve_lenient(Path::new(
                &hermes_core::home::Resolver::process().expand(&s.to_string_lossy()),
            ))
        })
        .collect();
    if !roots.is_empty() && !roots.iter().any(|r| under(&resolved, r)) {
        return Some("safe_root");
    }
    None
}

/// `HERMES_WRITE_SAFE_ROOT` split on `os.pathsep` (file_safety.py:355).
fn safe_root_entries() -> Vec<PathBuf> {
    let v = std::env::var_os("HERMES_WRITE_SAFE_ROOT").unwrap_or_default();
    std::env::split_paths(&v)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

/// `get_write_denied_error(path, verb)`.
pub fn get_write_denied_error(path: &Path, home: &Path, verb: &str) -> Option<String> {
    let shown = path.to_string_lossy();
    match classify_write_denial(path, home)? {
        "safe_root" => {
            let mut roots: Vec<String> = safe_root_entries()
                .into_iter()
                .map(|s| resolve_lenient(&s).to_string_lossy().into_owned())
                .collect();
            roots.sort();
            let sep = if cfg!(windows) { ";" } else { ":" };
            Some(format!(
                "{verb} denied: '{shown}' is outside HERMES_WRITE_SAFE_ROOT ({}). Unset the variable or add this path's directory prefix.",
                roots.join(sep)
            ))
        }
        "nt_namespace" => get_nt_namespace_error(&shown, verb),
        "device" => Some(format!(
            "{verb} denied: '{shown}' is a device or kernel pseudo-filesystem path."
        )),
        _ => Some(format!(
            "{verb} denied: '{shown}' is a protected system/credential file."
        )),
    }
}

/// `write_approval_key`: `ssh_config_write` / `shell_rc_write` targets.
pub fn write_approval_key(path: &Path, hermes_home: &Path) -> Option<&'static str> {
    let resolved = resolve_lenient(path);
    for uh in guard_homes(&path.to_string_lossy(), hermes_home) {
        if resolved == resolve_lenient(&uh.join(".ssh/config")) {
            return Some("ssh_config_write");
        }
        if SHELL_RC_FILES
            .iter()
            .any(|f| resolve_lenient(&uh.join(f)) == resolved)
        {
            return Some("shell_rc_write");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_classes() {
        assert!(has_binary_extension("/a/b.PNG"));
        assert!(has_binary_extension("x.db-wal"));
        assert!(!has_binary_extension("x.docx-wal"));
        assert!(has_opaque_document_extension("r.docx"));
        assert!(is_sqlite_sidecar("x.sqlite3-shm"));
        assert_eq!(splitext_lower("/a/.bashrc"), "");
        assert_eq!(splitext_lower("a/b.tar.GZ"), ".gz");
    }

    #[test]
    fn guard_homes_cover_profile_home() {
        let t = tempfile::tempdir().unwrap();
        let ph = t.path().join("home");
        std::fs::create_dir(&ph).unwrap();
        let ak = ph.join(".ssh/authorized_keys");
        assert!(get_write_denied_error(&ak, t.path(), "Write").is_some());
        assert_eq!(
            write_approval_key(&ph.join(".bashrc"), t.path()),
            Some("shell_rc_write")
        );
        assert_eq!(
            write_approval_key(&ph.join(".ssh/config"), t.path()),
            Some("ssh_config_write")
        );
        assert!(get_write_denied_error(&ph.join(".ssh/config"), t.path(), "Write").is_none());
    }

    #[test]
    fn device_paths() {
        // POSIX spellings only: after the host `normpath` a Windows path never matches (upstream).
        assert_eq!(is_blocked_device_path("/dev/zero"), cfg!(unix));
        assert_eq!(is_blocked_device_path("/proc/12/environ"), cfg!(unix));
        assert!(!is_blocked_device_path("/dev/null"));
    }

    #[test]
    fn read_block_env_and_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let e = get_read_block_error("x/.env", &home.join("x/.env"), home).unwrap();
        assert!(e.starts_with("Access denied: x/.env is a secret-bearing environment file"));
        assert!(
            get_read_block_error("a", &home.join("auth.json"), home)
                .unwrap()
                .contains("credential store")
        );
        assert!(
            get_read_block_error("a", &home.join("mcp-tokens/t.json"), home)
                .unwrap()
                .contains("MCP token file")
        );
        assert!(get_read_block_error("a", &home.join("notes.md"), home).is_none());
    }
}
