//! Pure terminal-tool helpers: pre-execution guards (`tools/terminal_tool_guards.py`), exit-code
//! notes (`tools/terminal_tool_result.py`), failure hints (`tools/terminal_hints.py`), sudo
//! rewriting/annotations (`terminal_backends/sudo.py`) and terminal-output redaction policy.

use std::sync::LazyLock;

use regex::Regex;

use crate::approval::detection::patterns::detect_dangerous_command;
use crate::approval::detection::shell_heredoc::strip_inert_heredoc_bodies;
use crate::redact::{Redact, is_secret_file_arg, redact_sensitive_text};

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}

/// `_validate_workdir`.
pub fn validate_workdir(workdir: &str) -> Option<String> {
    for ch in workdir.chars() {
        let ok = (ch as u32) >= 32
            && ch as u32 != 127
            && (ch.is_alphanumeric() || "/\\:_-.~ +@=,".contains(ch));
        if !ok {
            return Some(format!(
                "Blocked: workdir contains disallowed character {}. Use a simple filesystem path without shell metacharacters.",
                hermes_core::pyjson::py_repr_str(&ch.to_string())
            ));
        }
    }
    None
}

static SINGLE_Q: LazyLock<Regex> = LazyLock::new(|| re(r"'[^']*'"));
static DOUBLE_Q: LazyLock<Regex> = LazyLock::new(|| re(r#""(?:[^"\\]|\\.)*""#));
static BACKTICK: LazyLock<Regex> = LazyLock::new(|| re(r"`[^`]*`"));

/// `_strip_quotes`: blank quoted/backtick content and inert heredoc bodies.
pub fn strip_quotes(command: &str) -> String {
    let s = strip_inert_heredoc_bodies(command, true);
    let s = SINGLE_Q.replace_all(&s, "''");
    let s = DOUBLE_Q.replace_all(&s, "\"\"");
    BACKTICK.replace_all(&s, "``").into_owned()
}

static SHELL_LEVEL_BACKGROUND: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?im)(?:^|[;&|]\s*|&&\s*|\|\|\s*|\$\(\s*)(?:nohup|disown|setsid)\b"));
static INLINE_AMP: LazyLock<Regex> = LazyLock::new(|| re(r"\s&\s"));
static TRAILING_AMP: LazyLock<Regex> = LazyLock::new(|| re(r"\s&\s*(?:#.*)?$"));
static TRAILING_AMP_ONLY: LazyLock<Regex> = LazyLock::new(|| re(r"\s&\s*$"));
static NON_BACKGROUND_AMP: LazyLock<Regex> =
    LazyLock::new(|| re(r"&&|\d*[<>]&(?:\d+|-)?|&>>?|\|&"));
static LONG_LIVED: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\b(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:dev|start|serve|watch)\b",
        r"(?i)\bdocker\s+compose\s+up\b",
        r"(?i)\bnext\s+dev\b",
        r"(?i)\bvite(?:\s|$)",
        r"(?i)\bnodemon\b",
        r"(?i)\buvicorn\b",
        r"(?i)\bgunicorn\b",
        r"(?i)\bpython(?:3)?\s+-m\s+http\.server\b",
    ]
    .iter()
    .map(|p| re(p))
    .collect()
});
static SEGMENT_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"[;&|\n]+"));
static FD_REDIRECT: LazyLock<Regex> = LazyLock::new(|| re(r"\d*[<>]&(?:\d+|-)?|&>>?"));

