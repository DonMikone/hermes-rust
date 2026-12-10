//! `search_files` backend (`tools/file_operations_search.py`): ripgrep for content and file-name
//! search (gitignore + hidden-file defaults), zero-match steering probes, multiline auto-`-U`,
//! macOS TCC pruning and the hidden/gitignored completeness probe.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value};

/// `SEARCH_PRUNE_DIR_NAMES` (sorted).
pub const SEARCH_PRUNE_DIR_NAMES: &[&str] = &[
    ".archive",
    ".git",
    ".hg",
    ".next",
    ".nuxt",
    ".parcel-cache",
    ".svelte-kit",
    ".svn",
    ".turbo",
    ".venv",
    "build",
    "coverage",
    "dist",
    "dist-packages",
    "node_modules",
    "out",
    "site-packages",
    "target",
    "third_party",
    "vendor",
    "venv",
];
const TCC_DIRS: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
];
const PREVIEW_CHARS: usize = 500;
pub const PERMISSION_SEARCH_HINT: &str =
    "Nothing matched in the readable part of the search scope.";

#[derive(Debug, Clone)]
pub struct Match {
    pub path: String,
    pub line: u64,
    pub content: String,
}

/// `SearchResult`.
#[derive(Debug, Default, Clone)]
pub struct SearchResult {
    pub matches: Vec<Match>,
    pub files: Vec<String>,
    pub counts: Vec<(String, u64)>,
    pub total_count: u64,
    pub truncated: bool,
    pub limit_reason: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

impl SearchResult {
    fn err(e: impl Into<String>) -> Self {
        SearchResult {
            error: Some(e.into()),
            ..Default::default()
        }
    }

    /// `to_dict(densify)`.
    pub fn to_dict(&self, densify: bool) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("total_count".into(), self.total_count.into());
        if !self.matches.is_empty() {
            if densify && self.matches.len() >= 5 {
                let mut lines = Vec::new();
                let mut cur: Option<&str> = None;
                for mt in &self.matches {
                    if cur != Some(mt.path.as_str()) {
                        lines.push(mt.path.clone());
                        cur = Some(&mt.path);
                    }
                    lines.push(format!("  {}: {}", mt.line, mt.content.trim_end()));
                }
                m.insert(
                    "matches_format".into(),
                    "path-grouped: each file path on its own line, followed by indented '<line>: <content>' rows for matches in that file".into(),
                );
                m.insert("matches_text".into(), lines.join("\n").into());
            } else {
                m.insert(
                    "matches".into(),
                    self.matches
                        .iter()
                        .map(|x| serde_json::json!({"path": x.path, "line": x.line, "content": x.content}))
                        .collect::<Vec<_>>()
                        .into(),
                );
            }
        }
        if !self.files.is_empty() {
            m.insert("files".into(), self.files.clone().into());
        }
        if !self.counts.is_empty() {
            m.insert(
                "counts".into(),
                Value::Object(
                    self.counts
                        .iter()
                        .map(|(k, v)| (k.clone(), (*v).into()))
                        .collect(),
                ),
            );
        }
        if self.truncated {
            m.insert("truncated".into(), true.into());
            m.insert("total_count_is_lower_bound".into(), true.into());
        }
        for (k, v) in [
            ("limit_reason", &self.limit_reason),
            ("warning", &self.warning),
            ("error", &self.error),
        ] {
            if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
                m.insert(k.into(), v.clone().into());
            }
        }
        m
    }
}

struct Run {
    lines: Vec<String>,
    diagnostics: Vec<String>,
    exit: i32,
    timed_out: bool,
}

