//! Dangerous-command detection: normalization, tokenizing and the pattern tables
//! (`approval/detection/patterns.py`). The regex sources come verbatim from the upstream table.

use super::ansi_c::{expand_ansi_c_quotes, is_shell_comment_start};
use super::applescript::{
    OSASCRIPT_OPAQUE_DESCRIPTION, OSASCRIPT_RISKY_DESCRIPTION, classify_osascript,
};
use super::budget::{self, Kind, Opts, scan_backtick_end, scan_dollar_paren_end, scan_shell};
use super::fetch_exec::{DownloadThenRun, heredoc_scan_sources};
use super::grep_spans::grep_safe_detection_variant;
use super::home_fold::{realpath, rewrite_resolved_hermes_home, rewrite_resolved_user_home};
use super::pystr::{basename, char_at, is_py_space, prev_char, splice};
use super::quoted_args::unquoted_word_variant;
use super::quoted_newlines::mask_quoted_newlines;
use super::windows_hardline::whatif_preview_is_real;
use super::wmic::WmicShadowDelete;
use super::wrappers::{hardline_detection_variants, is_query_option, literal_heredoc_bodies};
use super::{fnmatch, lifecycle, shlex};
use crate::approval::pyre::{IS, Re, entry};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

pub const PARSER_LIMIT_DESCRIPTION: &str = "command parser limit exceeded";
pub const MALFORMED_EXEC_DESCRIPTION: &str = "command parser limit or malformed executable payload";
pub const SCAN_INCOMPLETE_DESCRIPTION: &str =
    "command too complex to scan fully; review before running";
pub const FALLBACK_MATCH_SUFFIX: &str =
    " (a quick re-read of a command too complex to scan fully; quoted text can match)";
pub const GATEWAY_LIFECYCLE_SPLICE_DESCRIPTION: &str =
    "stop/restart hermes gateway via shell-spliced verb (kills running agents)";
pub const INVISIBLE_UNICODE_DESCRIPTION: &str =
    "invisible or bidirectional Unicode control character (possible obfuscation)";
pub const CREDENTIAL_UPLOAD_DESCRIPTION: &str =
    "upload a secret or credential file via curl/wget (possible exfiltration)";
const PIPE_REMOTE_TO_SHELL_DESCRIPTION: &str = "pipe remote content to shell";
const WMIC_SHADOW_DELETE_DESCRIPTION: &str = "delete volume shadow copies (wmic)";
const DOWNLOAD_THEN_RUN_DESCRIPTION: &str = "execute a just-downloaded file";
const DEV_TCP_REDIRECT_DESCRIPTION: &str = "reverse shell via /dev/tcp or /dev/udp redirect";
const PS_PIPE_ALIAS_DESCRIPTION: &str = "PowerShell destructive delete (alias after pipe)";

/// Content-level rules: consent for them is needed on top of the first (verb-level) match.
pub const CONTENT_RULE_DESCRIPTIONS: [&str; 3] = [
    CREDENTIAL_UPLOAD_DESCRIPTION,
    "pipe a credential file into a curl/wget upload (possible exfiltration)",
    INVISIBLE_UNICODE_DESCRIPTION,
];

/// Descriptions an auxiliary-LLM APPROVE is not consent for (the operator's own work).
pub const SMART_MANUAL_ONLY_DESCRIPTIONS: [&str; 2] =
    [OSASCRIPT_RISKY_DESCRIPTION, OSASCRIPT_OPAQUE_DESCRIPTION];

const QUOTE_MASKED_DANGEROUS_DESCRIPTIONS: [&str; 3] = [
    "find dynamic shell word may expand to destructive flag",
    "dynamic shell word may expand to arbitrary program execution flag",
    DOWNLOAD_THEN_RUN_DESCRIPTION,
];

pub const SHELL_CARRIER_NAMES: [&str; 8] =
    ["eval", "sh", "bash", "zsh", "ksh", "dash", "source", "."];
pub const SHELL_NAMES: [&str; 5] = ["bash", "sh", "zsh", "ksh", "dash"];
pub const SHELL_NAMES_RE: &str = "bash|sh|zsh|ksh|dash";
const PS_QUOTED_SCRIPT_LAUNCHERS: [&str; 21] = [
    "ssh",
    "iex",
    "invoke-expression",
    "invoke-command",
    "icm",
    "pwsh",
    "powershell",
    "wsl",
    "runas",
    "start-process",
    "start-job",
    "saps",
    "cmd",
    "eval",
    "sh",
    "bash",
    "zsh",
    "ksh",
    "dash",
    "source",
    ".",
];

const MAX_DETECTION_COMMAND_CHARS: usize = 128_000;
const MAX_SEPARATOR_FREE_COMMAND_CHARS: usize = 4_096;
const MAX_DETECTION_SEGMENTS: usize = 25_000;
const MAX_SUBSTITUTION_DEPTH: usize = 32;
pub const MAX_EVAL_NESTING: usize = 8;

/// Collects sources whose deeper eval code went unread (`capped`); `on == false` is upstream's
/// `capped=None` (nothing recorded, never truthy).
#[derive(Default)]
pub struct Capped {
    pub on: bool,
    pub items: Vec<String>,
}

impl Capped {
    pub fn on() -> Capped {
        Capped {
            on: true,
            items: Vec::new(),
        }
    }
    pub fn off() -> Capped {
        Capped::default()
    }
    pub fn push(&mut self, s: String) {
        if self.on {
            self.items.push(s);
        }
    }
    pub fn any(&self) -> bool {
        self.on && !self.items.is_empty()
    }
}

/// A variant sink: return `true` to stop the walk (upstream's consumer breaking out).
pub type Sink<'a> = &'a mut dyn FnMut(String) -> bool;

fn rule_list(key: &str) -> Vec<(Re, &'static str, bool)> {
    entry(key)
        .as_array()
        .expect("rule list")
        .iter()
        .map(|r| {
            let r = r.as_array().expect("rule");
            (
                Re::new(r[0].as_str().expect("re"), IS),
                r[1].as_str().expect("desc"),
                r[2].as_bool().unwrap_or(false),
            )
        })
        .collect()
}

