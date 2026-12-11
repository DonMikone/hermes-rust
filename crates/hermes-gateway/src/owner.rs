//! Owner election and the Python-owner refusal.
//!
//! Rust-internally the upstream owner model applies (first process takes `gateway.lock` and
//! publishes `gateway.pid`; others attach as clients). A live *Python* owner of the same profile
//! makes every `hermes-rs` command that needs agent/state/cron/gateway/api/dashboard refuse to
//! start with exit code 3.

use crate::status;
use serde_json::Value;
use std::fmt;
use std::io;
use std::path::Path;

/// A refusal carrying the process exit code and the exact stderr line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitError {
    pub code: i32,
    pub message: String,
}

impl fmt::Display for ExitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExitError {}

/// Exit code for a profile owned by a Python gateway.
pub const PYTHON_OWNER_EXIT_CODE: i32 = 3;

fn is_rust_launcher(argv0: &str) -> bool {
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    // Our own binary (whatever it is named, e.g. a test harness) is the Rust implementation too.
    let own = std::env::args()
        .next()
        .map(|a| a.rsplit(['/', '\\']).next().unwrap_or(&a).to_string());
    base == "hermes-rs" || base == "hermes-rs.exe" || own.as_deref() == Some(base)
}

/// Refuse when `<home>/gateway.pid` names a live `hermes-gateway` whose `argv[0]` is not
/// `hermes-rs` (a Python gateway owns this profile).
pub fn check_python_owner(home: &Path) -> Result<(), ExitError> {
    let Some(record) = status::read_pid_record(home) else {
        return Ok(());
    };
    if record.get("kind").and_then(Value::as_str) != Some(status::GATEWAY_KIND) {
        return Ok(());
    }
    let argv0 = record
        .get("argv")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .unwrap_or("");
    if is_rust_launcher(argv0) {
        return Ok(());
    }
    let live = if status::record_pidns_is_ours(&record) {
        status::live_pid_from_record(&record)
    } else {
        // A PID from another namespace cannot be probed here; its home's runtime flock decides.
        status::pid_from_record(&record, "pid").filter(|_| status::is_runtime_lock_active(home))
    };
    match live {
        Some(pid) => Err(ExitError {
            code: PYTHON_OWNER_EXIT_CODE,
            message: format!(
                "hermes-rs: a Python Hermes gateway (pid {pid}) owns this profile ({}). Stop it first (hermes gateway stop) or use another profile (-p).",
                home.display()
            ),
        }),
        None => Ok(()),
    }
}

/// The won ownership of a profile: the held `gateway.lock` and the published `gateway.pid`.
/// Dropping it removes the PID file (when it is still ours) and releases the lock.
#[derive(Debug)]
pub struct OwnerGuard {
    lock: Option<status::RuntimeLock>,
    home: std::path::PathBuf,
}

impl OwnerGuard {
    /// Canonical home this process owns.
    pub fn home(&self) -> &Path {
        &self.home
    }
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        status::remove_pid_file(&self.home);
        self.lock.take();
    }
}

/// Outcome of [`elect_owner`].
#[derive(Debug)]
pub enum Election {
    /// This process owns the profile.
    Owner(OwnerGuard),
    /// Another process owns it (its PID when known).
    Taken(Option<i64>),
}