/// Run a bounded command: keep at most `fetch` stdout lines, kill past it, time out after `timeout`.
fn run_bounded(mut cmd: Command, fetch: usize, timeout: Duration) -> Option<Run> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let deadline = Instant::now() + timeout;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(l) = line else { break };
            if tx.send(String::from_utf8_lossy(&l).into_owned()).is_err() {
                break;
            }
        }
    });
    let mut lines = Vec::new();
    let mut timed_out = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(l) => {
                lines.push(l);
                if lines.len() >= fetch {
                    let _ = child.kill();
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                let _ = child.kill();
                break;
            }
        }
    }
    let status = child.wait().ok();
    let diag = err_thread.join().unwrap_or_default();
    Some(Run {
        lines,
        diagnostics: diag
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect(),
        exit: if timed_out {
            124
        } else {
            status.and_then(|s| s.code()).unwrap_or(141)
        },
        timed_out,
    })
}

fn rg_path() -> Option<PathBuf> {
    which("rg")
}

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join(name))
            .find(|p| p.is_file())
    })
}

/// `_macos_protected_search_exclusions`: TCC dirs below a broad (ancestor-of-home) root.
fn macos_exclusions(root: &Path) -> Vec<String> {
    if !cfg!(target_os = "macos") {
        return vec![];
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return vec![];
    };
    let root = super::safety::normpath(root);
    TCC_DIRS
        .iter()
        .filter_map(|d| {
            home.join(d)
                .strip_prefix(&root)
                .ok()
                .filter(|r| r.components().next().is_some())
                .map(|r| r.to_string_lossy().into_owned())
        })
        .collect()
}

static REGEX_NEWLINE: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r"(?<!\\)(?:\\\\)*\\n").unwrap());
static MATCH_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z]:)?(.*?):(\d+):(.*)$").unwrap());
static CONTEXT_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-(\d+)-").unwrap());
static PERMISSION_DENIED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:rg|grep|find): (.+?): (?:Permission denied|Operation not permitted)").unwrap()
});

fn pattern_has_regex_newline(p: &str) -> bool {
    p.contains('\n') || REGEX_NEWLINE.is_match(p).unwrap_or(false)
}

fn preview(s: &str) -> String {
    s.chars().take(PREVIEW_CHARS).collect()
}

fn skipped_warning(diag: &[String]) -> (Option<String>, bool) {
    let paths: Vec<String> = diag
        .iter()
        .filter_map(|l| {
            PERMISSION_DENIED
                .captures(l.trim())
                .map(|c| c[1].to_owned())
        })
        .collect();
    if paths.is_empty() {
        return (None, false);
    }
    let shown = paths.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let extra = paths.len().saturating_sub(3);
    let shown = if extra > 0 {
        format!("{shown} (+{extra} more)")
    } else {
        shown
    };
    let only = paths.len() == diag.len();
    (
        Some(format!(
            "Skipped {} unreadable path(s) with restricted permissions: {shown}. Results may be incomplete; fix permissions or run as a user that can read them to include them.",
            paths.len()
        )),
        only,
    )
}

fn join_warn(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b),
    }
}