const DATA_COMMANDS: &[&str] = &[
    "echo",
    "printf",
    "cat",
    "ls",
    "ll",
    "dir",
    "type",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    "head",
    "wc",
    "stat",
    "du",
    "df",
    "file",
    "which",
    "whereis",
    "whence",
    "rm",
    "rmdir",
    "mkdir",
    "cp",
    "mv",
    "ln",
    "touch",
    "chmod",
    "chown",
    "cd",
    "pushd",
    "test",
    "[",
    "sed",
    "awk",
    "sort",
    "uniq",
    "cut",
    "tr",
    "jq",
    "yq",
    "tree",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "diff",
    "cmp",
    "tar",
    "zip",
    "unzip",
    "fd",
    "find",
    "tee",
    "locate",
    "pgrep",
    "ps",
    "lsof",
    "curl",
    "wget",
    "git",
    "export",
    "unset",
    "column",
    "nl",
    "base64",
    "xxd",
    "od",
    "fold",
    "paste",
    "tac",
    "rev",
    "comm",
    "md5sum",
    "sha256sum",
    "shasum",
    "true",
    "false",
    "done",
    "fi",
    "esac",
];
const TRANSPARENT_PREFIXES: &[&str] = &[
    "time", "then", "do", "else", "elif", "if", "while", "until", "!", "env", "sudo",
];

fn names_a_server(s: &str) -> bool {
    LONG_LIVED.iter().any(|r| r.is_match(s))
}

/// `_starts_long_lived_server`.
// ponytail: excuses a server mention only in segments whose executed word is a known data
// command (`grep uvicorn …`, `ls node_modules/vite`); upstream's excuse engine also knows
// bounded server forms (`vite build`, `compose up -d`) and log followers. Port it if those
// shapes get refused in practice.
fn starts_long_lived_server(unquoted: &str) -> bool {
    if !names_a_server(unquoted) {
        return false;
    }
    let cleaned = FD_REDIRECT.replace_all(unquoted, " ");
    SEGMENT_SPLIT.split(&cleaned).any(|seg| {
        if !names_a_server(seg) {
            return false;
        }
        let head = seg
            .split_whitespace()
            .find(|w| {
                !TRANSPARENT_PREFIXES.contains(w) && !(w.contains('=') && !w.starts_with('-'))
            })
            .map(|w| w.rsplit('/').next().unwrap_or(w));
        !head.is_some_and(|h| DATA_COMMANDS.contains(&h))
    })
}

/// `_looks_like_help_or_version_command`.
pub fn looks_like_help_or_version(command: &str) -> bool {
    let n = command
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    n.contains(" --help") || n.ends_with(" -h") || n.contains(" --version") || n.ends_with(" -v")
}

/// `_foreground_background_guidance`.
pub fn foreground_background_guidance(command: &str) -> Option<&'static str> {
    if looks_like_help_or_version(command) {
        return None;
    }
    let u = strip_quotes(command);
    if SHELL_LEVEL_BACKGROUND.is_match(&u) {
        return Some(
            "Foreground command uses shell-level background wrappers (nohup/disown/setsid). Re-send WITHOUT the wrapper as terminal(command=\"<cmd>\", background=true, notify_on_complete=true) so Hermes tracks the process, then run readiness checks and tests in separate commands.",
        );
    }
    if INLINE_AMP.is_match(&u) || TRAILING_AMP.is_match(&u) {
        return Some(
            "Foreground command uses '&' backgrounding. Re-send WITHOUT the '&' as terminal(command=\"<cmd>\", background=true) — add notify_on_complete=true for bounded jobs — then run health checks and tests in follow-up terminal calls.",
        );
    }
    if starts_long_lived_server(&u) {
        return Some(
            "This foreground command appears to start a long-lived server/watch process. Run it with background=true, verify readiness (health endpoint/log signal), then execute tests in a separate command.",
        );
    }
    None
}

fn strip_trailing_amp(command: &str) -> String {
    let t = command.trim_end();
    let body = &t[..t.len() - 1];
    let mut end = body.len();
    while end > 0 {
        let Some(c) = body[..end].chars().next_back() else {
            break;
        };
        if !c.is_whitespace() {
            break;
        }
        let before = &body[..end - c.len_utf8()];
        let bs = before.len() - before.trim_end_matches('\\').len();
        if bs % 2 == 1 {
            break;
        }
        end -= c.len_utf8();
    }
    body[..end].to_owned()
}