/// Upstream startup claim order: Python-owner refusal, reserve `gateway.lock` (flock), drop a
/// stale `gateway.pid`, then publish ours with `O_EXCL`.
pub fn elect_owner(home: &Path) -> io::Result<Result<Election, ExitError>> {
    if let Err(e) = check_python_owner(home) {
        return Ok(Err(e));
    }
    let Some(lock) = status::acquire_runtime_lock(home)? else {
        return Ok(Ok(Election::Taken(
            status::read_lock_record(home).and_then(|r| status::live_pid_from_record(&r)),
        )));
    };
    let canon = lock.home().to_path_buf();
    // Holding the lock: any existing gateway.pid is stale (its writer lost the flock).
    let _ = std::fs::remove_file(status::pid_path(&canon));
    match status::write_pid_file(&canon) {
        Ok(()) => Ok(Ok(Election::Owner(OwnerGuard {
            lock: Some(lock),
            home: canon,
        }))),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let pid =
                status::read_pid_record(&canon).and_then(|r| status::live_pid_from_record(&r));
            Ok(Ok(Election::Taken(pid)))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_record(home: &Path, pid: u32, argv0: &str) {
        let rec = json!({"pid": pid, "kind": "hermes-gateway", "argv": [argv0, "gateway", "run"],
            "start_time": status::process_start_time(pid as i64), "hermes_home": home, "pidns": null});
        std::fs::write(status::pid_path(home), rec.to_string()).unwrap();
    }

    #[test]
    fn python_owner_refusal_text_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        write_record(tmp.path(), child.id(), "/usr/local/bin/hermes");
        let err = check_python_owner(tmp.path()).unwrap_err();
        assert_eq!(err.code, 3);
        assert_eq!(
            err.message,
            format!(
                "hermes-rs: a Python Hermes gateway (pid {}) owns this profile ({}). Stop it first (hermes gateway stop) or use another profile (-p).",
                child.id(),
                tmp.path().display()
            )
        );
        // Our own launcher is never refused.
        write_record(tmp.path(), child.id(), "/opt/bin/hermes-rs");
        assert!(check_python_owner(tmp.path()).is_ok());
        // A dead Python owner does not block.
        write_record(tmp.path(), child.id(), "python3");
        let _ = child.kill();
        let _ = child.wait();
        assert!(check_python_owner(tmp.path()).is_ok());
        // Another kind is not an owner.
        std::fs::write(
            status::pid_path(tmp.path()),
            r#"{"pid": 1, "kind": "other", "argv": ["x"]}"#,
        )
        .unwrap();
        assert!(check_python_owner(tmp.path()).is_ok());
    }

    #[test]
    fn election_publishes_pid_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let Election::Owner(guard) = elect_owner(tmp.path()).unwrap().unwrap() else {
            panic!("owner")
        };
        let rec = status::read_pid_record(tmp.path()).unwrap();
        assert_eq!(
            status::pid_from_record(&rec, "pid"),
            Some(std::process::id() as i64)
        );
        assert!(matches!(
            elect_owner(tmp.path()).unwrap().unwrap(),
            Election::Taken(_)
        ));
        drop(guard);
        assert!(!status::pid_path(tmp.path()).exists());
        assert!(matches!(
            elect_owner(tmp.path()).unwrap().unwrap(),
            Election::Owner(_)
        ));
    }

    /// Child half of `owner_election_race_between_processes` (runs only when spawned).
    #[test]
    fn election_child() {
        let Ok(home) = std::env::var("HERMES_GW_ELECTION_HOME") else {
            return;
        };
        let go = std::path::PathBuf::from(&home).join("go");
        while !go.exists() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        match elect_owner(Path::new(&home)).unwrap().unwrap() {
            Election::Owner(_g) => {
                println!("ELECTION=OWNER");
                std::thread::sleep(std::time::Duration::from_millis(800));
            }
            Election::Taken(_) => println!("ELECTION=TAKEN"),
        }
    }

    #[test]
    fn owner_election_race_between_processes() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..4)
            .map(|_| {
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "owner::tests::election_child",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("HERMES_GW_ELECTION_HOME", tmp.path())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::fs::write(tmp.path().join("go"), "").unwrap();
        let outs: Vec<String> = children
            .into_iter()
            .map(|c| String::from_utf8_lossy(&c.wait_with_output().unwrap().stdout).into_owned())
            .collect();
        let owners = outs.iter().filter(|o| o.contains("ELECTION=OWNER")).count();
        let taken = outs.iter().filter(|o| o.contains("ELECTION=TAKEN")).count();
        assert_eq!((owners, taken), (1, 3), "{outs:?}");
    }
}