fn parse_output(
    run: Run,
    output_mode: &str,
    limit: usize,
    offset: usize,
    context: u32,
    warning: Option<String>,
) -> SearchResult {
    let limit_reason = run.timed_out.then(|| "search_timeout".to_owned());
    let payload: Vec<&String> = run.lines.iter().filter(|l| !l.is_empty()).collect();
    if run.exit == 2 && payload.is_empty() {
        let (skip, only) = skipped_warning(&run.diagnostics);
        if only {
            let w = join_warn(skip, warning);
            let w = match w {
                Some(w) if !w.contains(PERMISSION_SEARCH_HINT) => {
                    format!("{w} {PERMISSION_SEARCH_HINT}")
                }
                Some(w) => w,
                None => PERMISSION_SEARCH_HINT.into(),
            };
            return SearchResult {
                warning: Some(w),
                ..Default::default()
            };
        }
        let msg = run.diagnostics.join("\n");
        return SearchResult::err(format!(
            "Search failed: {}",
            if msg.trim().is_empty() {
                "Search error".into()
            } else {
                msg.trim().to_owned()
            }
        ));
    }
    let (skip, _) = skipped_warning(&run.diagnostics);
    let other: Vec<&String> = run
        .diagnostics
        .iter()
        .filter(|l| {
            (l.trim_start().starts_with("rg: ") || l.trim_start().starts_with("grep: "))
                && !PERMISSION_DENIED.is_match(l.trim())
        })
        .collect();
    let mut skipw = skip;
    if run.exit == 2 && !other.is_empty() {
        let e = format!(
            "The search reported errors for some paths; results may be incomplete ({}).",
            other[0].trim()
        );
        skipw = Some(match skipw {
            Some(s) => format!("{e} {s}"),
            None => e,
        });
    }
    let warning = join_warn(skipw, warning);
    let n = payload.len();
    let more = n > offset + limit || limit_reason.is_some();
    match output_mode {
        "files_only" => SearchResult {
            files: payload
                .iter()
                .skip(offset)
                .take(limit)
                .map(|s| (*s).clone())
                .collect(),
            total_count: n as u64,
            truncated: more,
            limit_reason,
            warning,
            ..Default::default()
        },
        "count" => {
            let mut counts: Vec<(String, u64)> = Vec::new();
            for l in payload.iter().take(offset + limit) {
                if let Some((p, c)) = l.rsplit_once(':')
                    && let Ok(c) = c.parse()
                {
                    match counts.iter_mut().find(|x| x.0 == p) {
                        Some(slot) => slot.1 = c,
                        None => counts.push((p.to_owned(), c)),
                    }
                }
            }
            let total = counts.iter().map(|c| c.1).sum();
            SearchResult {
                counts: counts.into_iter().skip(offset).collect(),
                total_count: total,
                truncated: more,
                limit_reason,
                warning,
                ..Default::default()
            }
        }
        _ => {
            let mut matches = Vec::new();
            for l in payload {
                if l == "--" {
                    continue;
                }
                if let Some(c) = MATCH_LINE.captures(l) {
                    matches.push(Match {
                        path: format!("{}{}", c.get(1).map_or("", |m| m.as_str()), &c[2]),
                        line: c[3].parse().unwrap_or(0),
                        content: preview(&c[4]),
                    });
                    continue;
                }
                if context > 0
                    && let Some(m) = CONTEXT_SEP.captures_iter(l).last()
                {
                    let whole = m.get(0).unwrap_or_else(|| unreachable!());
                    if whole.start() > 0 {
                        matches.push(Match {
                            path: l[..whole.start()].to_owned(),
                            line: m[1].parse().unwrap_or(0),
                            content: preview(&l[whole.end()..]),
                        });
                    }
                }
            }
            let total = matches.len();
            SearchResult {
                truncated: total > offset + limit || limit_reason.is_some(),
                matches: matches.into_iter().skip(offset).take(limit).collect(),
                total_count: total as u64,
                limit_reason,
                warning,
                ..Default::default()
            }
        }
    }
}

fn prune_globs(cmd: &mut Command) {
    for d in SEARCH_PRUNE_DIR_NAMES {
        for prefix in ["", "**/"] {
            cmd.arg("--glob").arg(format!("!{prefix}{d}/**"));
        }
    }
}

const ZERO_PROBES: &[(&str, &str)] = &[
    (
        "-i",
        "0 exact matches, but {total} case-insensitive match(es) in {n} file(s): {paths} — the pattern's casing may be wrong.",
    ),
    (
        "--hidden --no-ignore",
        "0 matches in visible files, but {total} match(es) in {n} hidden or gitignored file(s): {paths} — these are excluded by default.",
    ),
    (
        "-F",
        "0 regex matches, but {total} literal match(es) in {n} file(s): {paths} — the pattern contains regex metacharacters that likely need escaping (or pass a simpler substring).",
    ),
];