/// `trailing_amp_background_command`: the command without its trailing `&` when that `&` is its
/// only backgrounding.
pub fn trailing_amp_background_command(command: &str) -> Option<String> {
    if looks_like_help_or_version(command)
        || ["$(", "`", "<(", ">("].iter().any(|m| command.contains(m))
    {
        return None;
    }
    let u = strip_quotes(command);
    if !TRAILING_AMP_ONLY.is_match(&u) || !command.trim_end().ends_with('&') {
        return None;
    }
    let ut = u.trim_end();
    let body = &ut[..ut.len() - 1];
    if body.contains(['\n', '\r', ';', '#']) || SHELL_LEVEL_BACKGROUND.is_match(body) {
        return None;
    }
    if NON_BACKGROUND_AMP.replace_all(body, "").contains('&') {
        return None;
    }
    let stripped = strip_trailing_amp(command);
    if stripped.trim().is_empty() {
        return None;
    }
    // ponytail: approval identity = dangerous-pattern verdict only (upstream also compares the
    // hardline/sudo/self-delete/deny-rule/allowlist facets).
    if detect_dangerous_command(command) != detect_dangerous_command(&stripped) {
        return None;
    }
    Some(stripped)
}

/// `_command_requires_pipe_stdin`.
pub fn command_requires_pipe_stdin(command: &str) -> bool {
    let n = command
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    n.starts_with("gh auth login") && n.contains("--with-token")
}

// ---------------------------------------------------------------- exit codes

fn signal_note(sig: i32) -> Option<&'static str> {
    Some(match sig {
        3 => "SIGQUIT (quit from keyboard)",
        4 => "SIGILL (illegal instruction — corrupt binary or wrong architecture)",
        6 => "SIGABRT (abort — assertion failure, fatal runtime error, or glibc abort)",
        7 => "SIGBUS (bus error — misaligned or unmapped memory access)",
        8 => "SIGFPE (fatal arithmetic error, e.g. integer division by zero)",
        9 => "SIGKILL — often the kernel OOM killer on memory exhaustion, or an explicit kill -9",
        11 => "SIGSEGV (segmentation fault — the program crashed)",
        13 => "SIGPIPE (wrote to a closed pipe — e.g. output piped to a reader that exited)",
        15 => "SIGTERM (terminated — kill/timeout or shutdown requested it to stop)",
        24 => "SIGXCPU (CPU time limit exceeded)",
        25 => "SIGXFSZ (file size limit exceeded)",
        _ => return None,
    })
}

fn signal_name(sig: i32) -> Option<&'static str> {
    const NAMES: [&str; 32] = [
        "",
        "SIGHUP",
        "SIGINT",
        "SIGQUIT",
        "SIGILL",
        "SIGTRAP",
        "SIGABRT",
        "SIGBUS",
        "SIGFPE",
        "SIGKILL",
        "SIGUSR1",
        "SIGSEGV",
        "SIGUSR2",
        "SIGPIPE",
        "SIGALRM",
        "SIGTERM",
        "SIGSTKFLT",
        "SIGCHLD",
        "SIGCONT",
        "SIGSTOP",
        "SIGTSTP",
        "SIGTTIN",
        "SIGTTOU",
        "SIGURG",
        "SIGXCPU",
        "SIGXFSZ",
        "SIGVTALRM",
        "SIGPROF",
        "SIGWINCH",
        "SIGIO",
        "SIGPWR",
        "SIGSYS",
    ];
    NAMES.get(sig as usize).copied().filter(|n| !n.is_empty())
}

