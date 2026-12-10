//! Opening `state.db` like upstream `StoreHolder`: fresh-store DDL, version policy, journal/pragma policy,
//! the file generation stamp, and the write path (`BEGIN IMMEDIATE` with jittered, time-based patience).

use crate::{Error, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Schema version this crate writes (`_schema_ddl.py:124`).
pub const SCHEMA_VERSION: i64 = 35;
/// FTS storage layout stamped on a fresh store (`_schema_ddl.py:140`).
pub const FTS_STORAGE_VERSION: &str = "3";
/// Oldest bundled SQLite this crate accepts (the WAL-reset fix, `sqlite_support.py:801`).
pub const MIN_SQLITE: (i32, i32, i32) = (3, 51, 3);

const SCHEMA_SQL: &str = include_str!("schema.sql");
const WAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
const WRITER_BUSY: Duration = Duration::from_secs(1);
const READER_BUSY: Duration = Duration::from_secs(5);
const CHECKPOINT_EVERY_N_WRITES: u64 = 50;
const FTS_MERGE_EVERY_N_WRITES: u64 = 1000;
const GENERATION_KEY: &str = "db_file_generation";

/// Write patience classes (`_holder.py:256`).
#[derive(Clone, Copy, Debug)]
pub enum Patience {
    /// Ordinary writes: 20 s.
    Write,
    /// Transcript writes (a failure aborts the turn): 60 s.
    Transcript,
    /// Observation-only activity writes: 0.5 s.
    Activity,
}

impl Patience {
    fn duration(self) -> Duration {
        match self {
            Patience::Write => Duration::from_secs(20),
            Patience::Transcript => Duration::from_secs(60),
            Patience::Activity => Duration::from_millis(500),
        }
    }
}

/// `database.journal_mode`: anything but `delete` means WAL (`sqlite_support.py:330`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JournalMode {
    /// Write-ahead log (default).
    #[default]
    Wal,
    /// Rollback journal; never applied to a file already in WAL.
    Delete,
}

impl JournalMode {
    /// Parse the config value like upstream: only `delete` (any case) selects DELETE.
    pub fn from_config(raw: Option<&str>) -> Self {
        match raw {
            Some(v) if v.trim().eq_ignore_ascii_case("delete") => JournalMode::Delete,
            _ => JournalMode::Wal,
        }
    }
}

/// Optional `database.*` integer pragmas (`sqlite_support.py:767`), applied to every connection.
#[derive(Clone, Debug, Default)]
pub struct DbPragmas {
    /// `cache_size` (negative = KiB).
    pub cache_size: Option<i64>,
    /// `mmap_size` in bytes.
    pub mmap_size: Option<i64>,
    /// `temp_store` 0-3.
    pub temp_store: Option<i64>,
    /// `wal_autocheckpoint` pages.
    pub wal_autocheckpoint: Option<i64>,
    /// `journal_size_limit` bytes.
    pub journal_size_limit: Option<i64>,
    /// `synchronous` level 0-3 (see [`synchronous_level`]); macOS never goes below FULL.
    pub synchronous: Option<i64>,
}

/// Map `database.synchronous` (`OFF`/`NORMAL`/`FULL`/`EXTRA` or `0`-`3`) to its level; None when unrecognized.
pub fn synchronous_level(raw: &str) -> Option<i64> {
    let t = raw.trim();
    match t.to_ascii_uppercase().as_str() {
        "OFF" => Some(0),
        "NORMAL" => Some(1),
        "FULL" => Some(2),
        "EXTRA" => Some(3),
        _ => t.parse().ok().filter(|v| (0..=3).contains(v)),
    }
}

/// How to open a store.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// Read-only attach (`mode=ro`, no schema work); the file must exist.
    pub read_only: bool,
    /// Configured journal mode for writable opens.
    pub journal_mode: JournalMode,
    /// Optional `database.*` pragmas.
    pub pragmas: DbPragmas,
    /// The profile owning this store; stamped on sessions created without one (`_own_profile_name`).
    pub profile_name: Option<String>,
}

