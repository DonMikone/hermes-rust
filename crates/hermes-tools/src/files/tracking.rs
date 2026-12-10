//! Per-task read/search bookkeeping (`tools/file_tools_read_tracking.py`): loop detection,
//! read dedup, staleness stamps, whole-file write baselines, a short-TTL not-found cache and
//! consecutive patch failures. Every container is capped.

use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

use sha2::{Digest, Sha256};

const READ_HISTORY_CAP: usize = 500;
const DEDUP_CAP: usize = 1000;
const READ_TIMESTAMPS_CAP: usize = 1000;
const FULL_WRITE_BASELINES_CAP: usize = 1000;
const NOT_FOUND_CAP: usize = 500;
const NOT_FOUND_TTL_SECS: f64 = 60.0;
const PATCH_FAILURE_PATHS_CAP: usize = 64;
const READ_COVERAGE_RANGES_CAP: usize = 256;

/// `(dev, ino, size, mtime_ns, ctime_ns)`.
pub type Meta = (u64, u64, u64, i128, i128);
/// Metadata plus the sha256 of the bytes.
pub type Version = (Meta, [u8; 32]);

/// Insertion-ordered map with oldest-first eviction (`file_state._evict_oldest`).
#[derive(Debug)]
struct Ordered<K, V> {
    map: HashMap<K, V>,
    order: Vec<K>,
}

impl<K, V> Default for Ordered<K, V> {
    fn default() -> Self {
        Ordered {
            map: HashMap::new(),
            order: Vec::new(),
        }
    }
}

impl<K: std::hash::Hash + Eq + Clone, V> Ordered<K, V> {
    fn insert(&mut self, k: K, v: V, cap: usize) {
        if self.map.insert(k.clone(), v).is_none() {
            self.order.push(k);
        }
        if self.map.len() > cap {
            let drop = self.map.len() - cap;
            for k in self.order.drain(..drop) {
                self.map.remove(&k);
            }
        }
    }
    fn remove(&mut self, k: &K) -> Option<V> {
        let v = self.map.remove(k)?;
        self.order.retain(|x| x != k);
        Some(v)
    }
    fn get(&self, k: &K) -> Option<&V> {
        self.map.get(k)
    }
    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
    fn retain(&mut self, mut f: impl FnMut(&K) -> bool) {
        self.map.retain(|k, _| f(k));
        let map = &self.map;
        self.order.retain(|k| map.contains_key(k));
    }
}

type DedupKey = (String, u64, u64);

#[derive(Default, Debug)]
struct Coverage {
    version: Option<Version>,
    ranges: Vec<(u64, u64)>,
    redacted: bool,
}

#[derive(Default)]
struct TaskData {
    last_key: Option<String>,
    consecutive: u32,
    read_history: Ordered<(String, u64, u64), ()>,
    dedup: Ordered<DedupKey, Meta>,
    dedup_hits: Ordered<DedupKey, u32>,
    generation_reads: Ordered<DedupKey, ()>,
    read_timestamps: Ordered<String, SystemTime>,
    coverage: Ordered<String, Coverage>,
    baselines: Ordered<String, Version>,
    blind_patches: Ordered<String, String>,
    not_found: Ordered<(&'static str, String), (Instant, String)>,
    patch_failures: Ordered<String, u32>,
}

/// Process-wide tracker keyed by task id.
#[derive(Default)]
pub struct ReadTracker {
    tasks: Mutex<HashMap<String, TaskData>>,
}

/// `_file_metadata`.
pub fn file_metadata(path: &str) -> Option<Meta> {
    let md = std::fs::metadata(path).ok()?;
    Some(meta_of(&md))
}

fn meta_of(md: &std::fs::Metadata) -> Meta {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            md.dev(),
            md.ino(),
            md.size(),
            md.mtime() as i128 * 1_000_000_000 + md.mtime_nsec() as i128,
            md.ctime() as i128 * 1_000_000_000 + md.ctime_nsec() as i128,
        )
    }
    #[cfg(not(unix))]
    {
        let ns = |t: std::io::Result<SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i128)
        };
        (0, 0, md.len(), ns(md.modified()), ns(md.created()))
    }
}