fn interpret_signal_exit(code: i64) -> Option<String> {
    if code < 0 {
        let sig = (-code) as i32;
        if sig == 2 {
            return None;
        }
        if let Some(n) = signal_note(sig) {
            return Some(format!("Command terminated by signal {sig}: {n}"));
        }
        let name = signal_name(sig).map_or_else(|| format!("signal {sig}"), str::to_owned);
        return Some(format!("Command terminated by {name} (signal {sig})"));
    }
    if code > 128
        && let Some(n) = signal_note((code - 128) as i32)
    {
        return Some(format!(
            "Exit code {code} usually means the command was terminated by signal {}: {n}",
            code - 128
        ));
    }
    None
}

static PIPE_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"\s*(?:\|\||&&|[|;])\s*"));

/// `_interpret_exit_code`.
pub fn interpret_exit_code(command: &str, code: i64) -> Option<String> {
    if code == 0 {
        return None;
    }
    if let Some(n) = interpret_signal_exit(code) {
        return Some(n);
    }
    let last = PIPE_SPLIT.split(command).last().unwrap_or(command).trim();
    let base = last
        .split_whitespace()
        .find(|w| !w.contains('=') || w.starts_with('-'))
        .map_or("", |w| w.rsplit('/').next().unwrap_or(w));
    let note = match (base, code) {
        ("grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack", 1) => "No matches found (not an error)",
        ("diff" | "colordiff", 1) => "Files differ (expected, not an error)",
        ("test" | "[", 1) => "Condition evaluated to false (expected, not an error)",
        ("find", 1) => "Some directories were inaccessible (partial results may still be valid)",
        ("curl", 6) => "Could not resolve host",
        ("curl", 7) => "Failed to connect to host",
        ("curl", 22) => "HTTP response code indicated error (e.g. 404, 500)",
        ("curl", 28) => "Operation timed out",
        ("git", 1) => "Non-zero exit (often normal — e.g. 'git diff' returns 1 when files differ)",
        _ => return None,
    };
    Some(note.to_owned())
}

/// `_cwd_fallback_note`.
pub fn cwd_fallback_note(requested: &str, used: &str) -> String {
    format!(
        "Working directory {requested} no longer exists or is not accessible; this command ran in {used} instead, so relative paths resolved there. Check where you are before anything destructive and `cd` to the intended directory explicitly."
    )
}

pub const ENV_RECREATED_NOTE: &str = "The execution environment was recreated while running this command (the previous container/sandbox was gone). Persistent files were restored where the backend supports it, but background processes and any files outside persisted paths from earlier commands may be lost — verify state before relying on prior work.";

// ---------------------------------------------------------------- hints

const SCAN_CHARS: usize = 4000;

fn missing_command_hint(missing: &str) -> String {
    match missing {
        "python" => "This system has no bare `python` — use `python3`, or the project venv's interpreter (e.g. .venv/bin/python).".into(),
        "pip" => "This system has no bare `pip` — use `pip3`, `python3 -m pip`, or the project venv's pip (e.g. .venv/bin/pip).".into(),
        m => format!("`{m}` is not installed or not on PATH. Verify with `which {m}`; install it or use an absolute path instead of retrying the same command."),
    }
}

static OUTPUT_HINTS: LazyLock<Vec<(Regex, fn(&str) -> String)>> = LazyLock::new(|| {
    vec![
        (re(r#"Unknown JSON field: "?(\w+)"#), |g| {
            format!(
                "The installed gh does not support the JSON field '{g}'. The valid field list is printed in the output above — retry using only fields from that list."
            )
        }),
        (
            re(r"(?m)^CONFLICT |Automatic merge failed|needs merge"),
            |_| {
                "Git merge conflict. Do not retry this command. Resolve the conflicted files listed above (edit, then `git add`), then continue (`git rebase --continue` / commit the merge) — or abort with `--abort`.".into()
            },
        ),
        (
            re(r"(?:bash: line \d+: |bash: |sh: \d*:? ?)?([\w.+-]+): command not found"),
            missing_command_hint,
        ),
        (
            re(r"(?:ModuleNotFoundError|ImportError): No module named '?([\w.]+)"),
            |g| {
                format!(
                    "Python cannot import '{g}'. Most often the wrong interpreter is running: activate the project venv (e.g. `source .venv/bin/activate`) or invoke its python directly. Only pip install if the package is genuinely absent from that venv."
                )
            },
        ),
        (re(r"(?:fatal|error):.*?'([^']+)' already exists"), |g| {
            format!(
                "'{g}' already exists — retrying unchanged will keep failing. Reuse it, choose another name, or delete it first if it is genuinely stale."
            )
        }),
        (re(r"API rate limit|was submitted too quickly"), |_| {
            "GitHub API rate limit hit — immediate retries will keep failing. Continue with other work and retry this operation later.".into()
        }),
        (re(r"Permission denied|EACCES"), |_| {
            "Permission denied. Check ownership/mode of the target path (`ls -la`); prefer a user-writable location. Only escalate to sudo if the task genuinely requires it.".into()
        }),
    ]
});

