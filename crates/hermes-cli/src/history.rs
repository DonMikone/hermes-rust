//! REPL history in prompt_toolkit's `FileHistory` format (`<home>/.hermes_history`): every entry
//! is `\n# <datetime>\n` followed by its lines, each prefixed with `+`.

use std::io::Write;
use std::path::{Path, PathBuf};

/// `<home>/.hermes_history` (`cli_init_mixin.py:435`).
pub fn path(home: &Path) -> PathBuf {
    home.join(".hermes_history")
}

/// Parse history text, oldest entry first (`FileHistory.load_history_strings`, reversed).
pub fn parse(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut flush = |cur: &mut String, has: &mut bool| {
        if *has {
            // "".join(lines)[:-1]: drop the trailing newline of the last line.
            let mut s = std::mem::take(cur);
            s.pop();
            out.push(s);
        }
        cur.clear();
        *has = false;
    };
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix('+') {
            cur.push_str(rest);
            has = true;
        } else {
            flush(&mut cur, &mut has);
        }
    }
    // A last line without '\n' still counts like Python's iteration (its `[:-1]` eats a char).
    flush(&mut cur, &mut has);
    out
}

/// Entries of `path`, oldest first; missing/unreadable → empty.
pub fn load(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .map(|b| parse(&String::from_utf8_lossy(&b)))
        .unwrap_or_default()
}

/// Render one entry as `FileHistory.store_string` writes it.
pub fn format_entry(entry: &str, stamp: &str) -> String {
    let mut s = format!("\n# {stamp}\n");
    for line in entry.split('\n') {
        s.push('+');
        s.push_str(line);
        s.push('\n');
    }
    s
}

/// `str(datetime.datetime.now())`.
fn now_stamp() -> String {
    let now = chrono::Local::now();
    let micros = now.timestamp_subsec_micros();
    if micros == 0 {
        now.format("%Y-%m-%d %H:%M:%S").to_string()
    } else {
        format!("{}.{micros:06}", now.format("%Y-%m-%d %H:%M:%S"))
    }
}

/// Append one entry.
pub fn append(path: &Path, entry: &str) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(format_entry(entry, &now_stamp()).as_bytes())
}

/// reedline history backed by the FileHistory file (entries are appended as they are submitted).
pub struct FileHistory {
    path: PathBuf,
    entries: Vec<String>,
}

impl FileHistory {
    pub fn open(path: PathBuf) -> Self {
        let entries = load(&path);
        FileHistory { path, entries }
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Record a submitted input (consecutive duplicates are kept once, like prompt_toolkit's
    /// in-memory dedupe of the last entry).
    pub fn push(&mut self, entry: &str) {
        if entry.trim().is_empty() || self.entries.last().is_some_and(|l| l == entry) {
            return;
        }
        self.entries.push(entry.to_string());
        let _ = append(&self.path, entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_multiline_and_special_lines() {
        let entries = ["hello", "two\nlines", "+plus start", "# not a comment", ""];
        let mut text = String::new();
        for e in entries {
            text.push_str(&format_entry(e, "2026-01-02 03:04:05.000006"));
        }
        assert_eq!(parse(&text), entries);
    }

    #[test]
    fn parses_prompt_toolkit_file() {
        let text =
            "\n# 2025-05-01 10:00:00.123456\n+/help\n\n# 2025-05-01 10:00:01.5\n+line a\n+line b\n";
        assert_eq!(parse(text), vec!["/help", "line a\nline b"]);
    }

    #[test]
    fn append_then_load() {
        let dir = tempfile::tempdir().unwrap();
        let p = path(dir.path());
        append(&p, "first").unwrap();
        append(&p, "multi\nline").unwrap();
        assert_eq!(load(&p), vec!["first", "multi\nline"]);
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.starts_with("\n# "));
        assert!(raw.ends_with("+multi\n+line\n"));
    }
}
