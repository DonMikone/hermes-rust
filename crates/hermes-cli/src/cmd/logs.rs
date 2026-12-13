//! `hermes-rs logs [name|list] [-n N] [-f] [--level] [--session] [--since] [--component]`
//! (upstream `hermes_cli/logs.py`).

use crate::cli::LogsArgs;
use std::io::{BufRead, Seek, SeekFrom};
use std::path::Path;

const LOG_FILES: &[(&str, &str)] = &[
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
    ("gui", "gui.log"),
    ("mcp", "mcp-stderr.log"),
];

/// `COMPONENT_PREFIXES` over Rust logger names (`hermes_gateway.runner`, …).
const COMPONENTS: &[(&str, &[&str])] = &[
    ("agent", &["hermes_agent", "hermes_llm", "hermes_memory"]),
    ("cli", &["hermes_cli"]),
    ("cron", &["hermes_cron"]),
    ("gateway", &["hermes_gateway", "hermes_platforms"]),
    ("gui", &["hermes_api"]),
    ("tools", &["hermes_tools", "hermes_mcp", "hermes_stt"]),
];

const LEVELS: &[&str] = &["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];

#[derive(Default)]
pub(crate) struct Filters {
    pub(crate) min_level: Option<usize>,
    pub(crate) session: Option<String>,
    pub(crate) since: Option<chrono::NaiveDateTime>,
    pub(crate) components: Option<&'static [&'static str]>,
}

fn timestamp(line: &str) -> Option<chrono::NaiveDateTime> {
    let b = line.as_bytes();
    (0..line.len().saturating_sub(18)).find_map(|i| {
        let s = line.get(i..i + 19)?;
        if !b[i].is_ascii_digit() {
            return None;
        }
        chrono::NaiveDateTime::parse_from_str(&s.replace('T', " "), "%Y-%m-%d %H:%M:%S").ok()
    })
}

fn level_of(line: &str) -> Option<usize> {
    LEVELS.iter().position(|l| line.contains(&format!(" {l} ")))
}

fn logger_name(line: &str) -> Option<&str> {
    let lvl = LEVELS
        .iter()
        .find_map(|l| line.find(&format!(" {l} ")).map(|i| i + l.len() + 2))?;
    let mut rest = line[lvl..].trim_start();
    if rest.starts_with('[') {
        rest = rest[rest.find(']')? + 1..].trim_start();
    }
    let end = rest.find(':')?;
    let name = &rest[..end];
    (!name.contains(' ')).then_some(name)
}

impl Filters {
    fn any(&self) -> bool {
        self.min_level.is_some()
            || self.session.is_some()
            || self.since.is_some()
            || self.components.is_some()
    }

    fn matches(&self, line: &str) -> bool {
        if let (Some(since), Some(ts)) = (self.since, timestamp(line))
            && ts < since
        {
            return false;
        }
        if let (Some(min), Some(l)) = (self.min_level, level_of(line))
            && l < min
        {
            return false;
        }
        if self.session.as_deref().is_some_and(|s| !line.contains(s)) {
            return false;
        }
        self.components
            .is_none_or(|p| logger_name(line).is_some_and(|n| p.iter().any(|x| n.starts_with(x))))
    }
}

/// `_LineFilter`: unstamped lines continue the record above.
pub(crate) fn filter_lines(lines: &[String], f: &Filters) -> Vec<String> {
    let mut carry: Option<bool> = None;
    lines
        .iter()
        .filter(|l| {
            if timestamp(l).is_some() {
                let v = f.matches(l);
                carry = Some(v);
                v
            } else {
                match carry {
                    Some(v) => v,
                    None => f.since.is_none() && f.min_level.is_none() && f.matches(l),
                }
            }
        })
        .cloned()
        .collect()
}

fn parse_since(s: &str) -> Option<chrono::NaiveDateTime> {
    let s = s.trim().to_lowercase();
    let unit = s.chars().last()?;
    let n: i64 = s[..s.len() - unit.len_utf8()].trim().parse().ok()?;
    let d = match unit {
        's' => chrono::Duration::seconds(n),
        'm' => chrono::Duration::minutes(n),
        'h' => chrono::Duration::hours(n),
        'd' => chrono::Duration::days(n),
        _ => return None,
    };
    Some(chrono::Local::now().naive_local() - d)
}

fn size_label(n: u64) -> String {
    if n < 1024 {
        format!("{n}B")
    } else if n < 1024 * 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{:.1}MB", n as f64 / (1024.0 * 1024.0))
    }
}