static WRAPPER_CD_FAILURE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:[A-Za-z]:)?[^:\n]*: (?:[^:\n]+ \d+ ?: )?cd: (.+): ([^:\n]+)$"));

fn head_chars(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

fn tail_str(s: &str, n: usize) -> &str {
    let c = s.chars().count();
    if c <= n {
        s
    } else {
        s.char_indices().nth(c - n).map_or(s, |(i, _)| &s[i..])
    }
}

/// `annotate_failure`.
pub fn annotate_failure(command: &str, code: i64, output: &str) -> Option<String> {
    if code == 0 {
        return None;
    }
    if code == 126 {
        let last = tail_str(output, SCAN_CHARS)
            .trim_end()
            .rsplit('\n')
            .next()
            .unwrap_or("");
        if let Some(m) = WRAPPER_CD_FAILURE.captures(last) {
            return Some(format!(
                "The command never ran: Hermes could not enter its working directory {} ({}) before running it, so a `cd` inside the command cannot help. Pass `workdir` set to an accessible directory (on each call while this one stays unusable).",
                &m[1], &m[2]
            ));
        }
    }
    let _ = command;
    let window = head_chars(output, SCAN_CHARS);
    if !window.is_empty() {
        for (rx, f) in OUTPUT_HINTS.iter() {
            if let Some(c) = rx.captures(window) {
                return Some(f(c.get(1).map_or("", |m| m.as_str())));
            }
        }
    }
    match code {
        126 => Some("Exit 126: the file was found but is not executable — `chmod +x` it or invoke it via its interpreter (e.g. `bash script.sh`).".into()),
        124 => Some("Exit 124: the command hit its timeout. Raise timeout= (foreground max 600s) or run it with background=true and notify_on_complete=true.".into()),
        _ => None,
    }
}

static FAILURE_SHAPES: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?:error\[E\d+\]|error: could not compile|error: aborting due to|Traceback \(most recent call last\)|(?m:^(?:=+ )?\d+ failed)|(?m:^FAILED (?:\S+::|\S+\.py))|compilation terminated\.|npm ERR!|BUILD FAILED|Build FAILED|FAILED: |(?m:^make(?:\[\d+\])?: \*\*\*))",
    )
});
// `(?<!\|)\|(?!\|)\s*consumer\b[^|]*$`: lookarounds emulated by fancy-regex.
static MASK_PIPE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(
        r"(?<!\|)\|(?!\|)\s*(?:tail|head|cat|tee|less|more|wc|sort|uniq)\b[^|]*$",
    )
    .unwrap()
});
static MASK_OR: LazyLock<Regex> = LazyLock::new(|| re(r"\|\|\s*(?:echo\b|printf\b|true\b|:\s|:$)"));
const READONLY_HEADS: &[&str] = &[
    "grep",
    "rg",
    "ag",
    "find",
    "ls",
    "cat",
    "head",
    "tail",
    "jq",
    "awk",
    "sed",
    "strings",
    "zcat",
    "journalctl",
    "dmesg",
    "echo",
    "printf",
];

