//! V4A patch parser/applier (`tools/patch_parser.py`): `*** Begin Patch` / `*** Update File:`
//! / `@@ hint @@` / `*** Add File:` / `*** Delete File:` / `*** Move File: a -> b`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use super::ops::{self, PatchResult};
use crate::difflib;
use crate::fuzzy_match::{
    boundary_note, format_no_match_hint, fuzzy_find_and_replace, is_already_applied,
};

pub const PATCH_SHAPE_ERROR: &str = "patch takes one of two shapes: path + old_string + new_string (find-and-replace), or patch alone (a V4A '*** Begin Patch' ... '*** End Patch' body). Send one and leave the other's fields out.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchShape {
    Replace,
    V4a,
}

/// `patch_shape(args)`.
pub fn patch_shape(args: &Map<String, Value>) -> Option<PatchShape> {
    let v4a = args
        .get("patch")
        .and_then(Value::as_str)
        .is_some_and(|b| !b.is_empty() && !b.chars().all(char::is_whitespace));
    let replace =
        crate::pyjson::truthy(args.get("path")) || crate::pyjson::truthy(args.get("old_string"));
    if v4a != replace {
        return Some(if v4a {
            PatchShape::V4a
        } else {
            PatchShape::Replace
        });
    }
    if !v4a {
        return None;
    }
    match args.get("mode").and_then(Value::as_str) {
        Some("replace") => Some(PatchShape::Replace),
        Some("patch") => Some(PatchShape::V4a),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Add,
    Update,
    Delete,
    Move,
}

#[derive(Debug, Clone, Default)]
pub struct Hunk {
    pub hint: Option<String>,
    /// (prefix, content)
    pub lines: Vec<(char, String)>,
}

#[derive(Debug, Clone)]
pub struct Operation {
    pub op: Op,
    pub file_path: String,
    pub new_path: Option<String>,
    pub hunks: Vec<Hunk>,
}

static BEGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\*\*\*\s*Begin\s+Patch\s*$").unwrap());
static END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\*\*\*\s*End\s+Patch\s*$").unwrap());
static OPS: LazyLock<Vec<(Op, Regex)>> = LazyLock::new(|| {
    vec![
        (
            Op::Update,
            Regex::new(r"^\*\*\*\s*Update\s+File:\s*(.+)").unwrap(),
        ),
        (
            Op::Add,
            Regex::new(r"^\*\*\*\s*Add\s+File:\s*(.+)").unwrap(),
        ),
        (
            Op::Delete,
            Regex::new(r"^\*\*\*\s*Delete\s+File:\s*(.+)").unwrap(),
        ),
        (
            Op::Move,
            Regex::new(r"^\*\*\*\s*Move\s+File:\s*(.+?)\s*->\s*(.+)").unwrap(),
        ),
    ]
});
static HINT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@@\s*(.+?)\s*@@").unwrap());
pub static SINGLE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(\*\*\*\s*(Update|Add|Delete)\s+File:\s*)(.+)$").unwrap());
pub static MOVE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(\*\*\*\s*Move\s+File:\s*)(.+?)\s*->\s*(.+)$").unwrap());

/// `parse_v4a_patch` → operations or `"Parse error: …"`.
pub fn parse(content: &str) -> Result<Vec<Operation>, String> {
    let lines: Vec<&str> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut start = None;
    let mut end = lines.len();
    for (i, l) in lines.iter().enumerate() {
        if BEGIN.is_match(l) {
            start = Some(i);
        } else if END.is_match(l) {
            end = i;
            break;
        }
    }
    let from = start.map_or(0, |s| s + 1);
    let mut ops: Vec<Operation> = Vec::new();
    let mut cur: Option<Operation> = None;
    let mut hunk: Option<Hunk> = None;
    fn flush_hunk(cur: &mut Option<Operation>, hunk: &mut Option<Hunk>) {
        if let (Some(op), Some(h)) = (cur.as_mut(), hunk.take())
            && !h.lines.is_empty()
        {
            op.hunks.push(h);
        }
    }
    for line in lines.get(from..end).unwrap_or(&[]) {
        let m = OPS
            .iter()
            .find_map(|(k, re)| re.captures(line).map(|c| (*k, c)));
        if let Some((kind, c)) = m {
            flush_hunk(&mut cur, &mut hunk);
            if let Some(op) = cur.take() {
                ops.push(op);
            }
            let op = Operation {
                op: kind,
                file_path: c[1].trim().to_owned(),
                new_path: (kind == Op::Move).then(|| c[2].trim().to_owned()),
                hunks: vec![],
            };
            hunk = (kind == Op::Add).then(Hunk::default);
            if matches!(kind, Op::Delete | Op::Move) {
                ops.push(op);
            } else {
                cur = Some(op);
            }
        } else if line.starts_with("@@") {
            if cur.is_some() {
                flush_hunk(&mut cur, &mut hunk);
                hunk = Some(Hunk {
                    hint: HINT.captures(line).map(|c| c[1].to_owned()),
                    lines: vec![],
                });
            }
        } else if cur.is_some() && !line.is_empty() {
            let h = hunk.get_or_insert_with(Hunk::default);
            let first = line.chars().next().unwrap_or(' ');
            if matches!(first, '+' | '-' | ' ') {
                h.lines.push((first, line[1..].to_owned()));
            } else if first != '\\' {
                h.lines.push((' ', (*line).to_owned()));
            }
        }
    }
    flush_hunk(&mut cur, &mut hunk);
    if let Some(op) = cur.take() {
        ops.push(op);
    }
    let mut errors = Vec::new();
    for op in &ops {
        if op.file_path.is_empty() {
            errors.push("Operation with empty file path".to_owned());
        }
        if op.op == Op::Update && op.hunks.is_empty() {
            errors.push(format!("UPDATE {}: no hunks found", py_repr(&op.file_path)));
        }
        if op.op == Op::Move && op.new_path.as_deref().is_none_or(str::is_empty) {
            errors.push(format!(
                "MOVE {}: missing destination path (expected 'src -> dst')",
                py_repr(&op.file_path)
            ));
        }
    }
    if errors.is_empty() {
        Ok(ops)
    } else {
        Err(format!("Parse error: {}", errors.join("; ")))
    }
}

/// Python `repr(str)` for plain strings.
pub fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

fn split_hunk(h: &Hunk) -> (Vec<&str>, Vec<&str>) {
    (
        h.lines
            .iter()
            .filter(|l| l.0 != '+')
            .map(|l| l.1.as_str())
            .collect(),
        h.lines
            .iter()
            .filter(|l| l.0 != '-')
            .map(|l| l.1.as_str())
            .collect(),
    )
}

fn count_occurrences(text: &str, pat: &str) -> usize {
    if pat.is_empty() {
        return text.chars().count() + 1;
    }
    text.char_indices()
        .filter(|(i, _)| text[*i..].starts_with(pat))
        .count()
}

fn hint_ambiguity(content: &str, hint: &str, tail: &str) -> (usize, String) {
    let n = count_occurrences(content, hint);
    (
        n,
        if n > 1 {
            format!("context hint '{hint}' is ambiguous ({n} occurrences){tail}")
        } else {
            String::new()
        },
    )
}

/// Lexical overlay key so path aliases share one entry.
fn overlay_key(path: &str, cwd: &str) -> String {
    let path = path.trim();
    let raw = if path.starts_with('/') || !cwd.starts_with('/') {
        path.to_owned()
    } else {
        format!("{cwd}/{path}")
    };
    let segs: Vec<&str> = raw
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let last = raw.rsplit('/').next().unwrap_or("");
    let tail = if !segs.is_empty() && (last.is_empty() || last == ".") {
        "/"
    } else {
        ""
    };
    format!(
        "{}{}{tail}",
        if raw.starts_with('/') { "/" } else { "" },
        segs.join("/")
    )
}

struct Ctx<'a> {
    home: &'a Path,
    cwd: String,
}