fn list(home: &Path, disp: &str) -> i32 {
    let dir = home.join("logs");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        println!("No logs directory at {disp}/logs/");
        return 0;
    };
    println!("Log files in {disp}/logs/:\n");
    let mut entries: Vec<_> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    let mut found = false;
    for p in entries
        .iter()
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "log"))
    {
        let m = std::fs::metadata(p).ok();
        let age = m
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(|t| {
                let secs = t.elapsed().map(|d| d.as_secs()).unwrap_or(0);
                if secs < 60 {
                    "just now".to_string()
                } else if secs < 3600 {
                    format!("{}m ago", secs / 60)
                } else if secs < 86400 {
                    format!("{}h ago", secs / 3600)
                } else {
                    chrono::DateTime::<chrono::Local>::from(t)
                        .format("%Y-%m-%d")
                        .to_string()
                }
            })
            .unwrap_or_default();
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        println!(
            "  {name:<25} {:>8}   {age}",
            size_label(m.map_or(0, |m| m.len()))
        );
        found = true;
    }
    if !found {
        println!("  (no log files yet — run 'hermes-rs chat' to generate logs)");
    }
    0
}

/// Entry.
pub(crate) fn run(home: &Path, a: LogsArgs) -> i32 {
    let disp = crate::dhh(home);
    let name = a.log_name.as_deref().unwrap_or("agent");
    if name == "list" {
        return list(home, &disp);
    }
    let Some((_, file)) = LOG_FILES.iter().find(|(n, _)| *n == name) else {
        let mut names: Vec<&str> = LOG_FILES.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        println!("Unknown log: '{name}'. Available: {}", names.join(", "));
        return 1;
    };
    let path = home.join("logs").join(file);
    if !path.exists() {
        println!("Log file not found: {}", path.display());
        println!("(Logs are created when Hermes runs — try 'hermes-rs chat' first)");
        return 1;
    }
    let mut f = Filters::default();
    if let Some(s) = &a.since {
        match parse_since(s) {
            Some(t) => f.since = Some(t),
            None => {
                println!("Invalid --since value: '{s}'. Use format like '1h', '30m', '2d'.");
                return 1;
            }
        }
    }
    if let Some(l) = &a.level {
        match LEVELS.iter().position(|x| x.eq_ignore_ascii_case(l)) {
            Some(i) => f.min_level = Some(i),
            None => {
                println!("Invalid --level: '{l}'. Use DEBUG, INFO, WARNING, ERROR, or CRITICAL.");
                return 1;
            }
        }
    }
    if let Some(c) = &a.component {
        match COMPONENTS.iter().find(|(n, _)| n.eq_ignore_ascii_case(c)) {
            Some((_, p)) => f.components = Some(p),
            None => {
                let names: Vec<&str> = COMPONENTS.iter().map(|(n, _)| *n).collect();
                println!("Unknown component: '{c}'. Available: {}", names.join(", "));
                return 1;
            }
        }
    }
    f.session = a.session.clone();
    let text = match std::fs::read(&path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            println!("Permission denied: {} ({e})", path.display());
            return 1;
        }
    };
    let all: Vec<String> = text.lines().map(|l| format!("{l}\n")).collect();
    let lines = if f.any() { filter_lines(&all, &f) } else { all };
    let tail = &lines[lines.len().saturating_sub(a.lines)..];
    let parts: Vec<String> = [
        ("level>", a.level.as_ref().map(|l| l.to_uppercase())),
        ("session", a.session.clone()),
        ("component", a.component.clone()),
        ("since", a.since.clone()),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| format!("{k}={v}")))
    .collect();
    let desc = if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    };
    let mode = if a.follow {
        "Ctrl+C to stop".to_string()
    } else {
        format!("last {}", a.lines)
    };
    println!("--- {disp}/logs/{file}{desc} ({mode}) ---");
    for l in tail {
        print!("{l}");
    }
    if !a.follow {
        return 0;
    }
    let Ok(mut fh) = std::fs::File::open(&path) else {
        return 1;
    };
    let _ = fh.seek(SeekFrom::End(0));
    let mut reader = std::io::BufReader::new(fh);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => std::thread::sleep(std::time::Duration::from_millis(300)),
            Ok(_) => {
                if !f.any() || f.matches(&line) {
                    print!("{line}");
                }
            }
            Err(_) => return 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_level_component_and_continuations() {
        let lines: Vec<String> = [
            "2026-01-01 10:00:00,001 INFO hermes_gateway.runner: started\n",
            "2026-01-01 10:00:01,001 DEBUG hermes_agent.turn: noisy\n",
            "2026-01-01 10:00:02,001 ERROR hermes_agent.turn: boom\n",
            "  traceback line\n",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let f = Filters {
            min_level: Some(1),
            ..Default::default()
        };
        assert_eq!(filter_lines(&lines, &f).len(), 3);
        let f = Filters {
            components: Some(&["hermes_agent"]),
            ..Default::default()
        };
        let got = filter_lines(&lines, &f);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[2].contains("traceback"));
        assert_eq!(logger_name(&lines[0]), Some("hermes_gateway.runner"));
    }
}