static HARDLINE: LazyLock<Vec<(Re, &'static str, bool)>> = LazyLock::new(|| rule_list("hardline"));
static HARDLINE_NO_WHATIF: LazyLock<Vec<(Re, &'static str, bool)>> =
    LazyLock::new(|| rule_list("hardline_no_whatif"));

enum Matcher {
    Re(Box<Re>),
    Pipe,
    Wmic,
    DevSocket,
    DownloadRun,
}

static DANGEROUS: LazyLock<Vec<(Matcher, &'static str)>> = LazyLock::new(|| {
    entry("dangerous")
        .as_array()
        .expect("dangerous")
        .iter()
        .map(|r| {
            let r = r.as_array().expect("rule");
            let d = r[1].as_str().expect("desc");
            let m = match d {
                PIPE_REMOTE_TO_SHELL_DESCRIPTION => Matcher::Pipe,
                WMIC_SHADOW_DELETE_DESCRIPTION => Matcher::Wmic,
                DEV_TCP_REDIRECT_DESCRIPTION => Matcher::DevSocket,
                DOWNLOAD_THEN_RUN_DESCRIPTION => Matcher::DownloadRun,
                _ => Matcher::Re(Box::new(Re::new(r[0].as_str().expect("re"), IS))),
            };
            (m, d)
        })
        .collect()
});

static DOWNLOAD_RUN: LazyLock<DownloadThenRun> = LazyLock::new(DownloadThenRun::fetch);

impl Matcher {
    fn search(&self, text: &str) -> Option<(usize, usize)> {
        match self {
            Matcher::Re(re) => re.search(text).map(|m| (m.start(), m.end())),
            Matcher::Pipe => pipe_remote_to_shell(text),
            Matcher::Wmic => WmicShadowDelete::search(text, 0),
            Matcher::DevSocket => dev_socket_redirect(text),
            Matcher::DownloadRun => DOWNLOAD_RUN.search(text),
        }
    }
}

macro_rules! table_re {
    ($name:ident, $key:literal) => {
        static $name: LazyLock<Re> = LazyLock::new(|| Re::table($key));
    };
}

table_re!(PIPE_FETCH_RE, "patterns._PIPE_FETCH_RE");
table_re!(PIPE_BARE_SINK_RE, "patterns._PIPE_BARE_SINK_RE");
table_re!(PIPE_OPERATOR_RE, "patterns._PIPE_OPERATOR_RE");
table_re!(PIPE_SINK_RE, "patterns._PIPE_SINK_RE");
table_re!(PIPE_ONLY_OPERATOR_RE, "patterns._PIPE_ONLY_OPERATOR_RE");
table_re!(PIPE_LOOKUP_ONLY_RE, "patterns._PIPE_LOOKUP_ONLY_RE");
table_re!(DEV_SOCKET_RE, "patterns._DEV_SOCKET_RE");
table_re!(
    DEV_SOCKET_REDIRECT_OP_RE,
    "patterns._DEV_SOCKET_REDIRECT_OP_RE"
);
table_re!(
    FALLBACK_COMMAND_START_RE,
    "patterns._FALLBACK_COMMAND_START_RE"
);
table_re!(
    FALLBACK_UNQUOTED_START_RE,
    "patterns._FALLBACK_UNQUOTED_START_RE"
);
table_re!(PARAM_REPLACEMENT_RE, "patterns._PARAM_REPLACEMENT_RE");
table_re!(PARAM_DEFAULT_RE, "patterns._PARAM_DEFAULT_RE");
table_re!(SIMPLE_SHELL_LITERAL_RE, "patterns._SIMPLE_SHELL_LITERAL_RE");
table_re!(ENV_ASSIGNMENT_RE_T, "patterns._ENV_ASSIGNMENT_RE");
table_re!(SHELL_REDIRECTION_RE, "patterns._SHELL_REDIRECTION_RE");
table_re!(LINE_CONTINUATION_RE, "patterns._LINE_CONTINUATION_RE");
table_re!(BRACE_ALTERNATION_RE, "patterns._BRACE_ALTERNATION_RE");
table_re!(
    HIDDEN_VARIATION_SELECTOR_RE,
    "patterns._HIDDEN_VARIATION_SELECTOR_RE"
);
table_re!(ANSI_ESCAPE_RE, "text._ANSI_ESCAPE_RE");
table_re!(HAS_ESCAPE_RE, "text._HAS_ESCAPE");
static IFS_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"\$\{IFS\b[^}]*\}|\$IFS\b", 0));
static ECHO_FLAGS_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"-[nEe]+", 0));
static ARTIFACT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::new(r"hermes-(?:verify|ad-hoc)-[A-Za-z0-9_.-]+", 0));
static CMD_SLASH_C_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"cmd(?:\.exe)?\s+/[ck]\b", IS));

/// `_ENV_ASSIGNMENT_RE` (`NAME=...`).
pub fn is_env_assignment(word: &str) -> bool {
    ENV_ASSIGNMENT_RE_T.fullmatch(word)
}

static INTERPRETER_NAME_RES: LazyLock<Vec<(&'static str, Re)>> = LazyLock::new(|| {
    [
        ("python", r"py(?:\.exe)?|python[23]?(?:\.\d+)*(?:\.exe)?"),
        ("node", r"node(?:js)?(?:\.exe)?"),
        ("perl", r"perl[0-9]*(?:\.\d+)*(?:\.exe)?"),
        ("ruby", r"ruby[0-9.]*(?:\.exe)?"),
        ("php", r"php(?:\.exe)?"),
        ("powershell", r"powershell(?:\.exe)?|pwsh(?:\.exe)?"),
        ("bun", r"bun(?:\.exe)?"),
        ("deno", r"deno(?:\.exe)?"),
    ]
    .into_iter()
    .map(|(f, p)| (f, Re::new(p, 0)))
    .collect()
});

fn interpreter_exec_flags(family: &str) -> &'static [&'static str] {
    match family {
        "python" => &["-c"],
        "node" => &["-e", "--eval", "-p", "--print"],
        "perl" => &["-e", "--eval"],
        "ruby" => &["-e"],
        "php" => &["-r"],
        "powershell" => &["-command", "-c", "-file", "-f"],
        "bun" => &["-e", "--eval"],
        "deno" => &["eval", "-e", "--eval"],
        _ => &[],
    }
}

fn interpreter_with_arg(family: &str) -> &'static [&'static str] {
    match family {
        "python" => &["-W", "-X", "--check-hash-based-pycs"],
        "node" => &[
            "-C",
            "--conditions",
            "--cpu-prof-dir",
            "--diagnostic-dir",
            "--icu-data-dir",
            "--import",
            "--loader",
            "--openssl-config",
            "--require",
            "--title",
        ],
        "perl" => &["-0", "-F", "-I", "-M", "-m", "-x"],
        "ruby" => &["-C", "-E", "-F", "-I", "-K", "-r"],
        "php" => &["-c", "-d", "-z"],
        "powershell" => &[
            "-configurationname",
            "-custompipename",
            "-executionpolicy",
            "-inputformat",
            "-outputformat",
            "-settingsfile",
            "-version",
            "-windowstyle",
            "-workingdirectory",
        ],
        "bun" => &["--config", "--cwd", "--env-file", "--preload", "--require"],
        "deno" => &["-L", "--log-level"],
        _ => &[],
    }
}

const READ_TOOLS: [&str; 4] = ["sort", "rg", "ag", "man"];

fn read_tool_exec_flags(tool: &str) -> &'static [&'static str] {
    match tool {
        "sort" => &["--compress-program"],
        "rg" => &["--pre", "--hostname-bin"],
        "ag" => &["--pager"],
        "man" => &["--pager", "--html", "-P", "-H"],
        _ => &[],
    }
}

fn read_tool_long_options_with_arg(tool: &str) -> &'static [&'static str] {
    match tool {
        "rg" => &[
            "--after-context",
            "--before-context",
            "--color",
            "--colors",
            "--context",
            "--context-separator",
            "--dfa-size-limit",
            "--encoding",
            "--engine",
            "--field-context-separator",
            "--field-match-separator",
            "--file",
            "--generate",
            "--glob",
            "--hostname-bin",
            "--hyperlink-format",
            "--iglob",
            "--ignore-file",
            "--max-columns",
            "--max-count",
            "--max-depth",
            "--max-filesize",
            "--path-separator",
            "--pre",
            "--pre-glob",
            "--regex-size-limit",
            "--regexp",
            "--replace",
            "--sort",
            "--sortr",
            "--threads",
            "--type",
            "--type-add",
            "--type-clear",
            "--type-not",
        ],
        "sort" => &[
            "--batch-size",
            "--buffer-size",
            "--compress-program",
            "--field-separator",
            "--files0-from",
            "--key",
            "--output",
            "--parallel",
            "--random-source",
            "--sort",
            "--temporary-directory",
        ],
        "man" => &[
            "--config-file",
            "--encoding",
            "--extension",
            "--locale",
            "--manpath",
            "--pager",
            "--preprocessor",
            "--prompt",
            "--recode",
            "--sections",
            "--systems",
        ],
        "ag" => &[
            "--ackmate-dir-filter",
            "--color-line-number",
            "--color-match",
            "--color-path",
            "--depth",
            "--filename-pattern",
            "--file-search-regex",
            "--ignore",
            "--ignore-dir",
            "--max-count",
            "--pager",
            "--path-to-ignore",
            "--width",
            "--workers",
        ],
        _ => &[],
    }
}