impl Ctx<'_> {
    fn abs(&self, p: &str) -> String {
        if Path::new(p).is_absolute() {
            p.to_owned()
        } else {
            format!("{}/{p}", self.cwd)
        }
    }
    fn raw(&self, p: &str) -> ops::ReadResult {
        ops::read_file_raw(&self.abs(p))
    }
}

fn validate(ops: &[Operation], c: &Ctx) -> Vec<String> {
    let mut errors = Vec::new();
    let mut real = 0usize;
    let mut pending: HashMap<String, String> = HashMap::new();
    let mut removed: HashSet<String> = HashSet::new();
    let key = |p: &str| overlay_key(p, &c.cwd);
    let read_checked = |p: &str,
                        pending: &HashMap<String, String>,
                        removed: &HashSet<String>|
     -> (Option<String>, Option<String>, bool) {
        let k = key(p);
        if let Some(v) = pending.get(&k) {
            return (Some(v.clone()), None, false);
        }
        if removed.contains(&k) {
            return (None, Some("file not found".into()), false);
        }
        let r = c.raw(p);
        match r.error {
            Some(e) => (None, Some(e), r.too_large),
            None => (Some(r.content), None, false),
        }
    };
    let occupied =
        |p: &str, pending: &HashMap<String, String>, removed: &HashSet<String>| -> Option<String> {
            let k = key(p);
            if pending.contains_key(&k) {
                return Some("exists".into());
            }
            if removed.contains(&k) {
                return None;
            }
            let r = c.raw(p);
            match r.error {
                None => Some("exists".into()),
                Some(_) if r.not_found => None,
                Some(e) => Some(format!("could not confirm the path is free — {e}")),
            }
        };
    for op in ops {
        match op.op {
            Op::Update => {
                let (content, err, _) = read_checked(&op.file_path, &pending, &removed);
                let Some(mut sim) = content.filter(|_| err.is_none()) else {
                    errors.push(format!(
                        "{}: {}",
                        op.file_path,
                        err.unwrap_or_else(|| "file content unavailable".into())
                    ));
                    continue;
                };
                for (idx, h) in op.hunks.iter().enumerate() {
                    let (search, replace) = split_hunk(h);
                    if search == replace {
                        real += h.lines.iter().any(|l| l.0 == '-' || l.0 == '+') as usize;
                        continue;
                    }
                    real += 1;
                    if search.is_empty() {
                        if let Some(hint) = &h.hint {
                            let (n, amb) = hint_ambiguity(&sim, hint, "");
                            if n == 0 {
                                errors.push(format!(
                                    "{}: addition-only hunk context hint '{hint}' not found",
                                    op.file_path
                                ));
                            } else if !amb.is_empty() {
                                errors.push(format!("{}: addition-only hunk {amb}", op.file_path));
                            }
                        }
                        continue;
                    }
                    let (sp, rp) = (search.join("\n"), replace.join("\n"));
                    let (new_sim, count, _, err) =
                        fuzzy_find_and_replace(&sim, &sp, &rp, false, None);
                    if count > 0 {
                        sim = new_sim;
                    } else if !is_already_applied(&sim, &sp, &rp) {
                        let label = h
                            .hint
                            .as_ref()
                            .map_or("(no hint)".to_owned(), |h| format!("'{h}'"));
                        let e = err.unwrap_or_default();
                        errors.push(format!(
                            "{}: hunk {} {label} not found{}{}",
                            op.file_path,
                            idx + 1,
                            if e.is_empty() {
                                String::new()
                            } else {
                                format!(" — {e}")
                            },
                            format_no_match_hint(&e, 0, &sp, &sim)
                        ));
                    }
                }
                pending.insert(key(&op.file_path), sim);
            }
            Op::Delete => {
                real += 1;
                if let Some(d) = ops::entry_write_denied(&c.abs(&op.file_path), c.home, "Delete") {
                    errors.push(d);
                    continue;
                }
                let (_, err, too_large) = read_checked(&op.file_path, &pending, &removed);
                if err.is_some() && !too_large {
                    errors.push(format!("{}: file not found for deletion", op.file_path));
                } else {
                    removed.insert(key(&op.file_path));
                    pending.remove(&key(&op.file_path));
                }
            }
            Op::Move => {
                real += 1;
                let dst = op.new_path.clone().unwrap_or_default();
                if let Some(d) = [&op.file_path, &dst]
                    .iter()
                    .find_map(|p| ops::entry_write_denied(&c.abs(p), c.home, "Move"))
                {
                    errors.push(d);
                    continue;
                }
                let (src, src_err, _) = read_checked(&op.file_path, &pending, &removed);
                if src_err.is_some() {
                    errors.push(format!("{}: source file not found for move", op.file_path));
                }
                match occupied(&dst, &pending, &removed) {
                    Some(s) if s == "exists" => errors.push(format!(
                        "{dst}: destination already exists — move would overwrite"
                    )),
                    Some(s) => errors.push(format!("{dst}: {s}")),
                    None if src_err.is_none() => {
                        pending.insert(key(&dst), src.unwrap_or_default());
                        removed.insert(key(&op.file_path));
                        pending.remove(&key(&op.file_path));
                    }
                    None => {}
                }
            }
            Op::Add => {
                real += 1;
                match occupied(&op.file_path, &pending, &removed) {
                    Some(s) if s == "exists" => errors.push(format!(
                        "{}: file already exists — use Update File, not Add File",
                        op.file_path
                    )),
                    Some(s) => errors.push(format!("{}: {s}", op.file_path)),
                    None => {
                        removed.remove(&key(&op.file_path));
                        let body: Vec<&str> = op
                            .hunks
                            .iter()
                            .flat_map(|h| {
                                h.lines.iter().filter(|l| l.0 == '+').map(|l| l.1.as_str())
                            })
                            .collect();
                        pending.insert(key(&op.file_path), body.join("\n"));
                    }
                }
            }
        }
    }
    if errors.is_empty() && real == 0 {
        errors.push("Patch contains no changes (only context lines were provided)".into());
    }
    errors
}