fn first_token(command: &str) -> &str {
    for t in command.split_whitespace() {
        if !t.contains('=') || t.starts_with('=') || t.starts_with("./") || t.starts_with('/') {
            return t.rsplit('/').next().unwrap_or(t);
        }
    }
    ""
}

/// `annotate_masked_success`.
pub fn annotate_masked_success(command: &str, output: &str) -> Option<String> {
    let window = head_chars(output, SCAN_CHARS);
    if command.is_empty()
        || window.is_empty()
        || READONLY_HEADS.contains(&first_token(command))
        || !FAILURE_SHAPES.is_match(window)
    {
        return None;
    }
    if MASK_PIPE.is_match(command).unwrap_or(false) {
        return Some("exit_code 0 here is the status of the last pipeline command (tail/head/cat/...), NOT of the command before the pipe — and the output contains failure indicators. Treat this run as FAILED until proven otherwise: re-run the command WITHOUT the pipe (output is auto-truncated and the full text is saved to a file, so piping through tail/head is never needed) to get the real exit code.".into());
    }
    if MASK_OR.is_match(command) {
        return Some("exit_code 0 here is the status of the `||` fallback (echo/true), NOT of the command before it — and the output contains failure indicators. Treat this run as FAILED until proven otherwise: re-run the command bare to get its real exit code.".into());
    }
    None
}

// ---------------------------------------------------------------- redaction policy

const ENV_DUMP_COMMANDS: &[&str] = &["env", "printenv", "set", "export", "declare"];
const FILE_READ_COMMANDS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "type",
    "bat",
    "less",
    "more",
    "nl",
    "zcat",
    "tac",
    "view",
    "batcat",
    "grep",
    "awk",
    "sed",
    "get-content",
    "gc",
];