/// Why writes are refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnly {
    /// Opened with [`OpenOptions::read_only`].
    Requested,
    /// The on-disk schema version is not [`SCHEMA_VERSION`].
    Schema(i64),
}

/// An open `state.db`.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    conn: Mutex<Connection>,
    reader: Option<Mutex<Connection>>,
    read_only: Option<ReadOnly>,
    wal: bool,
    fts_enabled: bool,
    trigram_available: bool,
    fts_stale: AtomicBool,
    writes: AtomicU64,
    pub(crate) profile_name: Option<String>,
}

/// The SQLite version linked into this binary.
pub fn sqlite_version() -> (i32, i32, i32) {
    let n = rusqlite::version_number();
    (n / 1_000_000, n / 1000 % 1000, n % 1000)
}

impl Store {
    /// Open (creating when missing, unless read-only) the store at `path`.
    pub fn open(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if sqlite_version() < MIN_SQLITE {
            return Err(Error::Invalid(format!(
                "linked SQLite {:?} is older than the required {MIN_SQLITE:?}",
                sqlite_version()
            )));
        }
        if opts.read_only {
            return Self::open_read_only(path, &opts, ReadOnly::Requested);
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let fresh = std::fs::metadata(&path)
            .map(|m| m.len() == 0)
            .unwrap_or(true);
        secure_file(&path, true)?;
        let conn = Connection::open(&path)?;
        conn.busy_timeout(WRITER_BUSY)?;
        if !fresh {
            // Before any journal change: a store on another version is only read.
            let version = schema_version(&conn, &path)?;
            if version != SCHEMA_VERSION {
                drop(conn);
                tracing::warn!("{}", Error::SchemaReadOnly(version));
                eprintln!("{}", Error::SchemaReadOnly(version));
                return Self::open_read_only(path, &opts, ReadOnly::Schema(version));
            }
        }
        let wal = apply_journal_mode(&conn, opts.journal_mode)?;
        for side in ["-wal", "-shm"] {
            secure_file(&sidecar(&path, side), false)?;
        }
        apply_pragmas(&conn, &opts.pragmas);
        conn.execute_batch("PRAGMA foreign_keys=ON")?;
        if fresh {
            create_schema(&conn)?;
        } else {
            retire_cjk_triggers(&conn)?;
            if conn
                .query_row(
                    "SELECT 1 FROM messages WHERE active IS NULL LIMIT 1",
                    [],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                conn.execute("UPDATE messages SET active = 1 WHERE active IS NULL", [])?;
            }
        }
        ensure_generation(&conn)?;
        let fts_stale = meta_exists(&conn, "fts_stale")?;
        let (fts_enabled, trigram_available) = fts_probe(&conn);
        let reader = if wal {
            let r = Connection::open_with_flags(&path, ro_flags())?;
            r.busy_timeout(READER_BUSY)?;
            apply_pragmas(&r, &opts.pragmas);
            Some(Mutex::new(r))
        } else {
            None
        };
        Ok(Store {
            path,
            conn: Mutex::new(conn),
            reader,
            read_only: None,
            wal,
            fts_enabled,
            trigram_available,
            fts_stale: AtomicBool::new(fts_stale),
            writes: AtomicU64::new(0),
            profile_name: opts.profile_name,
        })
    }

    fn open_read_only(path: PathBuf, opts: &OpenOptions, why: ReadOnly) -> Result<Self> {
        if !path.exists() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("state: {} does not exist", path.display()),
            )));
        }
        let conn = Connection::open_with_flags(&path, ro_flags())?;
        conn.busy_timeout(READER_BUSY)?;
        apply_pragmas(&conn, &opts.pragmas);
        let version = schema_version(&conn, &path)?;
        let why = match why {
            ReadOnly::Requested if version != SCHEMA_VERSION => ReadOnly::Schema(version),
            other => other,
        };
        let fts_stale = meta_exists(&conn, "fts_stale")?;
        let (fts_enabled, trigram_available) = fts_probe(&conn);
        let wal = on_disk_mode(&conn).as_deref() == Some("wal");
        Ok(Store {
            path,
            conn: Mutex::new(conn),
            reader: None,
            read_only: Some(why),
            wal,
            fts_enabled,
            trigram_available,
            fts_stale: AtomicBool::new(fts_stale),
            writes: AtomicU64::new(0),
            profile_name: opts.profile_name.clone(),
        })
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Why writes are refused, or None when writable.
    pub fn read_only(&self) -> Option<ReadOnly> {
        self.read_only
    }

    /// Whether the file runs in WAL mode.
    pub fn wal_active(&self) -> bool {
        self.wal
    }

    pub(crate) fn fts_enabled(&self) -> bool {
        self.fts_enabled
    }

    pub(crate) fn trigram_available(&self) -> bool {
        self.trigram_available
    }

    pub(crate) fn fts_stale(&self) -> bool {
        self.fts_stale.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_fts_stale(&self) {
        self.fts_stale.store(true, Ordering::Relaxed);
    }

    fn lock(m: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Run `f` on a read connection (the WAL reader when present, else the main connection).
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let guard = Self::lock(self.reader.as_ref().unwrap_or(&self.conn));
        f(&guard)
    }

    /// Run `f` inside one `BEGIN IMMEDIATE` transaction with ordinary write patience.
    pub fn write<T>(&self, f: impl FnMut(&Connection) -> Result<T>) -> Result<T> {
        self.write_with(Patience::Write, f)
    }

    /// Run `f` inside one `BEGIN IMMEDIATE` transaction, retrying lock contention until `patience` runs out.
    /// `f` may run more than once; it must not keep state across attempts.
    pub fn write_with<T>(
        &self,
        patience: Patience,
        mut f: impl FnMut(&Connection) -> Result<T>,
    ) -> Result<T> {
        match self.read_only {
            Some(ReadOnly::Schema(v)) => return Err(Error::SchemaReadOnly(v)),
            Some(ReadOnly::Requested) => return Err(Error::ReadOnly),
            None => {}
        }
        let started = Instant::now();
        let deadline = started + patience.duration();
        loop {
            let attempt = {
                let mut conn = Self::lock(&self.conn);
                let res = (|| -> Result<T> {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let out = f(&tx)?;
                    tx.commit()?;
                    Ok(out)
                })();
                if res.is_ok() {
                    self.after_write(&conn);
                }
                res
            };
            match attempt {
                Err(e) if e.is_lock() && Instant::now() < deadline => {
                    let slow = started.elapsed() >= Duration::from_secs(2);
                    let (lo, hi): (u64, u64) = if slow { (250, 1000) } else { (20, 150) };
                    let ms = lo + (uuid::Uuid::new_v4().as_u128() % u128::from(hi - lo + 1)) as u64;
                    std::thread::sleep(Duration::from_millis(ms).min(deadline - Instant::now()));
                }
                other => return other,
            }
        }
    }

    fn after_write(&self, conn: &Connection) {
        let n = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        if self.wal && n.is_multiple_of(CHECKPOINT_EVERY_N_WRITES) {
            let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
        }
        if self.fts_enabled && !self.fts_stale() && n.is_multiple_of(FTS_MERGE_EVERY_N_WRITES) {
            // ponytail: one bounded merge per index per 1000 writes (upstream: up to 4 while progressing).
            for t in ["messages_fts", "messages_fts_trigram"] {
                let _ = conn.execute(
                    &format!("INSERT INTO {t}({t}, rank) VALUES('merge', 500)"),
                    [],
                );
            }
        }
    }

    /// `state_meta` value for `key`.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.read(|c| {
            Ok(
                c.query_row("SELECT value FROM state_meta WHERE key = ?", [key], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
    }

    /// Upsert a `state_meta` row.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.write(|c| {
            c.execute(
                "INSERT INTO state_meta (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [key, value],
            )?;
            Ok(())
        })
    }
}

