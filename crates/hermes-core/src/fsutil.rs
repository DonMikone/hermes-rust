//! Atomic writes, cross-process `flock` locks and the Hermes permission policy.
//!
//! Mirrors `utils/files.py` (`_atomic_write`, `atomic_replace`), `hermes_cli/auth.py::_file_lock`
//! and the `hermes_constants` / `hermes_cli.config` permission helpers (`apply_secure_dir_policy`,
//! `_secure_file`, `drop_other_access`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How [`atomic_write`] sets the final permission bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Keep an existing file's bits; a new file gets the process-umask default.
    Preserve,
    /// Keep an existing file's bits; a new file gets these bits.
    PreserveOr(u32),
    /// Always these bits (secret files: `0o600`).
    Force(u32),
    /// A new file gets the process-umask default; an existing one ends up with these bits
    /// (upstream `atomic_write_text`: the `mkstemp` 0600 survives an overwrite).
    OverwriteAs(u32),
}

/// The file a rename onto `path` really replaces: a symlink's target, else `path` itself.
pub fn publish_path(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

/// Existing permission bits of `path` (Unix), if any.
pub fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Set permission bits (no-op off Unix).
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Create a unique temp file beside `target` (`.<prefix>XXXX.tmp`) with `create_mode` bits
/// (masked by umask), so a secret is never readable by others before its final chmod.
#[cfg_attr(not(unix), allow(unused_variables))]
fn temp_beside(dir: &Path, prefix: &str, create_mode: u32) -> io::Result<(File, PathBuf)> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    for n in 0..1000u32 {
        let tmp = dir.join(format!("{prefix}{pid:x}{nanos:x}{n}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(create_mode);
        }
        match opts.open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free temp name",
    ))
}

/// First `PATH` entry holding `name` (also `<name>.exe` on Windows), like `shutil.which`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|d| {
        let p = d.join(name);
        if p.is_file() {
            return Some(p);
        }
        let exe = d.join(format!("{name}.exe"));
        (cfg!(windows) && exe.is_file()).then_some(exe)
    })
}

/// Write `data` to `path` via temp file + fsync + rename, so readers never see a torn file; the parent
/// directory must exist (never resurrects a deleted profile home, `utils/files.py:434-440`).
/// A symlinked `path` keeps its link: the real file is replaced. The temp file is removed on failure.
pub fn atomic_write(path: &Path, data: &[u8], mode: Mode) -> io::Result<()> {
    let real = publish_path(path);
    let dir = real
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stem = real.file_stem().and_then(|s| s.to_str()).unwrap_or("tmp");
    let existing = file_mode(&real);
    let bits = match mode {
        Mode::Force(m) => Some(m),
        Mode::Preserve => existing,
        Mode::PreserveOr(m) => existing.or(Some(m)),
        Mode::OverwriteAs(m) => existing.map(|_| m),
    };
    // Like `mkstemp`: owner-only from creation; widened to `bits` only after the data is written.
    let create_mode = bits.map_or(0o666, |b| b & 0o600);
    let (mut f, tmp) = temp_beside(dir, &format!(".{stem}_"), create_mode)?;
    let result = (|| {
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        if let Some(bits) = bits {
            set_mode(&tmp, bits)?;
        }
        fs::rename(&tmp, &real)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// An exclusive advisory lock (`flock` on Unix; on Windows `LockFileEx` on the single byte
/// upstream's `msvcrt.locking(fd, LK_NBLCK, 1)` takes), released by an explicit unlock on drop:
/// closing the descriptor alone keeps a `flock` alive while a process spawned concurrently from
/// another thread still holds a duplicate between fork and exec, so the next taker would
/// spuriously find it busy.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    /// Windows: the locked byte (Windows locks are mandatory, so a lock file that carries a record
    /// locks past it). Unused by `flock`, which covers the whole file.
    #[cfg_attr(not(windows), allow(dead_code))]
    offset: u64,
}

impl FileLock {
    /// One non-blocking attempt on `file`; `Ok(None)` while another holder has it.
    pub fn try_lock(file: File) -> io::Result<Option<FileLock>> {
        Self::poll(file, Duration::ZERO, Duration::ZERO)
    }

    /// [`FileLock::try_lock`] taking byte `offset` on Windows (upstream's `_WINDOWS_LOCK_OFFSET`
    /// for lock files whose record other processes read).
    pub fn try_lock_at(file: File, offset: u64) -> io::Result<Option<FileLock>> {
        Self::poll_at(file, offset, Duration::ZERO, Duration::ZERO)
    }

    /// Retry the lock on `file` every `every` until `timeout`; `Ok(None)` once it passes.
    pub fn poll(file: File, timeout: Duration, every: Duration) -> io::Result<Option<FileLock>> {
        Self::poll_at(file, 0, timeout, every)
    }

    fn poll_at(
        file: File,
        offset: u64,
        timeout: Duration,
        every: Duration,
    ) -> io::Result<Option<FileLock>> {
        let deadline = Instant::now() + timeout;
        loop {
            if try_lock_byte(&file, offset)? {
                return Ok(Some(FileLock { file, offset }));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(every);
        }
    }

    /// The locked file (for a lock file that also carries a record).
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        let _ = self.file.unlock();
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let mut ov = overlapped_at(self.offset);
            // SAFETY: a valid open handle and a live OVERLAPPED naming the range locked in `poll_at`.
            unsafe {
                windows_sys::Win32::Storage::FileSystem::UnlockFileEx(
                    self.file.as_raw_handle(),
                    0,
                    1,
                    0,
                    &mut ov,
                );
            }
        }
    }
}

/// One non-blocking exclusive attempt; `Ok(false)` while another holder has it.
#[cfg(not(windows))]
fn try_lock_byte(file: &File, _offset: u64) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(windows)]
fn overlapped_at(offset: u64) -> windows_sys::Win32::System::IO::OVERLAPPED {
    // SAFETY: OVERLAPPED is plain data; all-zero is its documented initial state.
    let mut ov: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    ov
}