fn read_tool_short_options_with_arg(tool: &str) -> &'static str {
    match tool {
        "rg" => "efEmjgdtTABCMr",
        "sort" => "koStT",
        "man" => "CRLmMSserEPp",
        "ag" => "gGmpW",
        _ => "",
    }
}

pub const GREP_OPTIONS_WITH_ARG: [&str; 14] = [
    "--after-context",
    "--before-context",
    "--binary-files",
    "--context",
    "--directories",
    "--devices",
    "--exclude",
    "--exclude-dir",
    "--exclude-from",
    "--include",
    "--label",
    "--max-count",
    "--regexp",
    "--file",
];
pub const GREP_SHORT_OPTIONS_WITH_ARG: &str = "ABCDdefm";
const BASH_OPTIONS_WITH_ARG: [&str; 6] = ["-O", "+O", "-o", "+o", "--init-file", "--rcfile"];
const BASH_SHORT_OPTION_LETTERS: &str = "ilrsDcabefhkmnptuvxBCEHPTOo";

pub const COMMAND_WRAPPER_WORDS: [&str; 15] = [
    "sudo", "env", "exec", "nohup", "setsid", "time", "command", "builtin", "nice", "timeout",
    "stdbuf", "ionice", "chrt", "taskset", "chroot",
];

/// `_COMMAND_WRAPPER_OPTIONS_WITH_ARG`.
pub fn command_wrapper_options_with_arg(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "chroot" => &["--groups", "--userspec"],
        "sudo" => &[
            "-c",
            "--close-from",
            "-g",
            "--group",
            "-h",
            "--host",
            "-p",
            "--prompt",
            "-u",
            "--user",
        ],
        "env" => &[
            "-a",
            "--argv0",
            "-C",
            "--chdir",
            "-S",
            "--split-string",
            "-u",
            "--unset",
        ],
        "exec" => &["-a"],
        "nice" => &["-n", "--adjustment"],
        "time" => &["-f", "--format", "-o", "--output"],
        "timeout" => &["-k", "--kill-after", "-s", "--signal"],
        "stdbuf" => &["-e", "--error", "-i", "--input", "-o", "--output"],
        "ionice" => &["-c", "--class", "-n", "--classdata"],
        _ => &[],
    }
}

fn command_wrapper_non_executing(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "command" => &["-v", "-V"],
        "chrt" => &["-p", "--pid"],
        "ionice" => &["-p", "--pid", "--pgid", "--uid"],
        "taskset" => &["-p", "--pid"],
        "sudo" => &[
            "-l",
            "--list",
            "-v",
            "--validate",
            "-K",
            "--remove-timestamp",
        ],
        _ => &[],
    }
}

fn command_wrapper_positionals(wrapper: &str) -> usize {
    usize::from(matches!(wrapper, "chroot" | "chrt" | "taskset" | "timeout"))
}

const SHELL_COMMAND_TRANSITIONS: [&str; 9] = [
    "if", "then", "else", "elif", "do", "while", "until", "!", "coproc",
];

// --- pattern-key aliases --------------------------------------------------------------------

static ALIASES: LazyLock<HashMap<&'static str, Vec<&'static str>>> = LazyLock::new(|| {
    entry("pattern_key_aliases")
        .as_object()
        .expect("aliases")
        .iter()
        .map(|(k, v)| {
            (
                k.as_str(),
                v.as_array()
                    .expect("alias list")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect(),
            )
        })
        .collect()
});

/// Every approval key for this pattern: the description plus historical regex-derived keys.
pub fn approval_key_aliases(pattern_key: &str) -> Vec<String> {
    match ALIASES.get(pattern_key) {
        Some(v) => v.iter().map(|s| s.to_string()).collect(),
        None => vec![pattern_key.to_string()],
    }
}

// --- quoted prose / carriers ----------------------------------------------------------------

fn contains_shell_carrier(command: &str) -> bool {
    iter_shell_command_word_spans(command)
        .iter()
        .any(|(_, _, w)| {
            let d = deobfuscate(w);
            SHELL_CARRIER_NAMES.contains(&basename(&d).to_lowercase().as_str())
        })
}

/// Blank quoted string content (byte for byte); `$(...)`/backticks in double quotes stay raw.
pub fn mask_quoted_prose(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    for s in scan_shell(command, 0, None, Opts::NONE.q().naive()) {
        if s.quote.is_none() || matches!(s.kind, Kind::Quote | Kind::Subst) {
            out.push_str(&command[s.i..s.j]);
        } else {
            out.push_str(&" ".repeat(s.j - s.i));
        }
    }
    if out.len() < command.len() {
        // A spent budget stops the lexer early; keep offsets aligned with the input.
        out.push_str(&command[out.len()..]);
    }
    out
}

fn pipe_scan(text: &str, pos: usize, sink: &Re, op: &Re, guard: bool) -> Option<(usize, usize)> {
    let mut pos = pos;
    while let Some(o) = op.search_from(text, pos) {
        if let Some(e) = sink.match_end(text, o.start())
            && !(guard && PIPE_LOOKUP_ONLY_RE.match_end(text, o.end()).is_some())
        {
            return Some((o.start(), e));
        }
        pos = o.end();
    }
    None
}

fn pipe_remote_to_shell(text: &str) -> Option<(usize, usize)> {
    let fetch = PIPE_FETCH_RE.search(text)?;
    if let Some(m) = pipe_scan(
        text,
        fetch.end(),
        &PIPE_BARE_SINK_RE,
        &PIPE_OPERATOR_RE,
        false,
    ) {
        return Some(m);
    }
    let widened = if contains_shell_carrier(text) {
        text.to_string()
    } else {
        mask_quoted_prose(text)
    };
    pipe_scan(
        &widened,
        fetch.end(),
        &PIPE_SINK_RE,
        &PIPE_ONLY_OPERATOR_RE,
        true,
    )
}

fn dev_socket_redirect(text: &str) -> Option<(usize, usize)> {
    let masked = mask_quoted_prose(text);
    for op in DEV_SOCKET_REDIRECT_OP_RE.find_iter(&masked, 0) {
        let (_, _, word) = read_shell_word(text, op.end());
        if DEV_SOCKET_RE.match_end(&deobfuscate(word), 0).is_some() {
            return Some((op.start(), op.end()));
        }
    }
    None
}

// --- hardline --------------------------------------------------------------------------------

/// Hardline patterns (never bypassable) -> `(is_hardline, description)`.
pub fn detect_hardline_command(command: &str) -> (bool, Option<String>) {
    let (verdict, tripped) = budget::with_budget(command, || detect_hardline_inner(command));
    let mut complete = true;
    let verdict = if tripped {
        complete = false;
        match hardline_fallback(command) {
            Some(d) => (true, Some(format!("{d}{FALLBACK_MATCH_SUFFIX}"))),
            None => (false, None),
        }
    } else {
        verdict
    };
    budget::record_scan(command, complete);
    verdict
}

fn hardline_fallback(command: &str) -> Option<&'static str> {
    for text in [
        command.to_string(),
        expand_ansi_c_quotes(command),
        normalize_command_for_detection(command),
    ] {
        let lowered = text.to_lowercase();
        let unquoted: String = lowered
            .chars()
            .filter(|c| *c != '\'' && *c != '"')
            .collect();
        let starts = FALLBACK_COMMAND_START_RE.replace_all(&lowered, "\n");
        let unquoted_starts = FALLBACK_UNQUOTED_START_RE.replace_all(&unquoted, "\n");
        for variant in [&lowered, &starts, &unquoted, &unquoted_starts] {
            for (re, d, _) in HARDLINE.iter() {
                if re.is_match(variant) {
                    return Some(d);
                }
            }
        }
    }
    None
}