fn command_segments(command: &str) -> impl Iterator<Item = &str> {
    PIPE_SPLIT
        .split(command)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `is_env_dump_command`.
pub fn is_env_dump_command(command: &str) -> bool {
    command_segments(command).any(|s| {
        s.split_whitespace()
            .next()
            .is_some_and(|t| ENV_DUMP_COMMANDS.contains(&t))
    })
}

fn command_reads_secret_file(command: &str, home: &std::path::Path) -> bool {
    command_segments(command).any(|seg| {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        let Some(first) = toks.first() else {
            return false;
        };
        let reader = first.rsplit('/').next().unwrap_or(first).to_lowercase();
        if !FILE_READ_COMMANDS.contains(&reader.as_str()) {
            return false;
        }
        let mut pos: Vec<&str> = toks[1..]
            .iter()
            .copied()
            .filter(|a| !a.starts_with('-'))
            .collect();
        if matches!(reader.as_str(), "grep" | "awk" | "sed") && !pos.is_empty() {
            pos.remove(0);
        }
        pos.iter().any(|a| is_secret_file_arg(a, home))
    })
}

/// `redact_terminal_output`.
pub fn redact_terminal_output(
    output: &str,
    command: &str,
    home: &std::path::Path,
    force: bool,
) -> String {
    if output.is_empty() {
        return String::new();
    }
    let secret_file = command_reads_secret_file(command, home);
    let code_file = !(secret_file || is_env_dump_command(command));
    redact_sensitive_text(
        output,
        Redact {
            force,
            code_file,
            secret_file,
            ..Default::default()
        },
    )
}

// ---------------------------------------------------------------- sudo

/// `_rewrite_real_sudo_invocations`: `sudo` in command position → `sudo -S -p ''`.
/// Returns (rewritten, count).
// ponytail: command position = start of the command or after `;`, `&&`, `||`, `|`, `&`, `(`,
// newline, `then`/`do`, skipping leading `VAR=val` words; upstream's tokenizer also tracks
// quoting inside `$(…)`. Quoted text never matches here either.
pub fn rewrite_sudo(command: &str) -> (String, usize) {
    let bytes = command.as_bytes();
    let mut out = String::with_capacity(command.len() + 16);
    let mut count = 0;
    let mut i = 0;
    let mut at_cmd = true;
    let (mut in_s, mut in_d) = (false, false);
    while i < bytes.len() {
        let c = bytes[i] as char;
        if in_s {
            in_s = c != '\'';
        } else if in_d {
            if c == '\\' && i + 1 < bytes.len() {
                out.push(c);
                i += 1;
                out.push(bytes[i] as char);
                i += 1;
                continue;
            }
            in_d = c != '"';
        } else if c == '\'' {
            in_s = true;
            at_cmd = false;
        } else if c == '"' {
            in_d = true;
            at_cmd = false;
        } else if ";&|(\n".contains(c) {
            at_cmd = true;
        } else if c.is_whitespace() {
        } else if at_cmd {
            let end = command[i..]
                .find(|ch: char| ch.is_whitespace() || ";&|()".contains(ch))
                .map_or(command.len(), |e| i + e);
            let word = &command[i..end];
            if word == "sudo" {
                out.push_str("sudo -S -p ''");
                count += 1;
                i = end;
                at_cmd = false;
                continue;
            }
            let assignment = word.find('=').is_some_and(|p| {
                p > 0
                    && word[..p]
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            });
            at_cmd = assignment
                || matches!(
                    word,
                    "then"
                        | "do"
                        | "else"
                        | "time"
                        | "!"
                        | "{"
                        | "if"
                        | "while"
                        | "until"
                        | "exec"
                        | "command"
                        | "nohup"
                );
            out.push_str(word);
            i = end;
            continue;
        }
        // Push the full UTF-8 char.
        let ch = command[i..].chars().next().unwrap_or(c);
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, count)
}

const SUDO_HEADLESS_FAILURES: &[&str] = &[
    "sudo: a password is required",
    "sudo: no tty present",
    "sudo: a terminal is required",
];
static SUDO_WRONG_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?im)^[ \t]*(?:\[sudo[^\]\n]*\][^\n]*?:[ \t]*)?(?:sudo(?:-rs)?:[ \t]*(?:(?:maximum[ \t]+)?\d+[ \t]+)?(?:incorrect (?:password|authentication) attempts?|authentication failed)|(?:sudo(?:-rs)?:[ \t]*)?(?:sorry|authentication failed), try again)",
    )
});

/// `_sudo_wrong_password_failure`.
pub fn sudo_wrong_password(output: &str) -> bool {
    SUDO_WRONG_PASSWORD.is_match(output)
}