fn zero_match_probe(
    rg: &Path,
    cwd: &Path,
    pattern: &str,
    path: &str,
    file_glob: Option<&str>,
) -> Option<String> {
    let has_meta = pattern.chars().any(|c| ".[](){}?*+^$\\|".contains(c));
    for (flags, template) in ZERO_PROBES {
        if *flags == "-F" && !has_meta {
            continue;
        }
        let mut cmd = Command::new(rg);
        cmd.current_dir(cwd)
            .args(flags.split(' '))
            .arg("--count-matches");
        if let Some(g) = file_glob {
            cmd.arg("--glob").arg(g);
        }
        if flags.starts_with("--hidden") {
            prune_globs(&mut cmd);
        }
        cmd.arg("-e").arg(pattern).arg("--").arg(path);
        let run = run_bounded(cmd, 50, Duration::from_secs(30))?;
        let (mut total, mut files) = (0u64, Vec::new());
        for l in &run.lines {
            if let Some((p, n)) = l.rsplit_once(':')
                && let Ok(n) = n.parse::<u64>()
            {
                total += n;
                files.push(p.to_owned());
            }
        }
        if total > 0 {
            let extra = files.len().saturating_sub(5);
            let mut paths = files.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            if extra > 0 {
                paths.push_str(&format!(" (+{extra} more)"));
            }
            return Some(
                template
                    .replace("{total}", &total.to_string())
                    .replace("{n}", &files.len().to_string())
                    .replace("{paths}", &paths),
            );
        }
    }
    None
}

fn search_content(
    cwd: &Path,
    pattern: &str,
    path: &str,
    file_glob: Option<&str>,
    limit: usize,
    offset: usize,
    output_mode: &str,
    context: u32,
) -> SearchResult {
    let Some(rg) = rg_path() else {
        return grep_fallback(
            cwd,
            pattern,
            path,
            file_glob,
            limit,
            offset,
            output_mode,
            context,
        );
    };
    let mut cmd = Command::new(&rg);
    cmd.current_dir(cwd)
        .args(["--line-number", "--no-heading", "--with-filename"]);
    if !matches!(output_mode, "files_only" | "count") {
        cmd.args(["--max-columns", "2000", "--max-columns-preview"]);
    }
    let multiline = pattern_has_regex_newline(pattern);
    if multiline {
        cmd.arg("--multiline");
    }
    if context > 0 {
        cmd.arg("-C").arg(context.to_string());
    }
    for ex in macos_exclusions(&cwd.join(path)) {
        cmd.arg("--glob").arg(format!("!{ex}/**"));
    }
    if let Some(g) = file_glob {
        cmd.arg("--glob").arg(g);
    }
    match output_mode {
        "files_only" => {
            cmd.arg("-l");
        }
        "count" => {
            cmd.arg("-c");
        }
        _ => {}
    }
    cmd.arg("-e").arg(pattern).arg("--").arg(path);
    let fetch = limit + offset + 1 + if context > 0 { 200 } else { 0 };
    let note = multiline.then(|| {
        "Pattern contains \\n — multiline mode (-U) was enabled automatically so the regex can match across line boundaries.".to_owned()
    });
    let Some(run) = run_bounded(cmd, fetch, Duration::from_secs(60)) else {
        return SearchResult::err("Content search requires ripgrep (rg).");
    };
    let mut r = parse_output(run, output_mode, limit, offset, context, note);
    if r.error.is_none()
        && r.total_count == 0
        && r.matches.is_empty()
        && r.files.is_empty()
        && r.counts.is_empty()
        && let Some(h) = zero_match_probe(&rg, cwd, pattern, path, file_glob)
    {
        r.warning = join_warn(r.warning, Some(h));
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn grep_fallback(
    cwd: &Path,
    pattern: &str,
    path: &str,
    file_glob: Option<&str>,
    limit: usize,
    offset: usize,
    output_mode: &str,
    context: u32,
) -> SearchResult {
    if which("grep").is_none() {
        return SearchResult::err(
            "Content search requires ripgrep (rg) or grep. Install ripgrep: https://github.com/BurntSushi/ripgrep#installation",
        );
    }
    let mut cmd = Command::new("grep");
    cmd.current_dir(cwd).args(["-rnHE", "--exclude-dir=.*"]);
    if context > 0 {
        cmd.arg("-C").arg(context.to_string());
    }
    if let Some(g) = file_glob {
        cmd.arg(format!("--include={g}"));
    }
    match output_mode {
        "files_only" => {
            cmd.arg("-l");
        }
        "count" => {
            cmd.arg("-c");
        }
        _ => {}
    }
    cmd.arg("-e").arg(pattern).arg("--").arg(path);
    let fetch = limit + offset + 1 + if context > 0 { 200 } else { 0 };
    let Some(run) = run_bounded(cmd, fetch, Duration::from_secs(60)) else {
        return SearchResult::err("Search failed: grep");
    };
    let mut r = parse_output(run, output_mode, limit, offset, context, None);
    if r.total_count == 0 && pattern_has_regex_newline(pattern) && r.error.is_none() {
        r.warning = Some("0 results found. Note: search_files content search is line-oriented and does not run ripgrep with -U/--multiline, so `\\n` in the regex does not match line breaks. Use context=N to inspect neighboring lines, or escape as `\\\\n` when searching for a literal backslash+n.".into());
    }
    r
}

/// Python `fnmatch.fnmatchcase`.
pub fn fnmatch(name: &str, pat: &str) -> bool {
    let mut re = String::from("(?s)^");
    let mut chars = pat.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => {
                let mut class = String::new();
                let mut closed = false;
                for d in chars.by_ref() {
                    if d == ']' && !class.is_empty() {
                        closed = true;
                        break;
                    }
                    class.push(d);
                }
                if closed {
                    let neg = class.starts_with('!');
                    let body = if neg { &class[1..] } else { &class[..] };
                    re.push('[');
                    if neg {
                        re.push('^');
                    }
                    re.push_str(&body.replace('\\', "\\\\").replace('[', "\\["));
                    re.push(']');
                } else {
                    re.push_str(&regex::escape(&format!("[{class}")));
                }
            }
            other => re.push_str(&regex::escape(&other.to_string())),
        }
    }
    re.push('$');
    Regex::new(&re).is_ok_and(|r| r.is_match(name))
}