/// The hardline scan ran out of budget, or the command may expand a prompt string.
pub fn hardline_scan_incomplete(command: &str) -> bool {
    let complete = budget::recorded_scan(command).or_else(|| {
        detect_hardline_command(command);
        budget::recorded_scan(command)
    });
    complete == Some(false) || may_expand_prompt_string(command)
}

fn may_expand_prompt_string(command: &str) -> bool {
    names_prompt_expansion(command) || names_prompt_expansion(&expand_ansi_c_quotes(command))
}

fn names_prompt_expansion(command: &str) -> bool {
    let text = command.replace("\\\n", "");
    text.contains("@P}")
        || text
            .chars()
            .filter(|c| !matches!(c, '\'' | '"' | '\\'))
            .collect::<String>()
            .contains("PS4")
}

fn detect_hardline_inner(command: &str) -> (bool, Option<String>) {
    if command_parser_limit_exceeded(command) {
        return (true, Some(PARSER_LIMIT_DESCRIPTION.into()));
    }
    for source in heredoc_scan_sources(command, true) {
        if grep_safe_detection_variant(&mask_quoted_newlines(&expand_ansi_c_quotes(&source))).1 {
            return (true, Some(MALFORMED_EXEC_DESCRIPTION.into()));
        }
    }
    let patterns: &[(Re, &str, bool)] =
        if command.to_lowercase().contains("whatif") && !whatif_preview_is_real(command) {
            &HARDLINE_NO_WHATIF
        } else {
            &HARDLINE
        };
    let mut capped = Capped::on();
    let mut found: Option<&'static str> = None;
    hardline_detection_variants(command, &mut capped, &mut |variant| {
        if budget::tripped() {
            return true;
        }
        let lower = variant.to_lowercase();
        let mut masked: Option<String> = None;
        for (re, d, qm) in patterns.iter() {
            let text = if *qm {
                masked.get_or_insert_with(|| {
                    if contains_shell_carrier(&variant) {
                        lower.clone()
                    } else {
                        mask_quoted_prose(&variant).to_lowercase()
                    }
                })
            } else {
                &lower
            };
            if re.is_match(text) {
                found = Some(d);
                return true;
            }
        }
        false
    });
    if let Some(d) = found {
        return (true, Some(d.into()));
    }
    if capped.any() {
        (true, Some(PARSER_LIMIT_DESCRIPTION.into()))
    } else {
        (false, None)
    }
}

// --- normalization ---------------------------------------------------------------------------

fn strip_ansi(text: &str) -> String {
    if text.is_empty() || !HAS_ESCAPE_RE.is_match(text) {
        return text.to_string();
    }
    ANSI_ESCAPE_RE.replace_all(text, "")
}

/// Drop `\` + newline / `\` + CR LF (`re.sub(r'\\\r?\n', '', s)`).
fn drop_line_continuations(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut last = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            if b[i + 1..].starts_with(b"\n") {
                out.push_str(&s[last..i]);
                i += 2;
                last = i;
                continue;
            }
            if b[i + 1..].starts_with(b"\r\n") {
                out.push_str(&s[last..i]);
                i += 3;
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

/// Normalize a command before pattern matching (ANSI escapes, NUL, NFKC, splicing tricks, homes).
pub fn normalize_command_for_detection(command: &str) -> String {
    let command = expand_ansi_c_quotes(command);
    let command: String = strip_ansi(&command).replace('\0', "").nfkc().collect();
    let command = drop_line_continuations(&command);
    let command = rewrite_resolved_hermes_home(&command);
    let command = rewrite_resolved_user_home(&command);
    // `\\([^\n])` -> `\1`
    let mut out = String::with_capacity(command.len());
    let mut it = command.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\'
            && let Some(&n) = it.peek()
            && n != '\n'
        {
            out.push(n);
            it.next();
            continue;
        }
        out.push(c);
    }
    // `''|""` -> ''
    let mut out2 = String::with_capacity(out.len());
    let b = out.as_bytes();
    let mut i = 0;
    let mut last = 0;
    while i + 1 < b.len() {
        if (b[i] == b'\'' && b[i + 1] == b'\'') || (b[i] == b'"' && b[i + 1] == b'"') {
            out2.push_str(&out[last..i]);
            i += 2;
            last = i;
            continue;
        }
        i += 1;
    }
    out2.push_str(&out[last..]);
    if out2.contains("$IFS") || out2.contains("${IFS") {
        IFS_RE.replace_all(&out2, " ")
    } else {
        out2
    }
}

/// Lowercase all but dash-prefixed tokens (`_lower_preserving_flags`).
pub fn lower_preserving_flags(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut tok_start = 0;
    let mut in_space = false;
    let flush = |out: &mut String, t: &str, space: bool| {
        if space || t.starts_with('-') {
            out.push_str(t);
        } else {
            out.push_str(&t.to_lowercase());
        }
    };
    for (i, c) in command.char_indices() {
        let sp = is_py_space(c);
        if i > tok_start && sp != in_space {
            flush(&mut out, &command[tok_start..i], in_space);
            tok_start = i;
        }
        in_space = sp;
    }
    if tok_start < command.len() {
        flush(&mut out, &command[tok_start..], in_space);
    }
    out
}

/// Bound all parser work before normalization (`_command_parser_limit_exceeded`).
pub fn command_parser_limit_exceeded(command: &str) -> bool {
    let len = command.chars().count();
    if len > MAX_DETECTION_COMMAND_CHARS {
        return true;
    }
    let has_sep = command.contains([';', '&', '|', '\n']);
    if len > MAX_SEPARATOR_FREE_COMMAND_CHARS && !has_sep {
        return true;
    }
    let folded: String = command.nfkc().collect();
    let joined =
        LINE_CONTINUATION_RE.sub(&folded, |c| c.get(1).map_or("", |m| m.as_str()).to_string());
    if budget::substitution_depth(&folded).max(if joined != folded {
        budget::substitution_depth(&joined)
    } else {
        0
    }) > MAX_SUBSTITUTION_DEPTH
    {
        return true;
    }
    command
        .bytes()
        .filter(|b| matches!(b, b';' | b'&' | b'|' | b'\n'))
        .count()
        >= MAX_DETECTION_SEGMENTS
}

// --- tokenizing ------------------------------------------------------------------------------

pub fn interpreter_family(executable: &str) -> Option<&'static str> {
    let name = basename(executable).to_lowercase();
    INTERPRETER_NAME_RES
        .iter()
        .find(|(_, re)| re.fullmatch(&name))
        .map(|(f, _)| *f)
}

/// Tokenize a bounded command segment (`None`: malformed quoting).
pub fn shell_segment_tokens(segment: &str, start: usize) -> Option<Vec<String>> {
    shlex::lex(&segment[start.min(segment.len())..], "<>", "")
}

/// Top-level command segments in one left-to-right pass.
pub fn iter_top_level_shell_segments(command: &str) -> Vec<&str> {
    let t = command.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    for s in scan_shell(command, 0, None, Opts::NONE.comments()) {
        if s.kind == Kind::Comment
            || (s.kind == Kind::Char
                && s.quote.is_none()
                && matches!(t[s.i], b';' | b'&' | b'|' | b'\n'))
        {
            if start < s.i {
                out.push(&command[start..s.i]);
            }
            start = s.j;
        }
    }
    if start < command.len() {
        out.push(&command[start..]);
    }
    out
}