fn ro_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Create (when `create`) and tighten a store file to 0600 (`_secure_state_db_files`).
fn secure_file(path: &Path, create: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if create && !path.exists() {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)?;
        }
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, create);
    Ok(())
}

fn on_disk_mode(conn: &Connection) -> Option<String> {
    conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
        .ok()
        .map(|m| m.trim().to_ascii_lowercase())
}

/// `apply_wal_with_fallback` for a non-vulnerable SQLite: never live-downgrade WAL; returns whether WAL is active.
fn apply_journal_mode(conn: &Connection, configured: JournalMode) -> Result<bool> {
    let current = on_disk_mode(conn);
    let set = |mode: &str| -> rusqlite::Result<String> {
        conn.query_row(&format!("PRAGMA journal_mode={mode}"), [], |r| {
            r.get::<_, String>(0)
        })
        .map(|m| m.to_ascii_lowercase())
    };
    let wal = match (current.as_deref(), configured) {
        (Some("wal"), configured) => {
            if configured == JournalMode::Delete {
                tracing::warn!(
                    "state.db: database.journal_mode=delete not applied: the file is already in WAL mode"
                );
            }
            true
        }
        // Probe blocked by a concurrent opener: never touch the mode; a configured DELETE fails loudly.
        (None, JournalMode::Wal) => return Ok(false),
        (None, JournalMode::Delete) => {
            return Err(Error::Invalid(
                "could not verify journal mode before applying configured journal_mode=delete (database is \
                 locked — possible concurrent openers); refusing to downgrade a database this process does not \
                 exclusively own"
                    .into(),
            ));
        }
        (Some(_), JournalMode::Delete) => {
            set("DELETE")?;
            false
        }
        (Some(_), JournalMode::Wal) => match set("WAL") {
            Ok(m) if m == "wal" => true,
            Ok(_) => {
                tracing::error!(
                    "state.db: WAL not supported on this filesystem; using journal_mode=DELETE"
                );
                set("DELETE")?;
                false
            }
            Err(e) => {
                let msg = e.to_string().to_ascii_lowercase();
                if ["locking protocol", "not authorized", "disk i/o error"]
                    .iter()
                    .any(|m| msg.contains(m))
                {
                    tracing::error!("state.db: WAL failed ({e}); using journal_mode=DELETE");
                    set("DELETE")?;
                    false
                } else {
                    return Err(e.into());
                }
            }
        },
    };
    if wal {
        let _ = conn.execute_batch(&format!("PRAGMA journal_size_limit={WAL_SIZE_LIMIT_BYTES}"));
        if cfg!(target_os = "macos") {
            let _ = conn.execute_batch("PRAGMA checkpoint_fullfsync=1; PRAGMA synchronous=FULL");
        }
    }
    Ok(wal)
}

