//! Python `str` semantics the detector relies on (`isspace`, `split()`, `strip()`, `basename`).

/// The char starting at byte `i`.
#[inline]
pub fn char_at(s: &str, i: usize) -> Option<char> {
    s.get(i..)?.chars().next()
}

/// The char ending at byte `i`.
#[inline]
pub fn prev_char(s: &str, i: usize) -> Option<char> {
    s.get(..i)?.chars().next_back()
}

/// `str.isspace()` for one char (Unicode White_Space plus the ASCII separators `\x1c`-`\x1f`).
#[inline]
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `s.split()`.
pub fn split_ws(s: &str) -> Vec<&str> {
    s.split(is_py_space).filter(|w| !w.is_empty()).collect()
}

/// `s.strip()`.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `s.lstrip()`.
pub fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_py_space)
}

/// `s.rstrip()`.
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_py_space)
}

/// `os.path.basename` (POSIX: after the last `/`; Windows also splits on `\`).
pub fn basename(p: &str) -> &str {
    let cut = if cfg!(windows) {
        p.rfind(['/', '\\'])
    } else {
        p.rfind('/')
    };
    match cut {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// `re.split(r"[\\/]", word)[-1]`.
pub fn last_path_part(p: &str) -> &str {
    match p.rfind(['/', '\\']) {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// `str.lower()`.
pub fn lower(s: &str) -> String {
    s.to_lowercase()
}

/// `s.removesuffix(x)`.
pub fn removesuffix<'a>(s: &'a str, x: &str) -> &'a str {
    s.strip_suffix(x).unwrap_or(s)
}

/// `s.partition(sep)` -> (head, found, tail).
pub fn partition<'a>(s: &'a str, sep: &str) -> (&'a str, bool, &'a str) {
    match s.find(sep) {
        Some(i) => (&s[..i], true, &s[i + sep.len()..]),
        None => (s, false, ""),
    }
}

/// Byte length of `s` in chars (`len(s)`).
#[inline]
pub fn clen(s: &str) -> usize {
    s.chars().count()
}

/// Splice sorted non-overlapping `(start, end, text)` edits into `s` (`_splice`).
pub fn splice(s: &str, edits: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(s.len() + edits.len());
    let mut prev = 0;
    for (a, b, t) in edits {
        out.push_str(&s[prev..*a]);
        out.push_str(t);
        prev = *b;
    }
    out.push_str(&s[prev..]);
    out
}

/// Spaces covering `s[a..b]` byte for byte (offsets into the masked copy stay valid).
pub fn blank(len: usize) -> String {
    " ".repeat(len)
}