fn interpreter_exec_flag(family: &str, args: &[String]) -> Option<String> {
    let flags = interpreter_exec_flags(family);
    let with_arg = interpreter_with_arg(family);
    let powershell = family == "powershell";
    let mut skip = false;
    for token in args {
        if skip {
            skip = false;
            continue;
        }
        if token == "--" || (!powershell && !token.starts_with('-')) {
            if family == "deno" && token.to_lowercase() == "eval" {
                return Some("eval".into());
            }
            break;
        }
        let (option, equals, _) = super::pystr::partition(token, "=");
        let comparable = if powershell {
            option.to_lowercase()
        } else {
            option.to_string()
        };
        if flags.contains(&comparable.as_str()) {
            return Some(comparable);
        }
        let attached = with_arg.iter().any(|short| {
            short.starts_with('-')
                && !short.starts_with("--")
                && option.starts_with(short)
                && option.len() > short.len()
        });
        if !powershell
            && !option.starts_with("--")
            && option.chars().count() > 2
            && !attached
            && let Some(b) = option
                .chars()
                .skip(1)
                .map(|c| format!("-{c}"))
                .find(|f| flags.contains(&f.as_str()))
        {
            return Some(b);
        }
        skip = with_arg.contains(&comparable.as_str()) && !equals;
    }
    None
}

fn bash_exec_payload(args: &[String]) -> (bool, Option<String>) {
    let mut index = 0;
    let mut found_c = false;
    while index < args.len() {
        let token = &args[index];
        if token == "--" {
            index += 1;
            break;
        }
        if !(token.starts_with('-') || token.starts_with('+')) {
            break;
        }
        if BASH_OPTIONS_WITH_ARG.contains(&token.as_str()) {
            index += 2;
            continue;
        }
        if token.starts_with("--") {
            index += 1;
            continue;
        }
        let chars = &token[1..];
        if !chars.chars().all(|c| BASH_SHORT_OPTION_LETTERS.contains(c)) {
            index += 1;
            continue;
        }
        found_c = found_c || chars.contains('c');
        let consumed = chars.contains('O') || chars.contains('o');
        index += 1 + usize::from(consumed);
    }
    let payload = if found_c && index < args.len() {
        Some(args[index].clone())
    } else {
        None
    };
    (found_c, payload)
}

fn read_tool_exec_flag(tool: &str, args: &[String]) -> Option<(String, String)> {
    let flags = read_tool_exec_flags(tool);
    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        if token == "--" {
            break;
        }
        let (option, equals, payload) = super::pystr::partition(token, "=");
        let mut payload: Option<String> = equals.then(|| payload.to_string());
        let mut matched: Option<String> = flags.contains(&option).then(|| option.to_string());
        if tool == "man"
            && (token.starts_with("-P") || token.starts_with("-H"))
            && token.chars().count() > 2
        {
            matched = Some(token[..2].to_string());
            payload = Some(token[2..].to_string());
        }
        if let Some(m) = matched {
            if payload.is_none() && index + 1 < args.len() {
                payload = Some(args[index + 1].clone());
            }
            if let Some(p) = payload.as_ref().filter(|p| !p.is_empty()) {
                return Some((m, p.clone()));
            }
            index += if payload.is_some() && !token.contains('=') {
                2
            } else {
                1
            };
        } else if read_tool_long_options_with_arg(tool).contains(&option) && payload.is_none() {
            index += 2;
        } else if token.starts_with('-') && !token.starts_with("--") && token.chars().count() > 1 {
            let shorts = read_tool_short_options_with_arg(tool);
            let chars: Vec<char> = token.chars().collect();
            let owner = (1..chars.len()).find(|&k| shorts.contains(chars[k]));
            index += if owner == Some(chars.len() - 1) { 2 } else { 1 };
        } else {
            index += 1;
        }
    }
    None
}

fn powershell_command_payload(args: &[String]) -> Option<String> {
    let mut skip = false;
    for (index, token) in args.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        let option = token.to_lowercase();
        if option == "-command" || option == "-c" {
            let rest = args[index + 1..].join(" ");
            return (!rest.is_empty()).then_some(rest);
        }
        if option == "-file" || option == "-f" || !option.starts_with('-') {
            return None;
        }
        skip = interpreter_with_arg("powershell").contains(&option.as_str());
    }
    None
}

/// Scoped execution mechanisms and their payloads (`_execution_flag_findings`).
pub fn execution_flag_findings(command: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for segment in iter_top_level_shell_segments(command) {
        for (start, _, word) in iter_shell_command_word_spans(segment) {
            let executable = deobfuscate(&word);
            let tokens = shell_segment_tokens(segment, start);
            let name = basename(&executable).to_lowercase();
            let family = interpreter_family(&executable);
            let Some(tokens) = tokens else {
                if family.is_some() || READ_TOOLS.contains(&name.as_str()) {
                    out.push((MALFORMED_EXEC_DESCRIPTION.to_string(), None));
                }
                continue;
            };
            if tokens.is_empty() {
                continue;
            }
            let args = &tokens[1..];
            if let Some(f) = family.filter(|f| interpreter_exec_flag(f, args).is_some()) {
                let payload = if f == "powershell" {
                    powershell_command_payload(args)
                } else {
                    None
                };
                out.push(("script execution via -e/-c flag".into(), payload));
            } else if family.is_some() && args.iter().any(|t| t.starts_with("<<")) {
                out.push(("script execution via heredoc".into(), None));
            } else {
                if SHELL_NAMES.contains(&name.as_str()) {
                    let (found, payload) = bash_exec_payload(args);
                    if found {
                        out.push(("shell command via -c/-lc flag".into(), payload));
                    }
                }
                if READ_TOOLS.contains(&name.as_str())
                    && let Some((opt, payload)) = read_tool_exec_flag(&name, args)
                {
                    out.push((
                        format!("arbitrary program execution via {name} {opt}"),
                        Some(payload),
                    ));
                }
            }
        }
    }
    out
}

fn eval_payloads(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for segment in iter_top_level_shell_segments(command) {
        for (start, _, word) in iter_shell_command_word_spans(segment) {
            if basename(&deobfuscate(&word)).to_lowercase() != "eval" {
                continue;
            }
            let tokens = shell_segment_tokens(&shell_command_segment(segment, start), 0);
            if let Some(tokens) = tokens.filter(|t| !t.is_empty()) {
                let mut args = &tokens[1..];
                if args.first().is_some_and(|a| a == "--") {
                    args = &args[1..];
                }
                let payload = args.join(" ");
                if !payload.is_empty() {
                    out.push(payload);
                }
            }
        }
    }
    out
}

/// `(payload, eval_depth)` for each program-bearing option and eval in `source`, plus whether
/// `source` must be recorded as capped once they are consumed.
pub fn nested_payloads(source: &str, eval_depth: usize) -> (Vec<(String, usize)>, bool) {
    let mut out: Vec<(String, usize)> = execution_flag_findings(source)
        .into_iter()
        .filter_map(|(_, p)| p.filter(|p| !p.is_empty()).map(|p| (p, eval_depth)))
        .collect();
    let evals = eval_payloads(source);
    if eval_depth < MAX_EVAL_NESTING {
        out.extend(evals.into_iter().map(|p| (p, eval_depth + 1)));
        (out, false)
    } else {
        (out, !evals.is_empty())
    }
}

pub fn skip_shell_whitespace(command: &str, mut pos: usize) -> usize {
    while let Some(c) = char_at(command, pos) {
        if !is_py_space(c) {
            break;
        }
        pos += c.len_utf8();
    }
    pos
}

/// Read one shell word without executing expansions -> `(start, end, word)`.
pub fn read_shell_word(command: &str, pos: usize) -> (usize, usize, &str) {
    let pos = pos.min(command.len());
    let start = skip_shell_whitespace(command, pos);
    let mut end = start;
    for s in scan_shell(command, start, None, Opts::NONE.u().brace()) {
        if s.kind == Kind::Char && s.quote.is_none() {
            let c = char_at(command, s.i).unwrap_or(' ');
            if is_py_space(c) || ";&|<>()".contains(c) {
                break;
            }
        }
        end = s.j;
    }
    (start, end, &command[start..end])
}