struct Applied {
    diff: String,
    lint: Option<Value>,
    write: Option<(String, Option<String>, Option<String>)>,
    notes: Vec<String>,
}

fn unified(path: &str, old: &str, new: Option<&str>) -> String {
    difflib::text_diff(
        old,
        new.unwrap_or(""),
        &format!("a/{path}"),
        &if new.is_none() {
            "/dev/null".into()
        } else {
            format!("b/{path}")
        },
    )
}

fn apply_one(op: &Operation, c: &Ctx) -> Result<Applied, String> {
    let abs = c.abs(&op.file_path);
    match op.op {
        Op::Add => {
            let rb = c.raw(&op.file_path);
            if rb.error.is_none() {
                return Err(format!(
                    "{}: file already exists — use Update File, not Add File",
                    op.file_path
                ));
            }
            if !rb.not_found {
                return Err(format!(
                    "{}: could not confirm the path is free — {}",
                    op.file_path,
                    rb.error.unwrap_or_default()
                ));
            }
            let lines: Vec<&str> = op
                .hunks
                .iter()
                .flat_map(|h| h.lines.iter().filter(|l| l.0 == '+').map(|l| l.1.as_str()))
                .collect();
            let w = ops::write_file(&abs, &lines.join("\n"), None, c.home);
            if let Some(e) = w.error {
                return Err(e);
            }
            let diff = format!(
                "--- /dev/null\n+++ b/{}\n{}",
                op.file_path,
                lines
                    .iter()
                    .map(|l| format!("+{l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            Ok(Applied {
                diff,
                lint: w.lint,
                write: Some((abs, Some(String::new()), w.content_sha256)),
                notes: vec![],
            })
        }
        Op::Delete => {
            let rr = c.raw(&op.file_path);
            if rr.error.is_some() && !rr.too_large {
                return Err(format!("Cannot delete {}: file not found", op.file_path));
            }
            let w = ops::delete_file(&abs, c.home);
            if let Some(e) = w.error {
                return Err(e);
            }
            let d = if rr.too_large {
                String::new()
            } else {
                unified(&op.file_path, &rr.content, None)
            };
            Ok(Applied {
                diff: if d.is_empty() {
                    format!("# Deleted: {}", op.file_path)
                } else {
                    d
                },
                lint: None,
                write: None,
                notes: vec![],
            })
        }
        Op::Move => {
            let dst = op.new_path.clone().unwrap_or_default();
            let d = c.raw(&dst);
            if d.error.is_none() {
                return Err(format!(
                    "{dst}: destination already exists — move would overwrite"
                ));
            }
            if !d.not_found {
                return Err(format!(
                    "{dst}: could not confirm the destination is free — {}",
                    d.error.unwrap_or_default()
                ));
            }
            let w = ops::move_file(&abs, &c.abs(&dst), c.home);
            if let Some(e) = w.error {
                return Err(e);
            }
            Ok(Applied {
                diff: format!("# Moved: {} -> {dst}", op.file_path),
                lint: None,
                write: None,
                notes: vec![],
            })
        }
        Op::Update => {
            let rr = c.raw(&op.file_path);
            if rr.error.is_some() {
                return Err(format!(
                    "Cannot read file: {}",
                    rr.error
                        .unwrap_or_else(|| "file content unavailable".into())
                ));
            }
            let current = rr.content;
            let mut new_content = current.clone();
            let mut notes = Vec::new();
            let mut strategies: Vec<String> = Vec::new();
            for h in &op.hunks {
                let (search, replace) = split_hunk(h);
                if !search.is_empty() && search == replace {
                    continue;
                }
                let (sp, rp) = (search.join("\n"), replace.join("\n"));
                if search.is_empty() {
                    new_content = insert_addition_only(&new_content, h, &rp)?;
                    continue;
                }
                let (nc, count, strategy, mut error) =
                    fuzzy_find_and_replace(&new_content, &sp, &rp, false, Some(&mut notes));
                new_content = nc;
                if !(error.is_some() && count == 0) {
                    if count > 0 {
                        strategies.extend(strategy);
                    }
                    continue;
                }
                if let Some(pos) = h
                    .hint
                    .as_ref()
                    .and_then(|hint| new_content.find(hint.as_str()))
                {
                    let ws = floor_char(&new_content, pos.saturating_sub(500));
                    let we = floor_char(&new_content, (pos + 2000).min(new_content.len()));
                    let (wn, count, strategy, err) = fuzzy_find_and_replace(
                        &new_content[ws..we],
                        &sp,
                        &rp,
                        false,
                        Some(&mut notes),
                    );
                    if count > 0 {
                        strategies.extend(strategy);
                        new_content = format!("{}{wn}{}", &new_content[..ws], &new_content[we..]);
                        error = None;
                    } else {
                        error = err;
                    }
                }
                if let Some(e) = error {
                    if is_already_applied(&new_content, &sp, &rp) {
                        continue;
                    }
                    return Err(format!(
                        "Could not apply hunk: {e}{}",
                        format_no_match_hint(&e, 0, &sp, &new_content)
                    ));
                }
            }
            let w = ops::write_file(&abs, &new_content, Some(&current), c.home);
            if let Some(e) = w.error {
                return Err(e);
            }
            if let Some(n) = boundary_note(
                strategies.iter().map(|s| Some(s.as_str())),
                "the hunk's",
                &format!(" in {}", op.file_path),
            ) {
                notes.push(n);
            }
            Ok(Applied {
                diff: unified(&op.file_path, &current, Some(&new_content)),
                lint: w.lint,
                write: Some((abs, rr.content_sha256, w.content_sha256)),
                notes,
            })
        }
    }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn insert_addition_only(content: &str, h: &Hunk, insert: &str) -> Result<String, String> {
    if let Some(hint) = &h.hint {
        let (n, amb) = hint_ambiguity(content, hint, " — provide a more unique hint");
        if !amb.is_empty() {
            return Err(format!("Addition-only hunk: {amb}"));
        }
        if n == 1 {
            let at = content.find(hint.as_str()).unwrap_or(0);
            return Ok(match content[at..].find('\n') {
                None => format!("{content}\n{insert}"),
                Some(rel) => {
                    let eol = at + rel;
                    format!("{}{insert}\n{}", &content[..=eol], &content[eol + 1..])
                }
            });
        }
    }
    Ok(format!("{}\n{insert}\n", content.trim_end_matches('\n')))
}

/// `apply_v4a_operations`: validate everything, then apply.
pub fn apply(ops: &[Operation], home: &Path, cwd: &Path) -> PatchResult {
    let c = Ctx {
        home,
        cwd: cwd.to_string_lossy().into_owned(),
    };
    let bullets = |e: &[String]| {
        e.iter()
            .map(|e| format!("  • {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut errors = validate(ops, &c);
    if !errors.is_empty() {
        return PatchResult::err(format!(
            "Patch validation failed (no files were modified):\n{}",
            bullets(&errors)
        ));
    }
    let mut r = PatchResult::default();
    let mut diffs = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut lint = Map::new();
    for op in ops {
        let (verb, bucket) = match op.op {
            Op::Add => ("add", &mut r.files_created),
            Op::Delete => ("delete", &mut r.files_deleted),
            Op::Move => ("move", &mut r.files_modified),
            Op::Update => ("update", &mut r.files_modified),
        };
        match apply_one(op, &c) {
            Err(e) => errors.push(format!("Failed to {verb} {}: {e}", op.file_path)),
            Ok(a) => {
                bucket.push(match op.op {
                    Op::Move => format!(
                        "{} -> {}",
                        op.file_path,
                        op.new_path.clone().unwrap_or_default()
                    ),
                    _ => op.file_path.clone(),
                });
                diffs.push(a.diff);
                r.writes.extend(a.write);
                for n in a.notes {
                    if !notes.contains(&n) {
                        notes.push(n);
                    }
                }
                if let Some(l) = a.lint {
                    lint.insert(op.file_path.clone(), l);
                }
            }
        }
    }
    r.success = errors.is_empty();
    if !errors.is_empty() {
        r.error = Some(format!(
            "Apply phase failed (state may be inconsistent — run `git diff` to assess):\n{}",
            bullets(&errors)
        ));
    }
    r.diff = diffs.join("\n");
    r.lint = (!lint.is_empty()).then_some(Value::Object(lint));
    r.note = (!notes.is_empty()).then(|| notes.join("\n"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ops_and_errors() {
        let p = "*** Begin Patch\n*** Update File: a.py\n@@ def f @@\n-x = 1\n+x = 2\n*** Add File: b.txt\n+hi\n*** Delete File: c\n*** Move File: d -> e\n*** End Patch";
        let ops = parse(p).unwrap();
        assert_eq!(
            ops.iter().map(|o| o.op).collect::<Vec<_>>(),
            vec![Op::Update, Op::Add, Op::Delete, Op::Move]
        );
        assert_eq!(ops[0].hunks[0].hint.as_deref(), Some("def f"));
        assert_eq!(ops[3].new_path.as_deref(), Some("e"));
        assert_eq!(
            parse("*** Update File: a\n").unwrap_err(),
            "Parse error: UPDATE 'a': no hunks found"
        );
    }

    #[test]
    fn apply_is_atomic_on_validation_failure() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "one\ntwo\n").unwrap();
        let ops = parse("*** Begin Patch\n*** Update File: a.txt\n-two\n+TWO\n*** Update File: missing.txt\n-x\n+y\n*** End Patch").unwrap();
        let r = apply(&ops, d.path(), d.path());
        assert!(r.error.unwrap().starts_with(
            "Patch validation failed (no files were modified):\n  • missing.txt: File not found"
        ));
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "one\ntwo\n"
        );
        let ops = parse("*** Begin Patch\n*** Update File: a.txt\n-two\n+TWO\n*** Add File: n.txt\n+new\n*** End Patch").unwrap();
        let r = apply(&ops, d.path(), d.path());
        assert!(r.success, "{:?}", r.error);
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "one\nTWO\n"
        );
        assert_eq!(
            std::fs::read_to_string(d.path().join("n.txt")).unwrap(),
            "new"
        );
        assert_eq!(r.files_created, vec!["n.txt"]);
    }

    #[test]
    fn shape_detection() {
        let m = |v: Value| patch_shape(v.as_object().unwrap());
        assert_eq!(
            m(serde_json::json!({"path": "a", "old_string": "x", "new_string": ""})),
            Some(PatchShape::Replace)
        );
        assert_eq!(
            m(serde_json::json!({"patch": "*** Begin Patch"})),
            Some(PatchShape::V4a)
        );
        assert_eq!(m(serde_json::json!({"patch": "  ", "path": ""})), None);
        assert_eq!(m(serde_json::json!({"patch": "x", "path": "a"})), None);
        assert_eq!(
            m(serde_json::json!({"patch": "x", "path": "a", "mode": "patch"})),
            Some(PatchShape::V4a)
        );
    }
}