fn mtime_of(p: &Path) -> std::time::SystemTime {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH)
}

/// Matching directories (`_search_directories_with_find`): hidden and pruned trees skipped.
fn matching_dirs(cwd: &Path, root: &str, glob: &str, fetch: usize) -> Vec<String> {
    let base = cwd.join(root);
    let name_glob = glob.rsplit('/').next().unwrap_or(glob);
    let mut out = Vec::new();
    let mut stack = vec![(base.clone(), PathBuf::from(root))];
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Some((dir, shown)) = stack.pop() {
        if out.len() >= fetch || Instant::now() > deadline {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || SEARCH_PRUNE_DIR_NAMES.contains(&name.as_str()) {
                continue;
            }
            let child_shown = shown.join(&name);
            if fnmatch(&name, name_glob) {
                let s = child_shown.to_string_lossy().into_owned();
                out.push(s.strip_prefix("./").map(str::to_owned).unwrap_or(s));
            }
            stack.push((e.path(), child_shown));
        }
    }
    out
}

fn search_files(
    cwd: &Path,
    pattern: &str,
    path: &str,
    limit: usize,
    offset: usize,
    order: &str,
) -> SearchResult {
    let glob = if !pattern.contains('/') && !pattern.starts_with('*') {
        format!("*{pattern}")
    } else {
        pattern.to_owned()
    };
    let fetch = limit + offset + 1;
    let Some(rg) = rg_path() else {
        return SearchResult::err("File search requires ripgrep (rg).");
    };
    let mut cmd = Command::new(rg);
    cmd.current_dir(cwd).arg("--files");
    if order == "modified" {
        cmd.arg("--sortr=modified");
    }
    cmd.arg("-g").arg(&glob);
    for ex in macos_exclusions(&cwd.join(path)) {
        cmd.arg("--glob").arg(format!("!{ex}/**"));
    }
    cmd.arg("--").arg(path);
    let Some(run) = run_bounded(cmd, fetch, Duration::from_secs(60)) else {
        return SearchResult::err("File search requires ripgrep (rg).");
    };
    let (skip, only) = skipped_warning(&run.diagnostics);
    let permission_only = run.exit == 2 && only;
    if ![0, 1, 124].contains(&run.exit)
        && !(run.exit == 141 || run.lines.len() >= fetch)
        && !permission_only
    {
        let detail = if run.diagnostics.is_empty() {
            "no diagnostics".to_owned()
        } else {
            run.diagnostics.join("\n")
        };
        if order == "modified" {
            return SearchResult::err(format!(
                "Exact modification-time order search failed (ripgrep 14+ required for --sortr=modified; the installed rg passed the version check, so this is an invocation failure: {detail}). Use order='discovery'."
            ));
        }
        return SearchResult::err(format!(
            "File search failed while running ripgrep: {detail}"
        ));
    }
    let mut files: Vec<String> = run.lines.into_iter().filter(|l| !l.is_empty()).collect();
    let limit_reason = run.timed_out.then(|| "search_timeout".to_owned());
    if limit_reason.is_none() {
        let dirs = matching_dirs(cwd, path, &glob, fetch);
        if !dirs.is_empty() {
            for d in dirs {
                if !files.contains(&d) {
                    files.push(d);
                }
            }
            files.sort_by_key(|f| std::cmp::Reverse(mtime_of(&cwd.join(f))));
        }
    }
    if permission_only && files.is_empty() {
        return SearchResult {
            warning: Some(format!(
                "{} {PERMISSION_SEARCH_HINT}",
                skip.unwrap_or_default()
            )),
            ..Default::default()
        };
    }
    let n = files.len();
    SearchResult {
        truncated: n > offset + limit || limit_reason.is_some(),
        files: files.into_iter().skip(offset).take(limit).collect(),
        total_count: n as u64,
        limit_reason,
        warning: skip,
        ..Default::default()
    }
}