fn apply_pragmas(conn: &Connection, p: &DbPragmas) {
    for (name, v) in [
        ("cache_size", p.cache_size),
        ("mmap_size", p.mmap_size),
        ("temp_store", p.temp_store),
        ("wal_autocheckpoint", p.wal_autocheckpoint),
        ("journal_size_limit", p.journal_size_limit),
    ] {
        if let Some(v) = v {
            let _ = conn.execute_batch(&format!("PRAGMA {name}={v}"));
        }
    }
    if let Some(level) = p.synchronous {
        if cfg!(target_os = "macos") && level < 2 {
            tracing::warn!(
                "state.db: refusing database.synchronous={level} on macOS; keeping FULL"
            );
        } else {
            let _ = conn.execute_batch(&format!("PRAGMA synchronous={level}"));
        }
    }
}

fn schema_version(conn: &Connection, path: &Path) -> Result<i64> {
    conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |r| {
        r.get(0)
    })
    .map_err(|e| {
        Error::Invalid(format!(
            "state: {} is not a Hermes state store: {e}",
            path.display()
        ))
    })
}

/// Fresh store: the exact upstream v35 objects plus the provenance rows (`_schema.py:1147-1165`).
fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> Result<()> {
        for stmt in SCHEMA_SQL.split("\n-- ;;\n") {
            if stmt.trim().is_empty() {
                continue;
            }
            conn.execute_batch(stmt)?;
        }
        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?)",
            [SCHEMA_VERSION],
        )?;
        let created = iso_utc_now();
        let instance = uuid::Uuid::new_v4().to_string();
        for (k, v) in [
            ("store_instance_id", instance.as_str()),
            ("store_created_at_utc", created.as_str()),
            ("message_uid_backfill", "1"),
            ("legacy_refusal_repair", "1"),
            ("fts_storage_version", FTS_STORAGE_VERSION),
        ] {
            conn.execute(
                "INSERT OR IGNORE INTO state_meta (key, value) VALUES (?, ?)",
                [k, v],
            )?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => Ok(conn.execute_batch("COMMIT")?),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// `datetime.now(UTC).isoformat()`.
fn iso_utc_now() -> String {
    let t = chrono::Utc::now();
    let fmt = if t.timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S+00:00"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f+00:00"
    };
    t.format(fmt).to_string()
}

