//! File lock and atomic write with upstream semantics (`MemoryStore._file_lock`,
//! `utils.files.atomic_write_text`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Exclusive `flock` on a separate `<file>.lock`, compatible with Python `fcntl.flock`.
/// Released on drop.
pub struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    /// Lock `<path>.lock`: created 0600 with `O_NOFOLLOW` (a symlinked lock is refused), and an
    /// existing loose lock file is tightened to 0600 before locking.
    pub fn acquire(path: &Path) -> io::Result<FileLock> {
        let lock_path = with_suffix(path, ".lock");
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(&lock_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.lock()?;
        Ok(FileLock(file))
    }
}

/// `path` with `suffix` appended to its file name (`MEMORY.md` → `MEMORY.md.lock`).
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Temp file + fsync + rename beside `path`. A new target gets the umask-filtered 0666 mode; an
/// existing one keeps the temp file's 0600 (upstream `atomic_write_text` without `preserve_mode`).
/// A symlinked target is written through to the file it points at.
pub fn atomic_write(path: &Path, content: &[u8], tmp_prefix: &str) -> io::Result<()> {
    let target = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path)?,
        _ => path.to_path_buf(),
    };
    let dir = target.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let exists = target.exists();
    let tmp = dir.join(format!(
        "{tmp_prefix}{}_{}_{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if exists { 0o600 } else { 0o666 });
    }
    let result = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// UTF-8 text of `path` with a leading BOM stripped (`utf-8-sig`); `Ok(None)` when missing,
/// `Err` when it exists but is unreadable or not valid UTF-8.
pub fn read_utf8_sig(path: &Path) -> io::Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec())
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // Port of upstream TestMemoryFileLockPermissions (tests/tools/test_memory_tool.py).
    #[test]
    fn new_and_loose_lock_files_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("MEMORY.md");
        drop(FileLock::acquire(&memory).unwrap());
        let lock = dir.path().join("MEMORY.md.lock");
        assert_eq!(
            fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o664)).unwrap();
        drop(FileLock::acquire(&memory).unwrap());
        assert_eq!(
            fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn lock_file_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, "do not touch").unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("MEMORY.md.lock")).unwrap();
        assert!(FileLock::acquire(&dir.path().join("MEMORY.md")).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "do not touch");
    }

    #[test]
    fn atomic_write_tightens_an_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("MEMORY.md");
        atomic_write(&p, b"a", ".mem_").unwrap();
        atomic_write(&p, b"b", ".mem_").unwrap();
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(&p).unwrap(), b"b");
    }
}
