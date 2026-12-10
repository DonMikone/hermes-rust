//! Same-string download-then-run detection (`approval/detection/fetch_exec.py`).

use super::patterns::SHELL_NAMES;
use super::pystr::split_ws;
use super::shell_heredoc::mask_heredoc_bodies_for_shell_scan;
use crate::approval::pyre::{Re, frag};
use fancy_regex::Captures;
use std::collections::HashMap;
use std::sync::LazyLock;

macro_rules! table_re {
    ($name:ident, $key:literal) => {
        static $name: LazyLock<Re> = LazyLock::new(|| Re::table($key));
    };
}
table_re!(FETCH_RE, "fetch_exec._FETCH_RE");
table_re!(SEGMENT_END_RE, "fetch_exec._SEGMENT_END_RE");
table_re!(TARGET_RE, "fetch_exec._TARGET_RE");
table_re!(REDIRECT_RE, "fetch_exec._REDIRECT_RE");
table_re!(ARGS_RE, "fetch_exec._ARGS_RE");
table_re!(STDIN_RE, "fetch_exec._STDIN_RE");
table_re!(LOOKUP_ONLY_RE, "fetch_exec._LOOKUP_ONLY_RE");
table_re!(CURL_REMOTE_NAME_RE, "fetch_exec._CURL_REMOTE_NAME_RE");
table_re!(URL_RE, "fetch_exec._URL_RE");
table_re!(PS_READ_RUN_RE, "fetch_exec._PS_READ_RUN_RE");
table_re!(RUN_RE, "fetch_exec.run_re");
table_re!(READ_RUN_RE, "fetch_exec.read_run_re");
static CAT_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"\bcat\b", 0));
static SHELL_CHECK: LazyLock<Re> =
    LazyLock::new(|| Re::new(frag("fetch_exec._SHELL_CHECK_FLAG"), 0));
static SHELL_VALUE: LazyLock<Re> =
    LazyLock::new(|| Re::new(frag("fetch_exec._SHELL_VALUE_FLAG"), 0));
static PS_VALUE: LazyLock<Re> = LazyLock::new(|| Re::new(frag("fetch_exec._PS_VALUE_FLAG"), 0));
static NODE_CHECK: LazyLock<Re> = LazyLock::new(|| Re::new(r"-c|--check", 0));
static RUBY_CHECK: LazyLock<Re> = LazyLock::new(|| Re::new(r"-w?c[cw]*+", 0));
static PHP_CHECK: LazyLock<Re> = LazyLock::new(|| Re::new(r"-l", 0));
static PY_VALUE: LazyLock<Re> = LazyLock::new(|| Re::new(r"-[WX]", 0));
static NODE_VALUE: LazyLock<Re> = LazyLock::new(|| Re::new(r"-r|--require|--import", 0));
static RUBY_VALUE: LazyLock<Re> = LazyLock::new(|| Re::new(r"-[rI]", 0));
static NEVER: LazyLock<Re> = LazyLock::new(|| Re::new(r"(?!)", 0));
static SHELL_OPTION: LazyLock<Re> = LazyLock::new(|| Re::new(r"[-+]\S*", 0));
static CMD_OPTION: LazyLock<Re> = LazyLock::new(|| Re::new(r"/\S*|(?i:call)", 0));
static DASH_OPTION: LazyLock<Re> = LazyLock::new(|| Re::new(r"-\S*", 0));
static SHELL_STDIN_FLAG: LazyLock<Re> = LazyLock::new(|| Re::new(r"-[a-zA-Z]*s[a-zA-Z]*", 0));

fn base(path: &str) -> &str {
    let p = path.trim_end_matches('/');
    p.rsplit('/').next().unwrap_or(p)
}

fn is_shell(tool: &str) -> bool {
    SHELL_NAMES.contains(&tool)
}

fn check_flag(tool: &str) -> Option<&'static Re> {
    match tool {
        t if is_shell(t) => Some(&SHELL_CHECK),
        "node" => Some(&NODE_CHECK),
        "ruby" => Some(&RUBY_CHECK),
        "php" => Some(&PHP_CHECK),
        _ => None,
    }
}

