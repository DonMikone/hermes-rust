//! Tool-batch parallelism planner (`agent/tool_dispatch_helpers.py::_plan_tool_batch_segments`).
//!
//! A batch becomes ordered `Parallel`/`Sequential` segments of call indices. Call order is kept
//! exactly; barriers are never-parallel tools, unparseable/non-object arguments and anything not
//! known parallel-safe. Path-scoped tools join a run unless a writer overlaps a reservation.

use regex::Regex;
use serde_json::{Map, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

/// `_MAX_TOOL_WORKERS`.
pub const MAX_TOOL_WORKERS: usize = 8;

const NEVER_PARALLEL: &[&str] = &[
    "clarify",
    "manage_connections",
    "manage_catalog",
    "setup_beat",
    "set_theme",
];
const PARALLEL_SAFE: &[&str] = &[
    "connectors__execute",
    "image_generate",
    "read_file",
    "search_files",
    "session_search",
    "skill_view",
    "skills_list",
    "vision_analyze",
    "web_extract",
    "web_search",
    "tool_search",
    "tool_describe",
];
const PATH_READERS: &[&str] = &["read_file", "search_files"];
const PATH_WRITERS: &[&str] = &["write_file", "patch"];

static V4A_FILE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\*\*\*\s*(?:Update|Add|Delete)\s+File:\s*(.+)$").unwrap());
static V4A_MOVE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\*\*\*\s*Move\s+File:\s*(.+?)\s*->\s*(.+)$").unwrap());

/// One segment of a planned batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Parallel(Vec<usize>),
    Sequential(Vec<usize>),
}

/// `_extract_file_mutation_targets` for `write_file` / `patch`.
pub fn file_mutation_targets(tool: &str, args: &Map<String, Value>) -> Vec<String> {
    use hermes_tools::files::v4a::{PatchShape, patch_shape};
    let shape = match tool {
        "write_file" => Some(PatchShape::Replace),
        "patch" => patch_shape(args),
        _ => return vec![],
    };
    match shape {
        Some(PatchShape::Replace) => match args.get("path") {
            Some(Value::String(p)) if !p.is_empty() => vec![p.clone()],
            Some(v) if !v.is_null() && v != &Value::Bool(false) => vec![v.to_string()],
            _ => vec![],
        },
        Some(PatchShape::V4a) => {
            let body = args.get("patch").and_then(Value::as_str).unwrap_or("");
            let mut out: Vec<String> = V4A_FILE_HEADER
                .captures_iter(body)
                .map(|c| c[1].trim().to_string())
                .collect();
            for c in V4A_MOVE_HEADER.captures_iter(body) {
                out.push(c[1].trim().to_string());
                out.push(c[2].trim().to_string());
            }
            out.retain(|p| !p.is_empty());
            out
        }
        None => vec![],
    }
}