fn literal_command_substitution_output(script: &str) -> Option<String> {
    budget::charge(script.chars().count());
    let tokens = shlex::split(script).unwrap_or_default();
    let (first, rest) = tokens.split_first()?;
    let command = first.to_lowercase();
    let mut args: &[String] = rest;
    if command == "echo" {
        while args.first().is_some_and(|a| ECHO_FLAGS_RE.fullmatch(a)) {
            args = &args[1..];
        }
    } else if command != "printf" {
        return None;
    }
    if args.len() == 1 && SIMPLE_SHELL_LITERAL_RE.fullmatch(&args[0]) {
        return Some(args[0].clone());
    }
    if command == "printf"
        && args.len() == 2
        && args[0] == "%s"
        && SIMPLE_SHELL_LITERAL_RE.fullmatch(&args[1])
    {
        return Some(args[1].clone());
    }
    None
}

fn replace_simple_command_substitutions(word: &str) -> String {
    let b = word.as_bytes();
    let mut out = String::with_capacity(word.len());
    let mut i = 0;
    while i < b.len() {
        let opener = if b[i..].starts_with(b"$(") {
            2
        } else if b[i] == b'`' {
            1
        } else {
            0
        };
        let end = match opener {
            2 => scan_dollar_paren_end(word, i),
            1 => scan_backtick_end(word, i),
            _ => None,
        };
        let replacement =
            end.and_then(|e| literal_command_substitution_output(&word[i + opener..e - 1]));
        match (replacement, end) {
            (Some(r), Some(e)) => {
                out.push_str(&r);
                i = e;
            }
            _ => {
                let c = char_at(word, i).unwrap_or(' ');
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

fn replace_simple_shell_expansions(word: &str) -> String {
    let word = replace_simple_command_substitutions(word);
    let word = if word.contains("${") {
        PARAM_REPLACEMENT_RE.sub(&word, |c| {
            c.name("replacement").map_or("", |m| m.as_str()).to_string()
        })
    } else {
        word
    };
    if word.contains("${") {
        PARAM_DEFAULT_RE.sub(&word, |c| {
            c.name("default").map_or("", |m| m.as_str()).to_string()
        })
    } else {
        word
    }
}

/// Quote removal and escape resolution of one word (`_strip_shell_word_syntax`).
pub fn strip_shell_word_syntax(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for s in scan_shell(word, 0, None, Opts::NONE) {
        match s.kind {
            Kind::Quote => {}
            Kind::Esc => out.push(char_at(word, s.i + 1).unwrap_or(' ')),
            _ => out.push(char_at(word, s.i).unwrap_or(' ')),
        }
    }
    out
}

/// How shell syntax can spell a command word (memoized per detection call).
pub fn deobfuscate(word: &str) -> String {
    budget::memo_deob(word, deobfuscate_inner)
}

fn deobfuscate_inner(word: &str) -> String {
    if let Some(c) = BRACE_ALTERNATION_RE.full_captures(word) {
        return c.get(1).map_or("", |m| m.as_str()).replace(',', " ");
    }
    let mut word = word.to_string();
    for _ in 0..2 {
        let next = strip_shell_word_syntax(&replace_simple_shell_expansions(&word));
        if next == word {
            break;
        }
        word = next;
    }
    word
}

/// Offsets where a command starts (quote-aware; nested substitutions and compound keywords).
pub fn iter_shell_command_starts(command: &str) -> Vec<usize> {
    let t = command.as_bytes();
    let mut starts = vec![0usize];
    fn scan(command: &str, t: &[u8], start: usize, end: usize, starts: &mut Vec<usize>) {
        let mut skip: Option<usize> = None;
        for s in scan_shell(
            command,
            start,
            Some(end),
            Opts::NONE.u().q().stop().comments(),
        ) {
            if s.kind == Kind::Subst {
                let inner = s.i + if t[s.i] == b'`' { 1 } else { 2 };
                starts.push(inner);
                scan(
                    command,
                    t,
                    inner,
                    if s.open { end } else { s.j - 1 },
                    starts,
                );
            } else if s.kind == Kind::Char && s.quote.is_none() && Some(s.i) != skip {
                let c = t[s.i];
                let brace_word = c == b'{'
                    && (s.i == 0
                        || prev_char(command, s.i)
                            .is_some_and(|p| is_py_space(p) || "(;&|)".contains(p)));
                if matches!(c, b'(' | b';' | b'\n') || brace_word {
                    starts.push(s.i + 1);
                } else if matches!(c, b'&' | b'|') {
                    let repeated = s.i + 1 < end && t[s.i + 1] == c;
                    if repeated {
                        skip = Some(s.i + 1);
                    }
                    starts.push(s.i + 1 + usize::from(repeated));
                }
            }
        }
    }
    scan(command, t, 0, command.len(), &mut starts);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let (mut run_from, mut run_to) = (usize::MAX, 0usize);
    let mut k = 0;
    while k < starts.len() {
        let mut start = starts[k];
        k += 1;
        if !(run_from <= start && start <= run_to) {
            run_from = start;
            run_to = skip_shell_whitespace(command, start);
        }
        start = run_to;
        if start >= command.len() || seen.contains(&start) || is_shell_comment_start(command, start)
        {
            continue;
        }
        seen.insert(start);
        out.push(start);
        let (_, end, word) = read_shell_word(command, start);
        if SHELL_COMMAND_TRANSITIONS.contains(&word) {
            starts.push(end);
        }
        if budget::tripped() {
            break;
        }
    }
    out
}

/// Insert `marker` before each real command start (except inside `skip` spans).
pub fn mark_command_starts(command: &str, marker: &str, skip: &[(usize, usize)]) -> String {
    let mut offsets: Vec<usize> = iter_shell_command_starts(command)
        .into_iter()
        .filter(|&o| o > 0 && !skip.iter().any(|(a, b)| *a <= o && o < *b))
        .collect();
    if offsets.is_empty() {
        return command.to_string();
    }
    offsets.sort_unstable();
    let edits: Vec<(usize, usize, String)> = offsets
        .into_iter()
        .map(|o| (o, o, marker.to_string()))
        .collect();
    splice(command, &edits)
}

/// Command-position words that may be executable names -> `(start, end, word)`.
pub fn iter_shell_command_word_spans(command: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    for start in iter_shell_command_starts(command) {
        let mut pos = start;
        let mut wrapper: Option<String> = None;
        let mut positionals = 0usize;
        let mut options = true;
        let mut skip_arg = false;
        while pos < command.len() {
            let at = skip_shell_whitespace(command, pos);
            if let Some(re_end) = SHELL_REDIRECTION_RE.match_end(command, at) {
                let (_, e, _) = read_shell_word(command, re_end);
                pos = e;
                continue;
            }
            let (ws, we, word) = read_shell_word(command, pos);
            if ws == we {
                break;
            }
            pos = we;
            let deob = deobfuscate(word);
            let name = basename(&deob).to_lowercase();
            if skip_arg {
                skip_arg = false;
                continue;
            }
            if let Some(w) = wrapper.as_deref() {
                if options && deob == "--" {
                    options = false;
                    continue;
                }
                if options && deob.starts_with('-') {
                    let option = deob.split('=').next().unwrap_or("");
                    if w == "env" && (option == "--split-string" || deob.starts_with("-S")) {
                        break;
                    }
                    let queries = command_wrapper_non_executing(w);
                    let command_v = w == "command"
                        && !option.starts_with("--")
                        && option.chars().skip(1).any(|c| c == 'v' || c == 'V');
                    if queries.contains(&option)
                        || command_v
                        || (w == "sudo" && is_query_option("sudo", option))
                    {
                        break;
                    }
                    skip_arg = !deob.contains('=')
                        && command_wrapper_options_with_arg(w).contains(&option);
                    continue;
                }
            }
            if positionals > 0 {
                positionals -= 1;
                continue;
            }
            if is_env_assignment(word) {
                continue;
            }
            out.push((ws, we, word.to_string()));
            if !COMMAND_WRAPPER_WORDS.contains(&name.as_str()) {
                break;
            }
            positionals = command_wrapper_positionals(&name);
            wrapper = Some(name);
            options = true;
        }
        if budget::tripped() {
            break;
        }
    }
    out
}

/// Bound a candidate to its own command (redirection `&`/`|` stay inside), stripped.
pub fn shell_command_segment(command: &str, start: usize) -> String {
    let t = command.as_bytes();
    let mut end = command.len();
    let mut redirect_end: Option<usize> = None;
    for s in scan_shell(command, start, None, Opts::NONE.u().q().brace().comments()) {
        let plain = s.kind == Kind::Char && s.quote.is_none();
        if plain {
            let c = t[s.i];
            let amp = c == b'&' && (redirect_end == Some(s.i) || t[s.j..].starts_with(b">"));
            let bar = c == b'|' && redirect_end == Some(s.i) && s.i > 0 && t[s.i - 1] == b'>';
            if amp || bar {
                continue;
            }
        }
        redirect_end = (plain && matches!(t[s.i], b'<' | b'>')).then_some(s.j);
        if s.kind == Kind::Comment
            || (plain && matches!(t[s.i], b';' | b'&' | b'|' | b'\n' | b')' | b'`'))
        {
            end = s.i;
            break;
        }
    }
    super::pystr::strip(&command[start.min(end)..end]).to_string()
}

// --- variants --------------------------------------------------------------------------------

/// Detection variants with provably inert heredoc bodies dropped; stops when `sink` says so.
pub fn command_detection_variants(
    command: &str,
    depth: usize,
    capped: &mut Capped,
    floors: bool,
    sink: Sink<'_>,
) -> bool {
    let mut seen: HashSet<String> = HashSet::new();
    for source in heredoc_scan_sources(command, floors) {
        let stopped = single_command_detection_variants(&source, depth, capped, floors, &mut |v| {
            if seen.insert(v.clone()) {
                sink(v)
            } else {
                false
            }
        });
        if stopped {
            return true;
        }
    }
    false
}

fn has_windows_path(command: &str) -> bool {
    let b = command.as_bytes();
    b.windows(2).any(|w| w == b"\\\\")
        || b.windows(3)
            .any(|w| w[0].is_ascii_alphabetic() && w[1] == b':' && w[2] == b'\\')
}

fn single_command_detection_variants(
    command: &str,
    depth: usize,
    capped: &mut Capped,
    floors: bool,
    sink: Sink<'_>,
) -> bool {
    let command = expand_ansi_c_quotes(command);
    let normalized = normalize_command_for_detection(&mask_quoted_newlines(&command));
    let grep_safe = grep_safe_detection_variant(&normalized).0;
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(grep_safe.clone());
    if sink(grep_safe.clone()) {
        return true;
    }
    macro_rules! emit {
        ($v:expr) => {{
            let v: String = $v;
            if !v.is_empty() && !seen.contains(&v) {
                seen.insert(v.clone());
                if sink(v) {
                    return true;
                }
                true
            } else {
                false
            }
        }};
    }
    let mut pending: Vec<(String, usize)> = vec![(normalized.clone(), depth)];
    if has_windows_path(&command) {
        let win =
            normalize_command_for_detection(&mask_quoted_newlines(&command.replace('\\', "/")));
        if emit!(win.clone()) {
            pending.push((win, depth));
        }
        let marked_win = normalize_command_for_detection(
            &mark_command_starts(&mask_quoted_newlines(&command), " \n", &[]).replace('\\', "/"),
        );
        emit!(marked_win);
    }
    while let Some((source, d)) = pending.pop() {
        let (payloads, cap) = nested_payloads(&source, d);
        for (payload, pd) in payloads {
            if emit!(payload.clone()) {
                let marked = mark_command_starts(&payload, "\n", &[]);
                if marked != payload {
                    emit!(marked);
                }
                pending.push((payload, pd));
            }
        }
        if cap {
            capped.push(source);
        }
        if budget::tripped() {
            return true;
        }
    }
    if capped.any() {
        return false;
    }
    let masked_cmd = mask_quoted_newlines(&command);
    let (payloads, cap) = nested_payloads(&masked_cmd, depth);
    for (payload, pd) in payloads {
        if payload != command {
            let mut stop = false;
            command_detection_variants(&payload, pd, capped, floors, &mut |v| {
                if !v.is_empty() && !seen.contains(&v) {
                    seen.insert(v.clone());
                    if sink(v) {
                        stop = true;
                        return true;
                    }
                }
                false
            });
            if stop {
                return true;
            }
        }
    }
    if cap {
        capped.push(masked_cmd.clone());
    }
    let marked = mark_command_starts(&grep_safe, "\n", &[]);
    if marked != grep_safe {
        emit!(marked);
    }
    emit!(normalize_command_for_detection(&mark_command_starts(
        &masked_cmd,
        " \n",
        &[]
    )));
    let joined = super::wrappers::join_escaped_word_chars(&command);
    if joined != command {
        emit!(normalize_command_for_detection(&mask_quoted_newlines(
            &joined
        )));
    }
    emit!(unquoted_word_variant(&command));
    let mut spans: Vec<(usize, usize, String)> = iter_shell_command_word_spans(&normalized)
        .into_iter()
        .filter_map(|(ws, we, word)| {
            let d = deobfuscate(&word);
            (!d.is_empty() && d != word).then_some((ws, we, d))
        })
        .collect();
    spans.sort_by_key(|s| (s.0, s.1));
    while !spans.is_empty() {
        let mut applied = Vec::new();
        let mut carry = Vec::new();
        let mut cursor = 0;
        for span in spans {
            if span.0 < cursor {
                carry.push(span);
            } else {
                cursor = span.1;
                applied.push(span);
            }
        }
        let variant = splice(&normalized, &applied);
        let marked = mark_command_starts(&variant, "\n", &literal_heredoc_bodies(&variant));
        emit!(variant);
        emit!(marked);
        spans = carry;
        if budget::tripped() {
            return true;
        }
    }
    false
}

fn is_verification_artifact_cleanup(command: &str) -> bool {
    let Some(argv) = shlex::split(command) else {
        return false;
    };
    if argv.len() != 3 || argv[0] != "rm" || argv[1] != "-f" {
        return false;
    }
    let operand = &argv[2];
    let temp = std::env::temp_dir();
    let temp_dir = realpath(temp.to_string_lossy().trim_end_matches('/'));
    let base = basename(operand);
    let joined = format!("{temp_dir}/{base}");
    let resolved = realpath(operand);
    let parent = resolved.rsplit_once('/').map_or("", |(p, _)| p);
    *operand == joined && parent == temp_dir && ARTIFACT_RE.fullmatch(base)
}

// --- upload flag ownership --------------------------------------------------------------------

fn upload_flag_owner_ranges(command: &str) -> (Vec<usize>, Vec<usize>) {
    let mut ranges = Vec::new();
    for (start, _, _) in iter_shell_command_word_spans(command) {
        let end = start + shell_command_segment(command, start).len();
        let mut pos = start;
        while pos < end {
            let at = skip_shell_whitespace(command, pos);
            if let Some(re_end) = SHELL_REDIRECTION_RE.match_end(command, at) {
                pos = read_shell_word(command, re_end).1;
                continue;
            }
            let (ws, we, word) = read_shell_word(command, pos);
            pos = we;
            if ws == we {
                break;
            }
            if word_may_run_curl_or_wget(word) {
                ranges.push((ws, end));
                break;
            }
            if command[ws..we].chars().any(is_py_space) {
                ranges.push((ws + 1, we));
            }
        }
    }
    ranges.sort_unstable();
    let mut starts: Vec<usize> = Vec::new();
    let mut ends: Vec<usize> = Vec::new();
    for (a, b) in ranges {
        if let Some(last) = ends.last_mut()
            && a <= *last
        {
            *last = (*last).max(b);
            continue;
        }
        starts.push(a);
        ends.push(b);
    }
    (starts, ends)
}

fn upload_flag_owned(owner: &(Vec<usize>, Vec<usize>), flag_start: usize) -> bool {
    let idx = owner.0.partition_point(|&s| s <= flag_start);
    idx > 0 && flag_start < owner.1[idx - 1]
}

fn word_may_run_curl_or_wget(word: &str) -> bool {
    let deob = deobfuscate(word);
    let names = [
        basename(&deob).to_string(),
        super::pystr::last_path_part(word).to_string(),
    ];
    let is_tool = |n: &str| {
        let l = n.to_lowercase();
        let l = l.strip_suffix(".exe").unwrap_or(&l);
        l == "curl" || l == "wget"
    };
    if names.iter().any(|n| is_tool(n)) {
        return true;
    }
    for name in &names {
        if name.contains(['*', '?', '[']) {
            let lower = name.to_lowercase();
            if ["curl", "wget", "curl.exe", "wget.exe"]
                .iter()
                .any(|t| fnmatch::fnmatchcase(t, &lower))
            {
                return true;
            }
        }
    }
    let unquoted = word.trim_start_matches(['\'', '"']);
    if unquoted.starts_with('$') || unquoted.starts_with('`') {
        return true;
    }
    !unquoted.starts_with('-')
        && !is_env_assignment(word)
        && (word.contains('$') || word.contains('`'))
}

fn quoted_text_is_executed(variant: &str, pattern: &Re) -> bool {
    let mut prev_start: Option<usize> = None;
    for (start, _, word) in iter_shell_command_word_spans(variant) {
        let stage_start = prev_start;
        prev_start = Some(start);
        let lower = basename(&deobfuscate(&word)).to_lowercase();
        let name = lower.strip_suffix(".exe").unwrap_or(&lower);
        if !PS_QUOTED_SCRIPT_LAUNCHERS.contains(&name) {
            continue;
        }
        let segment = lower_preserving_flags(&shell_command_segment(variant, start));
        if name == "cmd" && CMD_SLASH_C_RE.match_end(&segment, 0).is_none() {
            continue;
        }
        if pattern.is_match(&segment) {
            return true;
        }
        let before = super::pystr::rstrip(&variant[stage_start.unwrap_or(0)..start]);
        if (name == "pwsh" || name == "powershell")
            && stage_start.is_some()
            && before.ends_with('|')
            && !before.ends_with("||")
            && pattern.is_match(&lower_preserving_flags(before))
        {
            return true;
        }
    }
    false
}

// --- dangerous -------------------------------------------------------------------------------

/// Every dangerous description in detection order (may repeat); `only` restricts to those rules.
fn iter_dangerous_descriptions(
    command: &str,
    only: Option<&[&str]>,
    sink: &mut dyn FnMut(&str) -> bool,
) {
    if command_parser_limit_exceeded(command) {
        if only.is_none() {
            sink(PARSER_LIMIT_DESCRIPTION);
        }
        return;
    }
    if is_verification_artifact_cleanup(command) {
        return;
    }
    if only.is_none() {
        let folded: String = command.replace('\0', "").nfkc().collect();
        let mut found: Vec<&str> = classify_osascript(&folded).into_iter().collect();
        found.sort_unstable();
        for d in found {
            if sink(d) {
                return;
            }
        }
    }
    let wanted = |d: &str| only.is_none_or(|o| o.contains(&d));
    let mut capped = Capped::on();
    let mut stopped = false;
    command_detection_variants(command, 0, &mut capped, false, &mut |variant| {
        if budget::tripped() {
            return true;
        }
        let lower = lower_preserving_flags(&variant);
        let mut masked: Option<String> = None;
        for (m, d) in DANGEROUS.iter() {
            if !wanted(d) {
                continue;
            }
            let hit = if QUOTE_MASKED_DANGEROUS_DESCRIPTIONS.contains(d)
                || *d == PS_PIPE_ALIAS_DESCRIPTION
            {
                let mk = masked
                    .get_or_insert_with(|| lower_preserving_flags(&mask_quoted_prose(&variant)));
                m.search(mk).is_some()
                    || (*d == PS_PIPE_ALIAS_DESCRIPTION
                        && m.search(&lower).is_some()
                        && matches!(m, Matcher::Re(re) if quoted_text_is_executed(&variant, re)))
            } else if *d == CREDENTIAL_UPLOAD_DESCRIPTION {
                let Matcher::Re(re) = m else { continue };
                let starts: Vec<usize> = re.find_iter(&lower, 0).map(|x| x.start()).collect();
                if starts.is_empty() {
                    false
                } else {
                    let owner = upload_flag_owner_ranges(&lower);
                    starts.iter().any(|s| upload_flag_owned(&owner, *s))
                }
            } else {
                m.search(&lower).is_some()
            };
            if hit && sink(d) {
                stopped = true;
                return true;
            }
        }
        false
    });
    if stopped || budget::tripped() {
        return;
    }
    if capped.any() && only.is_none() && sink(PARSER_LIMIT_DESCRIPTION) {
        return;
    }
    if let Some(o) = only {
        if o.contains(&INVISIBLE_UNICODE_DESCRIPTION)
            && HIDDEN_VARIATION_SELECTOR_RE.is_match(command)
        {
            sink(INVISIBLE_UNICODE_DESCRIPTION);
        }
        return;
    }
    let normalized = normalize_command_for_detection(command);
    for (d, _) in execution_flag_findings(&normalized) {
        if sink(&d) {
            return;
        }
    }
    if lifecycle::contains_gateway_lifecycle_command(command)
        && sink(GATEWAY_LIFECYCLE_SPLICE_DESCRIPTION)
    {
        return;
    }
    if HIDDEN_VARIATION_SELECTOR_RE.is_match(command) {
        sink(INVISIBLE_UNICODE_DESCRIPTION);
    }
}

/// Dangerous patterns -> `(is_dangerous, pattern_key, description)` for the first match.
pub fn detect_dangerous_command(command: &str) -> (bool, Option<String>, Option<String>) {
    let (found, tripped) = budget::with_budget(command, || {
        let mut first: Option<String> = None;
        iter_dangerous_descriptions(command, None, &mut |d| {
            first = Some(d.to_string());
            true
        });
        first
    });
    let mut description = if tripped {
        Some(SCAN_INCOMPLETE_DESCRIPTION.to_string())
    } else {
        found
    };
    if description.is_none() && hardline_scan_incomplete(command) {
        description = Some(SCAN_INCOMPLETE_DESCRIPTION.to_string());
    }
    match description {
        Some(d) => (true, Some(d.clone()), Some(d)),
        None => (false, None, None),
    }
}

/// Pattern keys of every content-level rule the command matches.
pub fn detect_content_rule_keys(command: &str) -> Vec<String> {
    let (keys, tripped) = budget::with_budget(command, || {
        let mut keys: Vec<String> = Vec::new();
        iter_dangerous_descriptions(command, Some(&CONTENT_RULE_DESCRIPTIONS), &mut |d| {
            if !keys.iter().any(|k| k == d) {
                keys.push(d.to_string());
            }
            false
        });
        keys
    });
    if tripped { Vec::new() } else { keys }
}