/// `_handle_sudo_failure`: SUDO_PASSWORD tip in headless contexts.
pub fn handle_sudo_failure(
    output: String,
    gateway: bool,
    no_user: bool,
    display_home: &str,
) -> String {
    if !(gateway || no_user) || !SUDO_HEADLESS_FAILURES.iter().any(|f| output.contains(f)) {
        return output;
    }
    if no_user {
        return format!(
            "{output}\n\n💡 Tip: This session cannot prompt for a sudo password. Add SUDO_PASSWORD to {display_home}/.env on the agent machine, or run the command without sudo."
        );
    }
    format!(
        "{output}\n\n💡 Tip: To enable sudo over messaging, add SUDO_PASSWORD to {display_home}/.env on the agent machine."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_amp_conversion() {
        assert_eq!(
            trailing_amp_background_command("python server.py &").as_deref(),
            Some("python server.py")
        );
        assert_eq!(
            trailing_amp_background_command("a && b | c &").as_deref(),
            Some("a && b | c")
        );
        assert_eq!(trailing_amp_background_command("sleep 1 & echo hi"), None);
        assert_eq!(trailing_amp_background_command("a; b &"), None);
        assert_eq!(trailing_amp_background_command("echo $(x) &"), None);
        assert_eq!(
            trailing_amp_background_command("cmd 2>&1 &").as_deref(),
            Some("cmd 2>&1")
        );
        assert_eq!(trailing_amp_background_command("echo 'a &'"), None);
    }

    #[test]
    fn foreground_guidance() {
        assert!(
            foreground_background_guidance("nohup python x.py")
                .unwrap()
                .contains("nohup/disown/setsid")
        );
        assert!(
            foreground_background_guidance("sleep 5 & echo hi")
                .unwrap()
                .contains("'&' backgrounding")
        );
        assert!(
            foreground_background_guidance("npm run dev")
                .unwrap()
                .contains("long-lived server")
        );
        assert_eq!(foreground_background_guidance("grep -rn uvicorn ."), None);
        assert_eq!(foreground_background_guidance("uvicorn --help"), None);
        assert_eq!(foreground_background_guidance("echo 'nohup x'"), None);
        assert_eq!(foreground_background_guidance("ls 2>&1"), None);
    }

    #[test]
    fn exit_code_meanings() {
        assert_eq!(
            interpret_exit_code("cat x | grep foo", 1).as_deref(),
            Some("No matches found (not an error)")
        );
        assert_eq!(
            interpret_exit_code("LC_ALL=C diff a b", 1).as_deref(),
            Some("Files differ (expected, not an error)")
        );
        assert_eq!(interpret_exit_code("grep foo", 2), None);
        assert_eq!(
            interpret_exit_code("x", 137).as_deref(),
            Some(
                "Exit code 137 usually means the command was terminated by signal 9: SIGKILL — often the kernel OOM killer on memory exhaustion, or an explicit kill -9"
            )
        );
        assert_eq!(interpret_exit_code("x", -2), None);
        assert_eq!(
            interpret_exit_code("x", -10).as_deref(),
            Some("Command terminated by SIGUSR1 (signal 10)")
        );
    }

    #[test]
    fn failure_hints() {
        assert!(
            annotate_failure("python x.py", 127, "bash: python: command not found")
                .unwrap()
                .starts_with("This system has no bare `python`")
        );
        assert!(
            annotate_failure("x", 1, "ModuleNotFoundError: No module named 'foo'")
                .unwrap()
                .starts_with("Python cannot import 'foo'")
        );
        assert!(
            annotate_failure("x", 124, "")
                .unwrap()
                .starts_with("Exit 124")
        );
        assert!(
            annotate_failure(
                "x",
                126,
                "bash: line 1: cd: /nope: No such file or directory"
            )
            .unwrap()
            .starts_with("The command never ran")
        );
        assert_eq!(annotate_failure("x", 1, "nothing"), None);
        assert!(
            annotate_masked_success(
                "cargo build 2>&1 | tail -20",
                "error: could not compile `x`"
            )
            .is_some()
        );
        assert!(
            annotate_masked_success("cargo build || true", "error[E0425]: bad")
                .unwrap()
                .contains("`||` fallback")
        );
        assert_eq!(
            annotate_masked_success("grep error log | tail", "error: could not compile"),
            None
        );
        assert_eq!(annotate_masked_success("cargo build | tail", "ok"), None);
    }

    #[test]
    fn sudo_rewrite_positions() {
        assert_eq!(
            rewrite_sudo("sudo apt update && sudo apt install x"),
            (
                "sudo -S -p '' apt update && sudo -S -p '' apt install x".into(),
                2
            )
        );
        assert_eq!(rewrite_sudo("echo sudo; FOO=1 sudo ls").1, 1);
        assert_eq!(rewrite_sudo("echo 'sudo x'").1, 0);
        assert!(sudo_wrong_password("sudo: 1 incorrect password attempt"));
        assert!(sudo_wrong_password("Sorry, try again."));
    }

    #[test]
    fn workdir_validation() {
        assert_eq!(validate_workdir("/tmp/ok dir/ü"), None);
        assert_eq!(
            validate_workdir("/tmp;rm").unwrap(),
            "Blocked: workdir contains disallowed character ';'. Use a simple filesystem path without shell metacharacters."
        );
    }
}