/// Lexical `abspath` (collapse `.`/`..`) of `p` against `base`.
fn abspath(p: &Path, base: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `os.path.realpath` for possibly-missing paths: resolve the longest existing prefix.
fn realpath(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            let mut out = c;
            out.extend(rest.iter().rev());
            return out;
        }
        match (
            existing.file_name().map(|n| n.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// `_canonical_path`: expanduser + abspath + realpath + normcase.
pub fn canonical_path(raw: &str, cwd: &Path) -> PathBuf {
    let expanded = match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(raw),
    };
    let real = realpath(&abspath(&expanded, cwd));
    if cfg!(windows) {
        PathBuf::from(real.to_string_lossy().to_lowercase())
    } else {
        real
    }
}

/// `_extract_parallel_scope_paths`: every canonical path a path-scoped call reserves.
fn scope_paths(tool: &str, args: &Map<String, Value>, cwd: &Path) -> Vec<PathBuf> {
    use hermes_tools::files::v4a::{PatchShape, patch_shape};
    let raw: Vec<String> = if tool == "patch" && patch_shape(args) == Some(PatchShape::V4a) {
        file_mutation_targets(tool, args)
    } else {
        match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => vec![p.to_string()],
            _ if tool == "search_files" => vec![".".into()],
            _ => vec![],
        }
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for r in raw.iter().filter(|r| !r.trim().is_empty()) {
        let c = canonical_path(r, cwd);
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// `_paths_overlap`: one path is a component-prefix of the other.
fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (ac, bc): (Vec<_>, Vec<_>) = (a.components().collect(), b.components().collect());
    if ac.is_empty() || bc.is_empty() {
        return false;
    }
    let n = ac.len().min(bc.len());
    ac[..n] == bc[..n]
}

/// `_batch_admission`: `None` = barrier, else (scoped paths, is_writer).
fn admission(
    name: &str,
    arguments: &str,
    cwd: &Path,
    mcp_parallel_safe: &dyn Fn(&str) -> bool,
) -> Option<(Vec<PathBuf>, bool)> {
    if NEVER_PARALLEL.contains(&name) {
        return None;
    }
    let Ok(Value::Object(args)) = serde_json::from_str::<Value>(arguments) else {
        return None;
    };
    // ponytail: no `tool_call` bridge peeling and no registry execution_timeout barrier — the Rust
    // registry has neither deferred tools nor per-tool transport budgets yet.
    if PATH_READERS.contains(&name) || PATH_WRITERS.contains(&name) {
        let scoped = scope_paths(name, &args, cwd);
        return (!scoped.is_empty()).then(|| (scoped, PATH_WRITERS.contains(&name)));
    }
    (PARALLEL_SAFE.contains(&name) || mcp_parallel_safe(name)).then(|| (vec![], false))
}

/// `_plan_tool_batch_segments` over `(name, raw_arguments)` calls.
pub fn plan(
    calls: &[(&str, &str)],
    cwd: &Path,
    mcp_parallel_safe: &dyn Fn(&str) -> bool,
) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut reserved: Vec<(PathBuf, bool)> = Vec::new();

    fn extend_seq(segments: &mut Vec<Segment>, idx: &[usize]) {
        if let Some(Segment::Sequential(v)) = segments.last_mut() {
            v.extend_from_slice(idx);
        } else {
            segments.push(Segment::Sequential(idx.to_vec()));
        }
    }
    fn close(
        segments: &mut Vec<Segment>,
        current: &mut Vec<usize>,
        reserved: &mut Vec<(PathBuf, bool)>,
    ) {
        if current.len() >= 2 {
            segments.push(Segment::Parallel(std::mem::take(current)));
        } else if !current.is_empty() {
            extend_seq(segments, current);
            current.clear();
        }
        reserved.clear();
    }

    for (i, (name, args)) in calls.iter().enumerate() {
        let Some((paths, writer)) = admission(name, args, cwd, mcp_parallel_safe) else {
            close(&mut segments, &mut current, &mut reserved);
            extend_seq(&mut segments, &[i]);
            continue;
        };
        let conflict = paths.iter().any(|p| {
            reserved
                .iter()
                .any(|(e, ew)| (writer || *ew) && paths_overlap(p, e))
        });
        if conflict {
            close(&mut segments, &mut current, &mut reserved);
        }
        reserved.extend(paths.into_iter().map(|p| (p, writer)));
        current.push(i);
    }
    close(&mut segments, &mut current, &mut reserved);
    segments
}

/// Worker cap for a parallel segment (`_max_workers_for_tool_batch`).
pub fn max_workers(names: &[&str], image_parallel_limit: usize) -> usize {
    if names.is_empty() {
        return 0;
    }
    let mut cap = MAX_TOOL_WORKERS;
    if names.contains(&"image_generate") {
        cap = cap.min(image_parallel_limit.clamp(1, MAX_TOOL_WORKERS));
    }
    names.len().min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> bool {
        false
    }

    fn p(calls: &[(&str, &str)], cwd: &Path) -> Vec<Segment> {
        plan(calls, cwd, &none)
    }

    // tests/agent/test_tool_batch_segmentation.py (contract)
    #[test]
    fn all_parallel_safe_is_one_parallel_segment() {
        let cwd = std::env::temp_dir();
        let s = p(
            &[
                ("web_search", r#"{"query":"a"}"#),
                ("web_search", r#"{"query":"b"}"#),
            ],
            &cwd,
        );
        assert_eq!(s, vec![Segment::Parallel(vec![0, 1])]);
    }

    #[test]
    fn barrier_splits_runs_and_singletons_demote() {
        let cwd = std::env::temp_dir();
        let s = p(
            &[
                ("web_search", "{}"),
                ("web_extract", "{}"),
                ("clarify", "{}"),
                ("web_search", "{}"),
                ("terminal", r#"{"command":"ls"}"#),
                ("web_search", "{}"),
                ("web_search", "{}"),
            ],
            &cwd,
        );
        assert_eq!(
            s,
            vec![
                Segment::Parallel(vec![0, 1]),
                Segment::Sequential(vec![2, 3, 4]),
                Segment::Parallel(vec![5, 6]),
            ]
        );
    }

    #[test]
    fn unparseable_or_non_object_args_are_barriers() {
        let cwd = std::env::temp_dir();
        let s = p(
            &[
                ("web_search", "{bad"),
                ("web_search", "[1]"),
                ("web_search", "{}"),
            ],
            &cwd,
        );
        assert_eq!(s, vec![Segment::Sequential(vec![0, 1, 2])]);
    }

    #[test]
    fn readers_share_writers_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let s = p(
            &[
                ("read_file", r#"{"path":"a.txt"}"#),
                ("read_file", r#"{"path":"a.txt"}"#),
                ("write_file", r#"{"path":"a.txt","content":"x"}"#),
                ("read_file", r#"{"path":"b.txt"}"#),
            ],
            cwd,
        );
        assert_eq!(
            s,
            vec![Segment::Parallel(vec![0, 1]), Segment::Parallel(vec![2, 3])]
        );
    }

    #[test]
    fn directory_search_overlaps_file_write() {
        let dir = tempfile::tempdir().unwrap();
        let s = p(
            &[
                ("search_files", r#"{"pattern":"x"}"#),
                ("write_file", r#"{"path":"sub/f.txt","content":"x"}"#),
            ],
            dir.path(),
        );
        // bare search reserves "." which contains sub/f.txt → the writer starts a new (singleton) run
        assert_eq!(s, vec![Segment::Sequential(vec![0, 1])]);
    }

    #[test]
    fn path_scoped_without_path_is_barrier() {
        let cwd = std::env::temp_dir();
        let s = p(&[("read_file", "{}"), ("web_search", "{}")], &cwd);
        assert_eq!(s, vec![Segment::Sequential(vec![0, 1])]);
    }

    #[test]
    fn v4a_patch_scope_comes_from_headers() {
        let dir = tempfile::tempdir().unwrap();
        let body = "*** Begin Patch\n*** Update File: a.txt\n@@\n-x\n+y\n*** End Patch";
        let args = serde_json::json!({"patch": body, "path": "decoy.txt"}).to_string();
        let args_only = serde_json::json!({"patch": body}).to_string();
        // `path`+`patch` without `mode` has no shape: the scope falls back to `path` (decoy.txt)
        assert_eq!(
            p(
                &[("read_file", r#"{"path":"a.txt"}"#), ("patch", &args)],
                dir.path()
            ),
            vec![Segment::Parallel(vec![0, 1])]
        );
        let s = p(
            &[
                ("read_file", r#"{"path":"a.txt"}"#),
                ("patch", &args_only),
                ("read_file", r#"{"path":"b.txt"}"#),
            ],
            dir.path(),
        );
        assert_eq!(
            s,
            vec![Segment::Sequential(vec![0]), Segment::Parallel(vec![1, 2])]
        );
    }

    #[test]
    fn mcp_opt_in_is_parallel() {
        let cwd = std::env::temp_dir();
        let yes = |n: &str| n.starts_with("mcp_fast_");
        let s = plan(
            &[
                ("mcp_fast_a", "{}"),
                ("mcp_fast_b", "{}"),
                ("mcp_slow_c", "{}"),
            ],
            &cwd,
            &yes,
        );
        assert_eq!(
            s,
            vec![Segment::Parallel(vec![0, 1]), Segment::Sequential(vec![2])]
        );
    }

    #[test]
    fn worker_cap() {
        let names = vec!["web_search"; 20];
        assert_eq!(max_workers(&names, 4), 8);
        assert_eq!(
            max_workers(&["image_generate", "web_search", "web_search"], 2),
            2
        );
        assert_eq!(max_workers(&["web_search", "web_search"], 4), 2);
    }
}