#[cfg(windows)]
fn try_lock_byte(file: &File, offset: u64) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    let mut ov = overlapped_at(offset);
    // SAFETY: a valid open handle and a live OVERLAPPED for this synchronous call.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(c) if c == ERROR_LOCK_VIOLATION as i32 || c == ERROR_IO_PENDING as i32 => Ok(false),
        _ => Err(e),
    }
}

/// Take an exclusive lock on `lock_path` (created if missing), polling every 50 ms until
/// `timeout` (at least 1 s, like upstream). Times out with `TimedOut` and `timeout_message`.
pub fn lock_exclusive(
    lock_path: &Path,
    timeout: Duration,
    timeout_message: &str,
) -> io::Result<FileLock> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(lock_path)?;
    FileLock::poll(
        file,
        timeout.max(Duration::from_secs(1)),
        Duration::from_millis(50),
    )?
    .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, timeout_message.to_owned()))
}

/// Package manager owning the install (`hermes_constants.get_managed_system`): env
/// `HERMES_MANAGED`, else `<home>/.managed`. `true/1/yes`/empty → `nixos`; `brew`, `homebrew`
/// and `false/0/no/off` → not managed.
pub fn managed_system(home: &Path) -> Option<String> {
    let mut marker = std::env::var("HERMES_MANAGED")
        .ok()
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty());
    if marker.is_none() {
        let path = home.join(".managed");
        if path.exists() {
            marker = Some(
                fs::read(&path)
                    .map(|b| String::from_utf8_lossy(&b).trim().to_lowercase())
                    .unwrap_or_default(),
            );
        }
    }
    let marker = marker?;
    match marker.as_str() {
        "brew" | "homebrew" | "false" | "0" | "no" | "off" => None,
        "" | "true" | "1" | "yes" => Some("nixos".into()),
        _ => Some(marker),
    }
}