fn value_flag(tool: &str) -> &'static Re {
    if is_shell(tool) {
        return &SHELL_VALUE;
    }
    match if tool.starts_with("python") {
        "python"
    } else {
        tool
    } {
        "python" => &PY_VALUE,
        "node" => &NODE_VALUE,
        "ruby" => &RUBY_VALUE,
        "pwsh" | "powershell" => &PS_VALUE,
        _ => &NEVER,
    }
}

fn split_args<'a>(tool: &str, words: &[&'a str]) -> (Vec<&'a str>, Vec<&'a str>) {
    let option: &Re = if is_shell(tool) {
        &SHELL_OPTION
    } else if tool == "cmd" {
        &CMD_OPTION
    } else {
        &DASH_OPTION
    };
    let value = value_flag(tool);
    let mut flags = Vec::new();
    let mut i = 0;
    while i < words.len() && option.fullmatch(words[i]) {
        flags.push(words[i]);
        i += if value.fullmatch(words[i]) { 2 } else { 1 };
    }
    (flags, words[i.min(words.len())..].to_vec())
}

fn check_only(tool: &str, flags: &[&str]) -> bool {
    match check_flag(tool) {
        Some(check) => !flags.is_empty() && flags.iter().all(|f| check.fullmatch(f)),
        None => false,
    }
}

fn group<'t>(c: &Captures<'t, str>, name: &str) -> Option<&'t str> {
    c.name(name).map(|m| m.as_str())
}

/// `DownloadThenRunMatcher`: a writer (curl/wget, or `cat` for heredoc writes) puts FILE on disk
/// and a later command in the same string runs it.
pub struct DownloadThenRun {
    writer: &'static Re,
}

impl DownloadThenRun {
    pub fn fetch() -> Self {
        DownloadThenRun { writer: &FETCH_RE }
    }

    fn cat() -> Self {
        DownloadThenRun { writer: &CAT_RE }
    }

    fn targets(&self, text: &str) -> HashMap<String, usize> {
        let mut targets: HashMap<String, usize> = HashMap::new();
        let mut pos = 0;
        while let Some(fetch) = self.writer.search_from(text, pos) {
            let seg_end = SEGMENT_END_RE
                .search_from(text, fetch.end())
                .map_or(text.len(), |m| m.start());
            let seg = &text[..seg_end];
            for t in TARGET_RE.captures_iter(seg, fetch.end()) {
                if let (Some(g), Some(m)) = (t.get(1), t.get(0)) {
                    targets
                        .entry(base(g.as_str()).to_string())
                        .or_insert(m.end());
                }
            }
            if fetch.as_str().to_lowercase() == "curl"
                && CURL_REMOTE_NAME_RE
                    .captures_iter(seg, fetch.end())
                    .any(|m| m.get(1).is_none_or(|g| g.as_str().contains('O')))
            {
                for url in URL_RE.find_iter(seg, fetch.end()) {
                    let u = url.as_str();
                    let u = u.split('?').next().unwrap_or("");
                    let u = u.split('#').next().unwrap_or("").trim_end_matches('/');
                    let name = u.rsplit('/').next().unwrap_or("");
                    if !name.is_empty() {
                        targets.entry(name.to_string()).or_insert(seg_end);
                    }
                }
            }
            if seg_end <= pos {
                break;
            }
            pos = seg_end;
        }
        targets
    }

    fn operand_ran(
        &self,
        run: &Captures<'_, str>,
        text: &str,
        targets: &HashMap<String, usize>,
    ) -> bool {
        let tool = group(run, "tool").unwrap_or("").to_lowercase();
        let prog_end = run.name("prog").map_or(0, |m| m.end());
        let args_end = ARGS_RE.match_end(text, prog_end).unwrap_or(prog_end);
        let args = &text[prog_end..args_end];
        let cleaned = REDIRECT_RE.replace_all(args, " ");
        let words = split_ws(&cleaned);
        let (flags, rest) = split_args(&tool, &words);
        let stdin;
        let operand = match rest.first() {
            Some(r) => *r,
            None => match STDIN_RE.captures(args) {
                Some(c) => {
                    stdin = c.get(1).map_or("", |m| m.as_str()).to_string();
                    stdin.as_str()
                }
                None => return false,
            },
        };
        if check_only(&tool, &flags) {
            return false;
        }
        let key = operand.trim_matches(['\'', '"']).replace('\\', "/");
        let start = run.get(0).map_or(0, |m| m.start());
        targets.get(base(&key)).is_some_and(|t| start >= *t)
    }