/// Mint the once-per-file generation stamp and `application_id` (`_holder.py:1113`).
fn ensure_generation(conn: &Connection) -> Result<()> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM state_meta WHERE key = ?",
            [GENERATION_KEY],
            |r| r.get(0),
        )
        .optional()?
        .filter(|v: &String| !v.is_empty());
    let token = match existing {
        Some(t) => t,
        None => {
            let token = uuid::Uuid::new_v4().simple().to_string();
            conn.execute(
                "INSERT OR IGNORE INTO state_meta (key, value) VALUES (?, ?)",
                [GENERATION_KEY, &token],
            )?;
            conn.query_row(
                "SELECT value FROM state_meta WHERE key = ?",
                [GENERATION_KEY],
                |r| r.get(0),
            )?
        }
    };
    let current: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if current == 0 {
        let id = i64::from_str_radix(token.get(..8).unwrap_or("0"), 16).unwrap_or(0) & 0x7FFF_FFFF;
        conn.execute_batch(&format!(
            "PRAGMA application_id={}",
            if id == 0 { 1 } else { id }
        ))?;
    }
    let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
    Ok(())
}

/// Drop the retired CJK index's triggers: their tokenizer is not loadable, so every insert would fail.
// ponytail: triggers + source view only; the vtable row stays until upstream's writable open removes it.
fn retire_cjk_triggers(conn: &Connection) -> Result<()> {
    let present: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'messages_fts_cjk%' AND type IN ('trigger', 'view')",
        [],
        |r| r.get(0),
    )?;
    if present > 0 {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS messages_fts_cjk_insert; DROP TRIGGER IF EXISTS messages_fts_cjk_delete;
             DROP TRIGGER IF EXISTS messages_fts_cjk_update; DROP VIEW IF EXISTS messages_fts_cjk_src;",
        )?;
        tracing::warn!(
            "Removed the retired messages_fts_cjk index; CJK search now uses the trigram index."
        );
    }
    Ok(())
}

fn meta_exists(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM state_meta WHERE key = ? LIMIT 1",
            [key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// `_fts_table_probe` for both indexes: the table exists and answers a MATCH-free read.
fn fts_probe(conn: &Connection) -> (bool, bool) {
    let ok = |t: &str| {
        conn.query_row(&format!("SELECT 1 FROM {t} LIMIT 0"), [], |_| Ok(()))
            .optional()
            .is_ok()
    };
    let base = ok("messages_fts");
    (base, base && ok("messages_fts_trigram"))
}