/// `Cannot <action>: this Hermes installation is managed by <system>. ...` (`format_managed_message`).
pub fn managed_message(home: &Path, action: &str) -> String {
    let system = managed_system(home).unwrap_or_else(|| "a package manager".into());
    format!(
        "Cannot {action}: this Hermes installation is managed by {system}.\nUse your package manager to upgrade or reinstall Hermes."
    )
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// Container detection (`hermes_platform.host.runtime._detect_container`).
pub fn in_container() -> bool {
    if env_set("KUBERNETES_SERVICE_HOST")
        || Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
    {
        return true;
    }
    let read = |p: &str| fs::read_to_string(p).unwrap_or_default();
    let cgroup = read("/proc/1/cgroup");
    if [
        "docker",
        "podman",
        "/lxc/",
        "kubepods",
        "containerd",
        "crio",
    ]
    .iter()
    .any(|m| cgroup.contains(m))
    {
        return true;
    }
    read("/proc/self/mountinfo")
        .lines()
        .filter(|l| l.split_whitespace().nth(4) == Some("/"))
        .any(|l| {
            ["kubepods", "containerd", "crio"]
                .iter()
                .any(|m| l.contains(m))
        })
}

/// `HERMES_CONTAINER` / `HERMES_SKIP_CHMOD` or a detected container (`_container_or_chmod_skipped`).
pub fn container_or_chmod_skipped() -> bool {
    env_set("HERMES_CONTAINER") || env_set("HERMES_SKIP_CHMOD") || in_container()
}

fn env_id(name: &str) -> Option<u32> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn chown_to_hermes_uid(path: &Path) {
    #[cfg(unix)]
    {
        let (uid, gid) = (env_id("HERMES_UID"), env_id("HERMES_GID"));
        if uid.is_some() || gid.is_some() {
            let _ = std::os::unix::fs::chown(path, uid, gid);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Owner-only `0700` directory policy (`apply_secure_dir_policy`): skipped when managed; in a
/// container only an explicit `HERMES_HOME_MODE` applies; `HERMES_UID/GID` chown.
pub fn secure_dir(path: &Path, home: &Path) {
    if managed_system(home).is_some() {
        return;
    }
    let explicit = std::env::var("HERMES_HOME_MODE").unwrap_or_default();
    let explicit = explicit.trim();
    let no_owner = env_id("HERMES_UID").is_none() && env_id("HERMES_GID").is_none();
    if explicit.is_empty() && no_owner && file_mode(path) == Some(0o700) {
        return;
    }
    if container_or_chmod_skipped() && explicit.is_empty() {
        chown_to_hermes_uid(path);
        return;
    }
    let mode =
        u32::from_str_radix(if explicit.is_empty() { "700" } else { explicit }, 8).unwrap_or(0o700);
    let _ = set_mode(path, mode);
    chown_to_hermes_uid(path);
}

/// chmod a file `0600` unless managed or in a container (`hermes_cli.config._secure_file`).
pub fn secure_file(path: &Path, home: &Path) {
    if managed_system(home).is_some() || container_or_chmod_skipped() {
        return;
    }
    if path.exists() {
        let _ = set_mode(path, 0o600);
    }
}

/// Strip the world bits of a just-written config file (`config_backend.drop_other_access`).
pub fn drop_other_access(path: &Path, home: &Path) {
    if managed_system(home).is_some() || container_or_chmod_skipped() {
        return;
    }
    if let Some(mode) = file_mode(path)
        && mode & 0o007 != 0
    {
        let _ = set_mode(path, mode & !0o007);
    }
}

/// Read a text file as `utf-8-sig` (a leading BOM is dropped).
pub fn read_utf8_sig(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn atomic_write_temp_file_is_owner_only_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let (_f, tmp) = temp_beside(dir.path(), ".x_", 0o600).unwrap();
        assert_eq!(file_mode(&tmp), Some(0o600));
        let target = dir.path().join(".env");
        atomic_write(&target, b"K=v", Mode::Force(0o644)).unwrap();
        assert_eq!(file_mode(&target), Some(0o644));
    }

    #[test]
    fn atomic_write_replaces_symlink_target_and_keeps_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.yaml");
        fs::write(&real, "old").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("link.yaml");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            atomic_write(&link, b"new", Mode::Preserve).unwrap();
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        }
        // no temp leftovers
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(names.iter().all(|n| !n.to_string_lossy().ends_with(".tmp")));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_mode_policy() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        atomic_write(&p, b"x", Mode::PreserveOr(0o600)).unwrap();
        assert_eq!(file_mode(&p), Some(0o600));
        set_mode(&p, 0o640).unwrap();
        atomic_write(&p, b"y", Mode::Preserve).unwrap();
        assert_eq!(file_mode(&p), Some(0o640));
        atomic_write(&p, b"z", Mode::Force(0o600)).unwrap();
        assert_eq!(file_mode(&p), Some(0o600));
        set_mode(&p, 0o644).unwrap();
        atomic_write(&p, b"w", Mode::OverwriteAs(0o600)).unwrap();
        assert_eq!(file_mode(&p), Some(0o600));
        assert_eq!(fs::read(&p).unwrap(), b"w");
    }

    #[test]
    fn lock_times_out_while_held() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".env.lock");
        let _held = lock_exclusive(&p, Duration::from_secs(1), "busy").unwrap();
        // flock locks are per open file description: a second open in this process contends too.
        let err = lock_exclusive(&p, Duration::from_millis(10), "Timed out waiting").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "Timed out waiting");
    }
}