fn path_not_found(cwd: &Path, path: &str) -> SearchResult {
    let p = Path::new(path);
    let parent = p
        .parent()
        .map(|x| x.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".into());
    let base = p
        .file_name()
        .map(|b| b.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut parts = vec![format!("Path not found: {path}")];
    if !base.is_empty()
        && let Ok(rd) = std::fs::read_dir(cwd.join(&parent))
    {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let prefix: String = base.chars().take(3).collect();
        let cands: Vec<String> = names
            .iter()
            .take(20)
            .filter(|e| {
                let l = e.to_lowercase();
                l.contains(&base) || base.contains(&l) || l.starts_with(&prefix)
            })
            .map(|e| Path::new(&parent).join(e).to_string_lossy().into_owned())
            .take(5)
            .collect();
        if !cands.is_empty() {
            parts.push(format!("Similar paths: {}", cands.join(", ")));
        }
    }
    SearchResult::err(parts.join(". "))
}

/// `ShellFileOperations.search` on the host. `path` is already `~`-expanded.
#[allow(clippy::too_many_arguments)]
pub fn search(
    cwd: &Path,
    pattern: &str,
    path: &str,
    target: &str,
    file_glob: Option<&str>,
    limit: usize,
    offset: usize,
    output_mode: &str,
    context: u32,
    order: &str,
) -> SearchResult {
    if target == "files" && order != "discovery" && order != "modified" {
        return SearchResult::err(format!(
            "Invalid file search order '{order}'; expected 'discovery' or 'modified'."
        ));
    }
    if !cwd.join(path).exists() {
        let parts: Vec<&str> = if path.contains(',') {
            path.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect()
        } else {
            path.split_whitespace().collect()
        };
        if parts.len() >= 2 {
            let (existing, missing): (Vec<&str>, Vec<&str>) =
                parts.iter().partition(|p| cwd.join(p).exists());
            if !existing.is_empty() {
                let mut merged = SearchResult::default();
                for root in &existing {
                    let sub = if target == "files" {
                        search_files(cwd, pattern, root, limit, offset, order)
                    } else {
                        search_content(
                            cwd,
                            pattern,
                            root,
                            file_glob,
                            limit,
                            offset,
                            output_mode,
                            context,
                        )
                    };
                    if sub.error.is_some() {
                        return sub;
                    }
                    merged.matches.extend(sub.matches);
                    merged.files.extend(sub.files);
                    merged.counts.extend(sub.counts);
                    merged.total_count += sub.total_count;
                    merged.truncated |= sub.truncated;
                }
                merged.matches.truncate(limit);
                merged.files.truncate(limit);
                let mut note = format!(
                    "path contained {} entries; searched {} that exist",
                    parts.len(),
                    existing.len()
                );
                if !missing.is_empty() {
                    note.push_str(&format!(
                        "; skipped missing: {}",
                        missing
                            .iter()
                            .take(3)
                            .copied()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                    if missing.len() > 3 {
                        note.push_str(&format!(" (+{} more)", missing.len() - 3));
                    }
                }
                merged.warning = Some(note);
                return merged;
            }
        }
        return path_not_found(cwd, path);
    }
    let mut r = if target == "files" {
        search_files(cwd, pattern, path, limit, offset, order)
    } else {
        search_content(
            cwd,
            pattern,
            path,
            file_glob,
            limit,
            offset,
            output_mode,
            context,
        )
    };
    let ex = macos_exclusions(&cwd.join(path));
    if !ex.is_empty() && r.error.is_none() {
        let skipped = ex
            .iter()
            .map(|e| e.rsplit('/').next().unwrap_or(e))
            .collect::<Vec<_>>()
            .join(", ");
        let protected = format!(
            "Skipped macOS protected folders during broad search to avoid an unattended privacy prompt: {skipped}. Search a protected folder directly when access is intentional."
        );
        r.warning = join_warn(r.warning, Some(protected));
    }
    r
}

/// `hidden_match_counts`: per-file matching-line counts including hidden/gitignored files.
pub fn hidden_match_counts(
    cwd: &Path,
    pattern: &str,
    path: &str,
    file_glob: Option<&str>,
) -> Option<Vec<(String, u64)>> {
    let rg = rg_path()?;
    let mut cmd = Command::new(rg);
    cmd.current_dir(cwd)
        .args(["--hidden", "--no-ignore", "--count", "--with-filename"]);
    if let Some(g) = file_glob {
        cmd.arg("--glob").arg(g);
    }
    prune_globs(&mut cmd);
    cmd.arg("-e").arg(pattern).arg("--").arg(path);
    let run = run_bounded(cmd, 1000, Duration::from_secs(30))?;
    if !matches!(run.exit, 0 | 1) || run.lines.len() >= 1000 {
        return None;
    }
    Some(
        run.lines
            .iter()
            .filter_map(|l| {
                l.rsplit_once(':')
                    .and_then(|(p, n)| n.parse().ok().map(|n| (p.to_owned(), n)))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_cases() {
        assert!(fnmatch("agents.md", "agent*.md"));
        assert!(fnmatch("a1", "a[0-9]"));
        assert!(!fnmatch("ab", "a[!b]"));
        assert!(fnmatch("x.py", "*.py"));
    }

    #[test]
    fn newline_detection() {
        assert!(pattern_has_regex_newline("a\\nb"));
        assert!(!pattern_has_regex_newline("a\\\\nb"));
    }

    #[test]
    fn densify_threshold() {
        let mk = |n| SearchResult {
            matches: (0..n)
                .map(|i| Match {
                    path: "a.py".into(),
                    line: i,
                    content: format!("x{i} "),
                })
                .collect(),
            total_count: n,
            ..Default::default()
        };
        assert!(mk(4).to_dict(true).contains_key("matches"));
        let d = mk(5).to_dict(true);
        assert_eq!(
            d["matches_text"],
            "a.py\n  0: x0\n  1: x1\n  2: x2\n  3: x3\n  4: x4"
        );
    }
}