/// `_file_version`: metadata + sha256, only when the file did not change while hashed.
pub fn file_version(path: &str) -> Option<Version> {
    let before = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let after = std::fs::metadata(path).ok()?;
    let m = meta_of(&before);
    (m == meta_of(&after)).then(|| (m, h.finalize().into()))
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn mtime(path: &str) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl ReadTracker {
    fn with<T>(&self, task: &str, f: impl FnOnce(&mut TaskData) -> T) -> T {
        let mut g = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        f(g.entry(task.to_owned()).or_default())
    }

    fn with_existing<T>(&self, task: &str, f: impl FnOnce(&mut TaskData) -> T) -> Option<T> {
        let mut g = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        g.get_mut(task).map(f)
    }

    /// `notify_other_tool_call`: any other tool resets the consecutive counter and caches.
    pub fn notify_other_tool_call(&self, task: &str) {
        self.with_existing(task, |t| {
            t.last_key = None;
            t.consecutive = 0;
            t.dedup_hits.clear();
            t.not_found.clear();
        });
    }

    /// `reset_file_dedup`: after compression the first read of each key serves content again.
    pub fn reset_file_dedup(&self, task: Option<&str>) {
        let mut g = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let targets: Vec<&mut TaskData> = match task {
            Some(t) => g.get_mut(t).into_iter().collect(),
            None => g.values_mut().collect(),
        };
        for t in targets {
            t.dedup_hits.clear();
            t.generation_reads.clear();
            let stale: Vec<String> = t
                .baselines
                .map
                .iter()
                .filter(|(p, v)| file_metadata(p) != Some(v.0))
                .map(|(p, _)| p.clone())
                .collect();
            for p in stale {
                t.baselines.remove(&p);
            }
        }
    }

    /// Forget a finished task (`clear_file_ops_cache`).
    pub fn forget(&self, task: Option<&str>) {
        let mut g = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        match task {
            Some(t) => {
                g.remove(t);
            }
            None => g.clear(),
        }
    }

    /// `_bump_consecutive` for an arbitrary key; returns the new count.
    pub fn bump(&self, task: &str, key: String) -> u32 {
        self.with(task, |t| {
            if t.last_key.as_deref() == Some(key.as_str()) {
                t.consecutive += 1;
            } else {
                t.last_key = Some(key);
                t.consecutive = 1;
            }
            t.consecutive
        })
    }

    /// `_check_not_found_cache`.
    pub fn check_not_found(&self, op: &'static str, resolved: &str, task: &str) -> Option<String> {
        let entry = self
            .with_existing(task, |t| {
                t.not_found.get(&(op, resolved.to_owned())).cloned()
            })
            .flatten()?;
        if entry.0.elapsed().as_secs_f64() > NOT_FOUND_TTL_SECS
            || std::path::Path::new(resolved).exists()
        {
            self.with_existing(task, |t| t.not_found.remove(&(op, resolved.to_owned())));
            return None;
        }
        Some(entry.1)
    }

    /// `_record_not_found`.
    pub fn record_not_found(&self, op: &'static str, resolved: &str, task: &str, json: String) {
        self.with(task, |t| {
            t.not_found.insert(
                (op, resolved.to_owned()),
                (Instant::now(), json),
                NOT_FOUND_CAP,
            )
        });
    }

    /// `_dedup_lookup` → (cached metadata, stub eligible).
    pub fn dedup_lookup(&self, task: &str, key: &DedupKey) -> (Option<Meta>, bool) {
        self.with(task, |t| {
            (
                t.dedup.get(key).copied(),
                t.generation_reads.get(key).is_some(),
            )
        })
    }

    /// `_dedup_stub_or_block` counter: returns the stub-hit count.
    pub fn dedup_hit(&self, task: &str, key: &DedupKey) -> u32 {
        self.with(task, |t| {
            let hits = t.dedup_hits.get(key).copied().unwrap_or(0) + 1;
            t.dedup_hits.insert(key.clone(), hits, DEDUP_CAP);
            hits
        })
    }

    /// `_record_successful_read` → consecutive count.
    #[allow(clippy::too_many_arguments)]
    pub fn record_successful_read(
        &self,
        task: &str,
        path: &str,
        resolved: &str,
        key: DedupKey,
        partial: bool,
        mut redacted: bool,
        end_line: Option<u64>,
        total_lines: Option<u64>,
        version_before: Option<Meta>,
        snapshot: Option<Version>,
    ) -> u32 {
        let version = version_before.and(snapshot.or_else(|| file_version(resolved)));
        let stable = version.is_some_and(|v| {
            Some(v.0) == version_before && file_metadata(resolved) == version_before
        });
        let now_mtime = mtime(resolved);
        self.with(task, |t| {
            t.dedup_hits.remove(&key);
            t.generation_reads.insert(key.clone(), (), DEDUP_CAP);
            let rk = format!("read\0{path}\0{}\0{}", key.1, key.2);
            if t.last_key.as_deref() == Some(rk.as_str()) {
                t.consecutive += 1;
            } else {
                t.last_key = Some(rk);
                t.consecutive = 1;
            }
            let count = t.consecutive;
            t.read_history
                .insert((path.to_owned(), key.1, key.2), (), READ_HISTORY_CAP);
            if let Some(m) = now_mtime {
                t.read_timestamps
                    .insert(resolved.to_owned(), m, READ_TIMESTAMPS_CAP);
            }
            let mut complete = false;
            if let (true, Some(v), true) = (stable, version, count < 4) {
                if let Some(vb) = version_before {
                    t.dedup.insert(key.clone(), vb, DEDUP_CAP);
                }
                complete = t.baselines.get(&resolved.to_owned()) == Some(&v);
                if !complete {
                    complete = !partial;
                    if partial && let Some(end) = end_line {
                        let entry = t.coverage.map.entry(resolved.to_owned()).or_default();
                        if entry.version != Some(v) || entry.ranges.len() > READ_COVERAGE_RANGES_CAP
                        {
                            *entry = Coverage {
                                version: Some(v),
                                ..Default::default()
                            };
                        }
                        entry.redacted |= redacted;
                        entry.ranges.push((key.1, end));
                        entry.ranges.sort_unstable();
                        let mut merged: Vec<(u64, u64)> = Vec::new();
                        for &(s, e) in &entry.ranges {
                            match merged.last_mut() {
                                Some(last) if s <= last.1 + 1 => last.1 = last.1.max(e),
                                _ => merged.push((s, e)),
                            }
                        }
                        entry.ranges = merged;
                        complete = total_lines.is_some_and(|tl| {
                            tl > 0 && entry.ranges[0].0 <= 1 && entry.ranges[0].1 >= tl
                        });
                        redacted = entry.redacted;
                        if !t.coverage.order.contains(&resolved.to_owned()) {
                            t.coverage.order.push(resolved.to_owned());
                        }
                    }
                    complete = complete && !redacted;
                }
                if complete {
                    t.baselines
                        .insert(resolved.to_owned(), v, FULL_WRITE_BASELINES_CAP);
                    t.blind_patches.remove(&resolved.to_owned());
                }
            }
            if !complete {
                t.baselines.remove(&resolved.to_owned());
            }
            if !stable || count >= 4 {
                t.dedup.remove(&key);
                t.generation_reads.remove(&key);
            }
            count
        })
    }

    /// `_invalidate_dedup_for_path` + `_update_read_timestamp`.
    pub fn update_read_timestamp(&self, resolved: &str, task: &str) {
        let m = mtime(resolved);
        self.with_existing(task, |t| {
            t.dedup.retain(|k| k.0 != resolved);
            t.not_found.remove(&("read", resolved.to_owned()));
            t.not_found.remove(&("search", resolved.to_owned()));
            if let Some(m) = m {
                t.read_timestamps
                    .insert(resolved.to_owned(), m, READ_TIMESTAMPS_CAP);
            }
        });
    }

    /// `_mark_full_write_baseline`.
    pub fn mark_full_write_baseline(
        &self,
        resolved: &str,
        task: &str,
        expected_sha256: Option<&str>,
    ) {
        let Some(v) = file_version(resolved) else {
            return;
        };
        if expected_sha256.is_some_and(|e| hex(&v.1) != e) {
            return;
        }
        self.with(task, |t| {
            t.baselines
                .insert(resolved.to_owned(), v, FULL_WRITE_BASELINES_CAP);
            t.blind_patches.remove(&resolved.to_owned());
        });
    }

    pub fn has_full_write_baseline(&self, resolved: &str, task: &str) -> bool {
        let b = self
            .with_existing(task, |t| t.baselines.get(&resolved.to_owned()).copied())
            .flatten();
        b.is_some() && file_version(resolved) == b
    }

    /// `_known_full_content_sha256`.
    pub fn known_full_content_sha256(
        &self,
        resolved: &[String],
        task: &str,
    ) -> HashMap<String, String> {
        let baselines: HashMap<String, Version> = self
            .with_existing(task, |t| t.baselines.map.clone())
            .unwrap_or_default();
        resolved
            .iter()
            .filter_map(|r| {
                let b = baselines.get(r)?;
                (file_version(r).as_ref() == Some(b)).then(|| (r.clone(), hex(&b.1)))
            })
            .collect()
    }

    /// `_carry_full_write_baselines`: `writes` = (resolved path, read sha, written sha).
    pub fn carry_full_write_baselines(
        &self,
        task: &str,
        known: &HashMap<String, String>,
        writes: &[(String, Option<String>, Option<String>)],
    ) {
        let mut known: HashMap<String, Option<String>> = known
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        let mut written: Vec<(String, Option<String>)> = Vec::new();
        for (path, read_sha, written_sha) in writes {
            let vouched = read_sha.as_deref() == Some("")
                || read_sha
                    .as_ref()
                    .is_some_and(|r| known.get(path).and_then(|k| k.as_ref()) == Some(r));
            known.insert(
                path.clone(),
                if vouched { written_sha.clone() } else { None },
            );
            match written.iter_mut().find(|(p, _)| p == path) {
                Some(slot) => slot.1 = written_sha.clone(),
                None => written.push((path.clone(), written_sha.clone())),
            }
        }
        for (resolved, written_sha) in written {
            let Some(ws) = written_sha else { continue };
            if known.get(&resolved).is_some_and(Option::is_some) {
                self.mark_full_write_baseline(&resolved, task, Some(&ws));
            } else {
                self.with(task, |t| {
                    t.blind_patches
                        .insert(resolved.clone(), ws, FULL_WRITE_BASELINES_CAP)
                });
            }
        }
    }

    /// `_is_own_blind_patch`.
    pub fn is_own_blind_patch(&self, resolved: &str, task: &str) -> bool {
        let Some(sha) = self
            .with_existing(task, |t| t.blind_patches.get(&resolved.to_owned()).cloned())
            .flatten()
        else {
            return false;
        };
        file_version(resolved).is_some_and(|v| hex(&v.1) == sha)
    }

    /// `_read_mtime_drifted`.
    pub fn read_mtime_drifted(&self, resolved: &str, task: &str) -> bool {
        let Some(read) = self
            .with_existing(task, |t| {
                t.read_timestamps.get(&resolved.to_owned()).copied()
            })
            .flatten()
        else {
            return false;
        };
        mtime(resolved).is_some_and(|m| m != read)
    }

    /// `_record_patch_failure`.
    pub fn record_patch_failure(&self, task: &str, resolved: &str) -> u32 {
        self.with(task, |t| {
            let n = t
                .patch_failures
                .get(&resolved.to_owned())
                .copied()
                .unwrap_or(0)
                + 1;
            t.patch_failures
                .insert(resolved.to_owned(), n, PATCH_FAILURE_PATHS_CAP);
            n
        })
    }

    /// `_reset_patch_failures`.
    pub fn reset_patch_failures(&self, task: &str, resolved: &[String]) {
        self.with_existing(task, |t| {
            for r in resolved {
                t.patch_failures.remove(r);
            }
        });
    }

    /// Whether this task has fully read `resolved` at its current version (skill guards).
    pub fn has_read(&self, resolved: &str, task: &str) -> bool {
        self.has_full_write_baseline(resolved, task)
    }
}

/// Sets of paths several tasks touched (`file_state` cross-agent registry, minimal).
#[derive(Default)]
pub struct PathLocks {
    locks: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

impl PathLocks {
    /// `file_state.lock_path`: serialize read→modify→write per resolved path.
    pub fn lock(&self, path: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut g = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() > 4096 {
            g.retain(|_, l| std::sync::Arc::strong_count(l) > 1);
        }
        g.entry(path.to_owned()).or_default().clone()
    }
}
