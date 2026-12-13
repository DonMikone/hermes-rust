//! The single hook subprocess site (`_spawn`): argv from `split_command_line(expanduser(cmd))`,
//! stdin JSON, own process group, whole-tree kill on timeout or cancellation.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::evaluate::SpawnResult;
use super::spec::ShellHookSpec;
use super::split::split_command_line;

/// `os.path.expanduser` for a leading `~` / `~/`.
pub(crate) fn expanduser(s: &str) -> String {
    let home = || std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE"));
    if s == "~" {
        return home().unwrap_or_else(|_| s.into());
    }
    match (
        s.strip_prefix("~/")
            .or_else(|| s.strip_prefix("~\\").filter(|_| cfg!(windows))),
        home(),
    ) {
        (Some(rest), Ok(h)) => Path::new(&h).join(rest).to_string_lossy().into_owned(),
        _ => s.to_owned(),
    }
}

/// Windows has no shebangs: `.sh`/`.bash` run via bash, `.py` via python.
#[cfg(windows)]
fn windows_script_argv(argv: Vec<String>) -> Vec<String> {
    let ext = Path::new(&argv[0])
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let interp = match ext.as_str() {
        "sh" | "bash" => "bash",
        "py" => "python",
        _ => return argv,
    };
    if !Path::new(&argv[0]).is_file() {
        return argv;
    }
    // ponytail: interpreter resolved via PATH; upstream finds Git-for-Windows bash and sys.executable.
    std::iter::once(interp.to_owned()).chain(argv).collect()
}

/// Kills the hook's whole process tree when dropped before the hook was reaped (timeout, or the
/// awaiting turn was interrupted).
struct TreeGuard(Option<u32>);

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_tree(pid);
        }
    }
}

fn kill_tree(pid: u32) {
    #[cfg(unix)]
    // SAFETY: plain syscall; the hook leads its own process group (pgid == pid).
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Run `spec.command` with `stdin_json`; `home` is exported as `HERMES_HOME` (the routed profile).
pub async fn spawn(
    spec: &ShellHookSpec,
    stdin_json: &str,
    home: &Path,
    scrub_secrets: bool,
) -> SpawnResult {
    let mut result = SpawnResult::default();
    let failed = |mut r: SpawnResult, e: String| {
        r.error = Some(e);
        r
    };
    let argv = match split_command_line(&expanduser(&spec.command)) {
        Ok(a) => a,
        Err(e) => {
            return failed(
                result,
                format!("command '{}' cannot be parsed: {e}", spec.command),
            );
        }
    };
    if argv.is_empty() {
        return failed(result, "empty command".into());
    }
    #[cfg(windows)]
    let argv = windows_script_argv(argv);
    let t0 = Instant::now();
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env("HERMES_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    // `build_subprocess_env(scrub_secrets=is_multiplex_active())`: under multiplex the process env
    // is the launch profile.s, so its provider credentials and Hermes secrets stay out.
    if scrub_secrets {
        for (k, _) in std::env::vars_os() {
            let up = k.to_string_lossy().to_uppercase();
            if up != "HERMES_HOME"
                && (hermes_tools::env_passthrough::is_hermes_internal_secret(&up)
                    || hermes_tools::env_passthrough::is_provider_env_blocklisted(&up))
            {
                cmd.env_remove(&k);
            }
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = match e.kind() {
                std::io::ErrorKind::NotFound => "command not found".to_owned(),
                std::io::ErrorKind::PermissionDenied => "command not executable".to_owned(),
                _ if e.raw_os_error() == Some(193) && cfg!(windows) => format!(
                    "'{}' cannot be run directly on Windows (there is no shebang support): start it \
                     with its interpreter, e.g. 'bash <path>'",
                    argv[0]
                ),
                _ => e.to_string(),
            };
            return failed(result, msg);
        }
    };
    let mut guard = TreeGuard(child.id());
    let (mut stdin, mut stdout, mut stderr) = (
        child.stdin.take(),
        child.stdout.take().unwrap(),
        child.stderr.take().unwrap(),
    );
    let run = async {
        let write = async {
            if let Some(mut s) = stdin.take() {
                // A hook that never reads stdin closes the pipe: not an error.
                let _ = s.write_all(stdin_json.as_bytes()).await;
            }
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ((), _, _, status) = tokio::join!(
            write,
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err),
            child.wait()
        );
        (status, out, err)
    };
    match tokio::time::timeout(Duration::from_secs(spec.timeout), run).await {
        Ok((status, out, err)) => {
            guard.0 = None; // reaped: detached helpers of a hook that finished in time stay alive
            match status {
                Ok(st) => {
                    result.returncode = Some(st.code().unwrap_or_else(|| signal_code(&st)));
                    result.stdout = String::from_utf8_lossy(&out).into_owned();
                    result.stderr = String::from_utf8_lossy(&err).into_owned();
                }
                Err(e) => result.error = Some(e.to_string()),
            }
        }
        Err(_) => {
            drop(guard); // kill the whole tree — forked helpers would hold the pipes open
            result.timed_out = true;
        }
    }
    result.elapsed_seconds = (t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    result
}

/// Python reports a signal death as `-signum`.
fn signal_code(st: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        st.signal().map_or(-1, |s| -s)
    }
    #[cfg(not(unix))]
    {
        let _ = st;
        -1
    }
}
