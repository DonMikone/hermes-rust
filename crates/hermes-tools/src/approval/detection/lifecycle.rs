//! Gateway-lifecycle command scan (`cron/lifecycle_guard.contains_gateway_lifecycle_command` and
//! the host-interpreter kill branch it ends with). The approval detector uses it to catch
//! lifecycle verbs spelled with quote splicing (`launchctl kick"start"`).

use super::env;
use super::shell_heredoc::strip_inert_heredoc_bodies;
use super::shlex;
use crate::approval::pyre::Re;
use std::sync::LazyLock;

macro_rules! table_re {
    ($name:ident, $key:literal) => {
        static $name: LazyLock<Re> = LazyLock::new(|| Re::table($key));
    };
}
table_re!(LIFECYCLE_RE, "lifecycle_guard._GATEWAY_LIFECYCLE_PATTERN");
table_re!(
    PROFILE_FLAG_RE,
    "lifecycle_guard._PROFILE_FLAG_LIFECYCLE_PATTERN"
);
table_re!(CONTINUATION_RE, "lifecycle_guard._SHELL_LINE_CONTINUATION");
table_re!(ARGV_PUNCT_RE, "lifecycle_guard._ARGV_LIST_PUNCTUATION");
table_re!(
    LAUNCHCTL_VERBS_RE,
    "lifecycle_guard._LAUNCHCTL_LIFECYCLE_VERBS_RE"
);
table_re!(GATEWAY_LABEL_RE, "lifecycle_guard._HERMES_GATEWAY_LABEL_RE");
table_re!(KILL_VERB_RE, "lifecycle_guard._KILL_VERB_RE");
table_re!(
    INTERPRETER_IMAGE_RE,
    "lifecycle_guard._INTERPRETER_IMAGE_RE"
);
table_re!(ERE_TAIL_RE, "lifecycle_guard._ERE_TAIL");
table_re!(ERE_WILDCARD_ONLY_RE, "lifecycle_guard._ERE_WILDCARD_ONLY");
table_re!(
    CMDLINE_TOKEN_RE,
    "lifecycle_guard._GATEWAY_CMDLINE_TOKEN_RE"
);
table_re!(ENV_ASSIGNMENT_RE, "lifecycle_guard._ENV_ASSIGNMENT");
static IMAGENAME_RE: LazyLock<Re> =
    LazyLock::new(|| Re::new(r#"(?i)\s*['"]?imagename\s+eq\s+(\S+)"#, 0));

const NAME_KILLERS: [&str; 4] = ["pkill", "killall", "taskkill", "stop-process"];
const NAME_ENUMERATORS: [&str; 3] = ["pgrep", "pidof", "get-process"];
const TRANSPARENT_PREFIXES: [&str; 20] = [
    "sudo",
    "doas",
    "env",
    "nohup",
    "setsid",
    "nice",
    "ionice",
    "stdbuf",
    "timeout",
    "exec",
    "command",
    "builtin",
    "eatmydata",
    "pkexec",
    "su",
    "runuser",
    "setpriv",
    "systemd-run",
    "nsenter",
    "unshare",
];
const MAX_PREFIX_PEELS: usize = 8;

fn prefix_value_options(name: &str) -> &'static [&'static str] {
    match name {
        "sudo" => &[
            "-u", "-g", "-U", "-C", "-p", "-r", "-t", "-T", "--user", "--group", "--prompt",
        ],
        "doas" => &["-u", "-C"],
        "env" => &["-u", "--unset", "-S", "--split-string", "-C", "--chdir"],
        "nice" => &["-n", "--adjustment"],
        "ionice" => &["-c", "-n", "-p", "--class", "--classdata"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "timeout" => &["-s", "-k", "--signal", "--kill-after"],
        "pkexec" => &["--user"],
        "su" => &["-s", "--shell", "-g", "--group", "-G", "--supp-group"],
        "runuser" => &[
            "-u",
            "--user",
            "-s",
            "--shell",
            "-g",
            "--group",
            "-G",
            "--supp-group",
        ],
        "setpriv" => &[
            "--reuid",
            "--regid",
            "--groups",
            "--inh-caps",
            "--ambient-caps",
            "--bounding-set",
            "--selinux-label",
            "--apparmor-profile",
        ],
        "systemd-run" => &[
            "-u",
            "--unit",
            "-p",
            "--property",
            "-E",
            "--setenv",
            "--slice",
            "--description",
            "--uid",
            "--gid",
            "--on-calendar",
            "--service-type",
        ],
        "nsenter" => &[
            "-t", "--target", "-S", "--setuid", "-G", "--setgid", "-r", "--root", "-w", "--wd",
        ],
        "unshare" => &[
            "--map-user",
            "--map-group",
            "--setgroups",
            "-R",
            "--root",
            "-w",
            "--wd",
        ],
        _ => &[],
    }
}

fn killer_value_options(name: &str) -> &'static [&'static str] {
    match name {
        "pkill" | "pgrep" => &[
            "-g",
            "--pgroup",
            "-G",
            "--group",
            "-P",
            "--parent",
            "-s",
            "--session",
            "-t",
            "--terminal",
            "-u",
            "--euid",
            "-U",
            "--uid",
            "-F",
            "--pidfile",
            "--ns",
            "--nslist",
            "-d",
            "--delimiter",
            "--signal",
            "-O",
            "--older",
            "-r",
            "--runstates",
            "--cgroup",
            "-A",
            "--ignore-ancestors",
        ],
        "killall" => &[
            "-s",
            "--signal",
            "-u",
            "--user",
            "-o",
            "--older-than",
            "-y",
            "--younger-than",
            "-n",
            "--ns",
            "-Z",
            "--context",
        ],
        "pidof" => &["-o", "--omit-pid", "-S", "--separator"],
        _ => &[],
    }
}

fn split_logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let (mut single, mut double, mut escape) = (false, false, false);
    for ch in text.chars() {
        if escape {
            escape = false;
        } else if ch == '\\' {
            escape = true;
        } else if ch == '\'' && !double {
            single = !single;
        } else if ch == '"' && !single {
            double = !double;
        } else if ch == '\n' && !single && !double {
            lines.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Python `str.splitlines()`.
fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r'
                && let Some(&(_, '\n')) = it.peek()
            {
                it.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn shlex_tokens(line: &str) -> Option<Vec<String>> {
    shlex::lex(line, ";&|()", "#")
}

fn split_segments(tokens: Vec<String>) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut seg = Vec::new();
    for t in tokens {
        if !t.is_empty() && t.chars().all(|c| ";&|()".contains(c)) {
            if !seg.is_empty() {
                out.push(std::mem::take(&mut seg));
            }
            continue;
        }
        seg.push(t);
    }
    if !seg.is_empty() {
        out.push(seg);
    }
    out
}

fn iter_command_segments(command: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for line in split_logical_lines(&command.replace("\\\n", "")) {
        match shlex_tokens(&line) {
            Some(tokens) => out.extend(split_segments(tokens)),
            None => {
                for physical in splitlines(&line) {
                    if let Some(tokens) = shlex_tokens(physical) {
                        out.extend(split_segments(tokens));
                    }
                }
            }
        }
    }
    out
}

/// `Path(token).name or token`.
fn executable_name(token: &str) -> &str {
    let name = token
        .split('/')
        .rfind(|c| !c.is_empty() && *c != ".")
        .unwrap_or("");
    if name.is_empty() { token } else { name }
}

fn peel_transparent_prefixes(segment: &[String], mut index: usize) -> usize {
    for _ in 0..MAX_PREFIX_PEELS {
        if index >= segment.len() {
            return index;
        }
        let name = executable_name(&segment[index]);
        if !TRANSPARENT_PREFIXES.contains(&name) {
            return index;
        }
        let values = prefix_value_options(name);
        let is_timeout = name == "timeout";
        index += 1;
        while index < segment.len() {
            let token = &segment[index];
            if token == "--" {
                index += 1;
                break;
            }
            if values.contains(&token.as_str()) {
                index += 2;
                continue;
            }
            if token.starts_with('-') || ENV_ASSIGNMENT_RE.match_end(token, 0).is_some() {
                index += 1;
                continue;
            }
            break;
        }
        if is_timeout && index < segment.len() && !segment[index].starts_with('-') {
            index += 1;
        }
    }
    index
}

fn executed_command_index(segment: &[String]) -> Option<usize> {
    let index = segment
        .iter()
        .position(|t| ENV_ASSIGNMENT_RE.match_end(t, 0).is_none())?;
    let index = peel_transparent_prefixes(segment, index);
    (index < segment.len()).then_some(index)
}

fn host_name() -> String {
    env().host_exe.to_lowercase()
}

fn is_interpreter_image(value: &str, substring: bool) -> bool {
    let lowered = value.trim().trim_matches(['"', '\'']).to_lowercase();
    let name = lowered.strip_suffix(".exe").unwrap_or(&lowered);
    if name.is_empty() {
        return false;
    }
    let host = host_name();
    if name.ends_with('*') {
        let prefix = name.trim_end_matches('*');
        return "python".starts_with(prefix) || host.starts_with(prefix);
    }
    if INTERPRETER_IMAGE_RE.match_end(name, 0).is_some()
        || name == host.strip_suffix(".exe").unwrap_or(&host)
    {
        return true;
    }
    substring && name.chars().count() >= 2 && "python".starts_with(name)
}

fn pattern_reaches_host_interpreter(pattern: &str, full_cmdline: bool, exact: bool) -> bool {
    let core = pattern
        .trim()
        .trim_matches(['"', '\''])
        .trim_start_matches('^');
    let core = core.strip_suffix('$').unwrap_or(core);
    let (mut head, mut rest) = if full_cmdline {
        let (h, _, r) = super::pystr::partition(core, " ");
        (h.to_string(), r.to_string())
    } else {
        (core.to_string(), String::new())
    };
    if !is_interpreter_image(&head, !exact)
        && let Some(m) = ERE_TAIL_RE.search(&head)
    {
        rest = format!("{} {}", &head[m.start()..], rest);
        head = head[..m.start()].to_string();
    }
    if !is_interpreter_image(&head, !exact) {
        return full_cmdline && CMDLINE_TOKEN_RE.is_match(core);
    }
    rest.trim().is_empty()
        || ERE_WILDCARD_ONLY_RE.match_end(&rest, 0).is_some()
        || rest.to_lowercase().contains("hermes")
}

fn killer_targets_host_interpreter(name: &str, args: &[String]) -> bool {
    if matches!(name, "pkill" | "pgrep" | "killall" | "pidof") {
        let regex_flag = args
            .iter()
            .any(|t| ["-r", "--regexp", "-x", "--exact"].contains(&t.as_str()));
        let exact = name == "pidof" || ((name == "killall") != regex_flag);
        let full =
            matches!(name, "pkill" | "pgrep") && args.iter().any(|t| t == "-f" || t == "--full");
        let mut operands: Vec<&String> = Vec::new();
        let mut p = 0;
        while p < args.len() {
            let token = &args[p];
            if token == "--" {
                operands.extend(&args[p + 1..]);
                break;
            }
            if killer_value_options(name).contains(&token.as_str()) {
                p += 2;
                continue;
            }
            if !token.starts_with('-') {
                operands.push(token);
            }
            p += 1;
        }
        return operands
            .iter()
            .any(|op| pattern_reaches_host_interpreter(op, full, exact));
    }
    if name == "taskkill" {
        for (p, token) in args.iter().enumerate().take(args.len().saturating_sub(1)) {
            let option = token.to_lowercase();
            let option = option.trim_start_matches(['/', '-']);
            let value = &args[p + 1];
            if option == "im" && is_interpreter_image(value, false) {
                return true;
            }
            if option == "fi"
                && let Some(c) = IMAGENAME_RE.match_at(value, 0)
                && is_interpreter_image(c.get(1).map_or("", |m| m.as_str()), false)
            {
                return true;
            }
        }
        return false;
    }
    let mut values: Vec<String> = Vec::new();
    for (p, token) in args.iter().enumerate() {
        let (option, _, inline) = super::pystr::partition(token, ":");
        if ["-name", "-processname", "-n"].contains(&option.to_lowercase().as_str()) {
            values.push(if inline.is_empty() {
                args.get(p + 1).cloned().unwrap_or_default()
            } else {
                inline.to_string()
            });
        } else if name == "get-process"
            && !token.starts_with('-')
            && (p == 0 || !args[p - 1].starts_with('-'))
        {
            values.push(token.clone());
        }
    }
    values
        .iter()
        .any(|v| v.split(',').any(|part| is_interpreter_image(part, false)))
}

fn segment_names_host_interpreter(tokens: &[String], killers: &[&str]) -> bool {
    let norm = |t: &str| {
        let l = executable_name(t).to_lowercase();
        l.strip_suffix(".exe").map(str::to_string).unwrap_or(l)
    };
    let mut candidates: Vec<usize> = executed_command_index(tokens).into_iter().collect();
    candidates.extend((0..tokens.len()).filter(|&i| killers.contains(&norm(&tokens[i]).as_str())));
    candidates.into_iter().any(|p| {
        let name = norm(&tokens[p]);
        killers.contains(&name.as_str()) && killer_targets_host_interpreter(&name, &tokens[p + 1..])
    })
}

/// A process killer aimed at the interpreter image hosting the gateway.
pub fn contains_host_interpreter_kill(text: &str) -> bool {
    let normalized = CONTINUATION_RE.replace_all(text, " ");
    let kill_verb = KILL_VERB_RE.is_match(&normalized);
    for segment in iter_command_segments(&normalized) {
        let joined = segment.join(" ");
        let stripped = ARGV_PUNCT_RE.replace_all(&joined, " ");
        let mut sets = vec![segment.clone()];
        if stripped != joined {
            sets.push(
                super::pystr::split_ws(&stripped)
                    .into_iter()
                    .map(String::from)
                    .collect(),
            );
        }
        for tokens in sets {
            if segment_names_host_interpreter(&tokens, &NAME_KILLERS) {
                return true;
            }
            if kill_verb && segment_names_host_interpreter(&tokens, &NAME_ENUMERATORS) {
                return true;
            }
        }
    }
    false
}

fn named_profile_is_current(named: &str) -> bool {
    match env().profile.as_deref() {
        Some(cur) if !cur.trim().is_empty() => {
            named.trim().to_lowercase() == cur.trim().to_lowercase()
        }
        _ => false,
    }
}

/// `text` contains a gateway lifecycle command (raw, profile-flag, tokenized and launchctl passes).
pub fn contains_gateway_lifecycle_command(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let text = strip_inert_heredoc_bodies(text, false);
    let normalized = CONTINUATION_RE.replace_all(&text, " ");
    if LIFECYCLE_RE.is_match(&normalized) {
        return true;
    }
    if let Some(c) = PROFILE_FLAG_RE.captures(&normalized) {
        let named = c.get(1).or_else(|| c.get(2)).map_or("", |m| m.as_str());
        if !named.is_empty() && named_profile_is_current(named.trim().trim_matches(['"', '\''])) {
            return true;
        }
    }
    for segment in iter_command_segments(&normalized) {
        let joined = segment.join(" ");
        if !joined.is_empty() && LIFECYCLE_RE.is_match(&joined) {
            return true;
        }
        let stripped = ARGV_PUNCT_RE.replace_all(&joined, " ");
        if stripped != joined && LIFECYCLE_RE.is_match(&stripped) {
            return true;
        }
    }
    (LAUNCHCTL_VERBS_RE.is_match(&normalized) && GATEWAY_LABEL_RE.is_match(&normalized))
        || contains_host_interpreter_kill(&normalized)
}