    fn runs_content(&self, read: &Captures<'_, str>) -> bool {
        let tool = group(read, "rtool")
            .or_else(|| group(read, "ptool"))
            .unwrap_or("")
            .to_lowercase();
        let raw = group(read, "rflags")
            .or_else(|| group(read, "pargs"))
            .unwrap_or("");
        let cleaned = REDIRECT_RE.replace_all(raw, " ");
        let words = split_ws(&cleaned);
        let (flags, rest) = split_args(&tool, &words);
        if check_only(&tool, &flags) {
            return false;
        }
        if read.name("piped").is_none() {
            return rest.is_empty();
        }
        let shell = is_shell(&tool);
        rest.is_empty()
            || flags
                .iter()
                .any(|f| *f == "-" || (shell && SHELL_STDIN_FLAG.fullmatch(f)))
    }

    /// Span of the run of a just-written file, or `None`.
    pub fn search(&self, text: &str) -> Option<(usize, usize)> {
        let targets = self.targets(text);
        let from = *targets.values().min()?;
        let ran = |name: &str, at: usize| targets.get(base(name)).is_some_and(|t| at >= *t);
        for run in RUN_RE.captures_iter(text, from) {
            let whole = run.get(0).expect("group 0");
            let prog = group(&run, "prog").unwrap_or("").trim_matches(['\'', '"']);
            let prog_ran = prog.contains('/') && ran(prog, whole.start());
            let tool = group(&run, "tool").unwrap_or("").to_lowercase();
            let syntax_only = check_flag(&tool).is_some_and(|flag| {
                let flags = split_ws(group(&run, "flags").unwrap_or(""));
                !flags.is_empty() && flags.iter().all(|f| flag.fullmatch(f))
            });
            let mut file_ran =
                ran(group(&run, "file").unwrap_or(""), whole.start()) && !syntax_only;
            file_ran = file_ran || (!tool.is_empty() && self.operand_ran(&run, text, &targets));
            if (prog_ran || file_ran) && !LOOKUP_ONLY_RE.is_match(whole.as_str()) {
                return Some((whole.start(), whole.end()));
            }
        }
        for read in READ_RUN_RE.captures_iter(text, from) {
            let whole = read.get(0).expect("group 0");
            let file = group(&read, "file")
                .or_else(|| group(&read, "piped"))
                .unwrap_or("");
            if ran(file, whole.start()) && self.runs_content(&read) {
                return Some((whole.start(), whole.end()));
            }
        }
        for read in PS_READ_RUN_RE.captures_iter(text, from) {
            let whole = read.get(0).expect("group 0");
            let last = ["iex", "block", "piped", "sourced"]
                .iter()
                .find_map(|n| group(&read, n))
                .unwrap_or("");
            if ran(&last.replace('\\', "/"), whole.start()) {
                return Some((whole.start(), whole.end()));
            }
        }
        None
    }
}

static CAT_WRITER: LazyLock<DownloadThenRun> = LazyLock::new(DownloadThenRun::cat);

/// Body-dropped copies, plus the raw command where the floors (or a later run of a dropped
/// `cat` body's file) need it.
pub fn heredoc_scan_sources(command: &str, floors: bool) -> Vec<String> {
    let data_dropped = mask_heredoc_bodies_for_shell_scan(command, false);
    let mut out: Vec<String> = Vec::with_capacity(3);
    let push = |out: &mut Vec<String>, s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if floors {
        let code_dropped = mask_heredoc_bodies_for_shell_scan(command, true);
        push(&mut out, data_dropped);
        push(&mut out, code_dropped);
        push(&mut out, command.to_string());
        return out;
    }
    let runs_written = data_dropped != command && CAT_WRITER.search(&data_dropped).is_some();
    let code_dropped = mask_heredoc_bodies_for_shell_scan(command, true);
    push(&mut out, data_dropped);
    push(&mut out, code_dropped);
    if runs_written {
        push(&mut out, command.to_string());
    }
    out
}
