//! Terminal backends: configuration (`_get_env_config`), the local spawn-per-call shell with a
//! persisted export snapshot (`terminal_backends/local.py` + `environment.py`) and the Docker
//! backend over the `docker` CLI (`terminal_backends/docker.py`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::spec::ToolCtx;

pub const DEFAULT_SANDBOX_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
/// Bytes of command output kept in memory before the rest is only counted.
// ponytail: 16 MiB capture ceiling (upstream streams a head/tail window + spill file of the
// full output); raise or stream to disk if commands legitimately exceed it.
const CAPTURE_CAP: usize = 16 << 20;

/// Resolved `terminal.*` settings.
#[derive(Debug, Clone)]
pub struct TermConfig {
    pub env_type: String,
    pub cwd: String,
    pub host_cwd: Option<String>,
    pub timeout: u64,
    pub local_persistent: bool,
    pub docker_image: String,
    pub docker_forward_env: Vec<String>,
    pub docker_volumes: Vec<String>,
    pub docker_env: Vec<(String, String)>,
    pub docker_extra_args: Vec<String>,
    pub docker_shm_size: String,
    pub docker_mount_cwd_to_workspace: bool,
    pub docker_run_as_host_user: bool,
    pub docker_snap_compat: bool,
    pub docker_network: bool,
    pub docker_persist_across_processes: bool,
    pub docker_shared_container_key: String,
    pub container_cpu: f64,
    pub container_memory: u64,
    pub container_disk: u64,
    pub container_persistent: bool,
    pub degraded_mode: String,
}

/// `_tenv`: a `TERMINAL_*` setting. The launch env wins (CLI/gateway bridge `terminal.*` into it
/// at startup); otherwise the config value; otherwise the default.
// ponytail: upstream's bridge lets an explicit config key override a stale env value; with the
// merged config tree defaults and explicit keys are indistinguishable, so env wins here.
pub fn tenv(ctx: &ToolCtx, name: &str, default: &str) -> String {
    if let Ok(v) = std::env::var(name) {
        return v;
    }
    let key = if name == "TERMINAL_ENV" {
        Some("terminal.backend".to_owned())
    } else {
        name.strip_prefix("TERMINAL_")
            .map(|s| format!("terminal.{}", s.to_lowercase()))
    };
    if let Some(k) = key
        && hermes_core::config::terminal_config_env_var_for_key(&k).as_deref() == Some(name)
        && let Some(v) = ctx.config.get(&k).filter(|v| !v.is_null())
    {
        return hermes_core::config::terminal_env_value(v);
    }
    default.to_owned()
}

fn tenv_bool(ctx: &ToolCtx, name: &str, default: &str) -> bool {
    matches!(
        tenv(ctx, name, default).to_lowercase().as_str(),
        "true" | "1" | "yes"
    )
}

fn parse_num<T: std::str::FromStr>(
    ctx: &ToolCtx,
    name: &str,
    default: &str,
    label: &str,
) -> Result<T, String> {
    let raw = tenv(ctx, name, default);
    let t = raw.trim();
    t.parse::<T>()
        .or_else(|_| t.parse::<f64>().ok().filter(|f| f.fract() == 0.0).and_then(|f| (f as i64).to_string().parse::<T>().ok()).ok_or(()))
        .map_err(|_| format!("Invalid value for {name}: {raw:?} (expected {label}). Check ~/.hermes/.env or config.yaml."))
}

fn parse_json(ctx: &ToolCtx, name: &str, default: &str) -> Result<Value, String> {
    let raw = tenv(ctx, name, default);
    serde_json::from_str(&raw).map_err(|_| format!("Invalid value for {name}: {raw:?} (expected valid JSON). Check ~/.hermes/.env or config.yaml."))
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub fn expand_tilde(p: &str) -> String {
    match (p.strip_prefix('~'), std::env::home_dir()) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", h.display())
        }
        _ => p.to_owned(),
    }
}

pub(crate) fn is_container_backend(t: &str) -> bool {
    matches!(
        t,
        "docker" | "singularity" | "modal" | "daytona" | "vercel_sandbox"
    )
}

fn is_host_path(p: &str) -> bool {
    p.starts_with("/Users/")
        || p.starts_with("/home/")
        || p.starts_with("C:\\")
        || p.starts_with("C:/")
        || !p.starts_with('/')
}

/// `_docker_volume_uses_host_path` (terminal_tool.py:148).
fn docker_volume_uses_host_path(spec: &str) -> bool {
    let v = spec.trim();
    let b = v.as_bytes();
    ["/", "~", "./", "../"].iter().any(|p| v.starts_with(p))
        || (b.len() >= 3 && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
}

impl TermConfig {
    /// Host paths reachable from the sandbox (`_docker_has_host_access` + local).
    pub fn has_host_access(&self) -> bool {
        match self.env_type.as_str() {
            "local" => true,
            "docker" => {
                self.docker_mount_cwd_to_workspace
                    || self
                        .docker_volumes
                        .iter()
                        .any(|v| docker_volume_uses_host_path(v))
            }
            _ => false,
        }
    }

    pub fn resolve(ctx: &ToolCtx) -> Result<Self, String> {
        let env_type = tenv(ctx, "TERMINAL_ENV", "local");
        let mount = tenv_bool(ctx, "TERMINAL_DOCKER_MOUNT_CWD_TO_WORKSPACE", "false");
        let container = is_container_backend(&env_type);
        let (cpu, memory, disk) = if container {
            (
                parse_num::<f64>(ctx, "TERMINAL_CONTAINER_CPU", "1", "number")?,
                parse_num::<u64>(ctx, "TERMINAL_CONTAINER_MEMORY", "5120", "integer")?,
                parse_num::<u64>(ctx, "TERMINAL_CONTAINER_DISK", "51200", "integer")?,
            )
        } else {
            (1.0, 5120, 51200)
        };
        let docker = env_type == "docker";
        let (fwd, vols, denv, extra) = if docker {
            (
                str_list(&parse_json(ctx, "TERMINAL_DOCKER_FORWARD_ENV", "[]")?),
                str_list(&parse_json(ctx, "TERMINAL_DOCKER_VOLUMES", "[]")?),
                parse_json(ctx, "TERMINAL_DOCKER_ENV", "{}")?
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| {
                                (
                                    k.clone(),
                                    v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                str_list(&parse_json(ctx, "TERMINAL_DOCKER_EXTRA_ARGS", "[]")?),
            )
        } else {
            (vec![], vec![], vec![], vec![])
        };
        // `_resolve_config_cwd`.
        let default_cwd = if env_type == "local" {
            ctx.cwd.to_string_lossy().into_owned()
        } else if env_type == "ssh" {
            "~".into()
        } else {
            "/root".into()
        };
        let mut cwd = tenv(ctx, "TERMINAL_CWD", &default_cwd);
        if cwd != default_cwd {
            cwd = expand_tilde(&cwd);
        }
        if cwd.is_empty() {
            cwd = default_cwd.clone();
        }
        let mut host_cwd = None;
        if docker && mount {
            let raw = tenv(ctx, "TERMINAL_CWD", "");
            let cand = if raw.is_empty() {
                ctx.cwd.to_string_lossy().into_owned()
            } else {
                expand_tilde(&raw)
            };
            if Path::new(&cand).is_dir()
                && !cand.starts_with("/workspace")
                && !cand.starts_with("/root")
            {
                host_cwd = Some(cand);
                cwd = "/workspace".into();
            }
        } else if container && cwd != default_cwd && is_host_path(&cwd) {
            cwd = default_cwd;
        }
        Ok(TermConfig {
            docker_image: tenv(ctx, "TERMINAL_DOCKER_IMAGE", DEFAULT_SANDBOX_IMAGE),
            cwd,
            host_cwd,
            timeout: parse_num::<u64>(ctx, "TERMINAL_TIMEOUT", "180", "integer")?,
            local_persistent: tenv_bool(ctx, "TERMINAL_LOCAL_PERSISTENT", "true"),
            docker_forward_env: fwd,
            docker_volumes: vols,
            docker_env: denv,
            docker_extra_args: extra,
            docker_shm_size: tenv(ctx, "TERMINAL_DOCKER_SHM_SIZE", "1g"),
            docker_mount_cwd_to_workspace: mount,
            docker_run_as_host_user: tenv_bool(ctx, "TERMINAL_DOCKER_RUN_AS_HOST_USER", "false"),
            docker_snap_compat: tenv_bool(ctx, "TERMINAL_DOCKER_SNAP_COMPAT", "false"),
            docker_network: tenv_bool(ctx, "TERMINAL_DOCKER_NETWORK", "true"),
            docker_persist_across_processes: tenv_bool(
                ctx,
                "TERMINAL_DOCKER_PERSIST_ACROSS_PROCESSES",
                "true",
            ),
            docker_shared_container_key: tenv(ctx, "TERMINAL_DOCKER_SHARED_CONTAINER_KEY", "")
                .trim()
                .to_owned(),
            container_cpu: cpu,
            container_memory: memory,
            container_disk: disk,
            container_persistent: tenv_bool(ctx, "TERMINAL_CONTAINER_PERSISTENT", "true"),
            degraded_mode: tenv(ctx, "TERMINAL_DEGRADED_MODE", "warn")
                .trim()
                .to_lowercase(),
            env_type,
        })
    }
}

/// Live terminal environments shared across calls.
#[derive(Default)]
pub struct Environments {
    docker: Mutex<HashMap<String, Arc<DockerEnv>>>,
    /// Serializes container creation per key.
    create: Mutex<()>,
}

/// One Docker container.
#[derive(Debug)]
pub struct DockerEnv {
    pub exe: String,
    pub container_id: Mutex<String>,
    pub host_cwd: Option<String>,
    run_argv: Vec<String>,
    env_values: Vec<(String, String)>,
    recreated: Mutex<bool>,
}

/// The backend one call runs on.
#[derive(Clone)]
pub enum Backend {
    Local,
    Docker(Arc<DockerEnv>),
}

impl Backend {
    pub fn env_type(&self) -> &'static str {
        match self {
            Backend::Local => "local",
            Backend::Docker(_) => "docker",
        }
    }

    pub fn host_cwd(&self) -> Option<&str> {
        match self {
            Backend::Docker(d) => d.host_cwd.as_deref(),
            Backend::Local => None,
        }
    }
}

/// Docker infrastructure failure (`EnvironmentConnectionError`).
#[derive(Debug)]
pub struct Degraded {
    pub reason: String,
    pub retry_hint: String,
}

pub fn find_docker() -> Option<String> {
    if let Some(p) = hermes_core::fsutil::which("docker") {
        return Some(p.to_string_lossy().into_owned());
    }
    [
        "/usr/local/bin/docker",
        "/opt/homebrew/bin/docker",
        "/Applications/Docker.app/Contents/Resources/bin/docker",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .map(str::to_owned)
}

fn label_value(v: &str) -> String {
    let s: String = v
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(63)
        .collect();
    if s.is_empty() { "unknown".into() } else { s }
}

fn docker_query(exe: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let out = run_capture(Command::new(exe).args(args), timeout).ok()?;
    out.0.then_some(out.1)
}

/// Run a command with a deadline; returns (success, stdout).
fn run_capture(cmd: &mut Command, timeout: Duration) -> std::io::Result<(bool, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut so = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = so.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let mut se = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = se.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(st) = child.try_wait()? {
            let out = reader.join().unwrap_or_default();
            let err = err_reader.join().unwrap_or_default();
            return Ok((st.success(), if st.success() { out } else { err }));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Environments {
    /// Acquire (or create) the backend for `plan`.
    pub fn acquire(&self, ctx: &ToolCtx, cfg: &TermConfig, key: &str) -> Result<Backend, Degraded> {
        if cfg.env_type != "docker" {
            return Ok(Backend::Local);
        }
        if let Some(d) = self
            .docker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return Ok(Backend::Docker(d.clone()));
        }
        let _g = self.create.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = self
            .docker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return Ok(Backend::Docker(d.clone()));
        }
        let env = Arc::new(DockerEnv::create(ctx, cfg, key)?);
        self.docker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), env.clone());
        Ok(Backend::Docker(env))
    }

    /// Drop a broken backend so the next call re-creates it.
    pub fn evict(&self, key: &str) {
        self.docker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }
}

impl DockerEnv {
    fn create(ctx: &ToolCtx, cfg: &TermConfig, task_id: &str) -> Result<Self, Degraded> {
        let exe = find_docker().ok_or_else(|| Degraded {
            reason: "Docker executable not found in PATH or known install locations.".into(),
            retry_hint: "Install Docker (or Podman with a docker shim) and make sure `docker` is on PATH, or set terminal.backend: local.".into(),
        })?;
        if docker_query(
            &exe,
            &["version", "--format", "{{.Server.Version}}"],
            Duration::from_secs(10),
        )
        .is_none()
        {
            return Err(Degraded {
                reason: "Docker daemon is not reachable.".into(),
                retry_hint: "Start Docker Desktop / the docker service, then retry.".into(),
            });
        }
        let mut args: Vec<String> = [
            "--cap-drop",
            "ALL",
            "--cap-add",
            "DAC_OVERRIDE",
            "--cap-add",
            "CHOWN",
            "--cap-add",
            "FOWNER",
            "--tmpfs",
            "/tmp:rw,nosuid,size=512m",
            "--tmpfs",
            "/var/tmp:rw,noexec,nosuid,size=256m",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if !cfg.docker_snap_compat {
            args.extend(["--security-opt".into(), "no-new-privileges".into()]);
        }
        args.extend(["--tmpfs".into(), "/run:rw,noexec,nosuid,size=64m".into()]);
        let mut user_args = Vec::new();
        #[cfg(unix)]
        if cfg.docker_run_as_host_user
            && let (Ok(uid), Ok(gid)) = (
                run_capture(Command::new("id").arg("-u"), Duration::from_secs(5)),
                run_capture(Command::new("id").arg("-g"), Duration::from_secs(5)),
            )
        {
            user_args = vec![
                "--user".into(),
                format!("{}:{}", uid.1.trim(), gid.1.trim()),
            ];
        }
        if user_args.is_empty() {
            args.extend(
                ["--cap-add", "SETUID", "--cap-add", "SETGID"]
                    .iter()
                    .map(|s| s.to_string()),
            );
        }
        // Mounts (`_mount_args`).
        let mut volume_args: Vec<String> = Vec::new();
        for v in &cfg.docker_volumes {
            let v = v.trim();
            if !v.is_empty() && v.contains(':') {
                volume_args.extend(["-v".into(), v.to_owned()]);
            }
        }
        let ws_mounted = volume_args.iter().any(|v| v.contains(":/workspace"));
        let host_cwd = cfg.host_cwd.clone().filter(|h| Path::new(h).is_dir());
        let bind_ws = host_cwd.is_some() && !ws_mounted;
        let mut writable = Vec::new();
        if cfg.container_persistent {
            let sandbox = ctx
                .home
                .join("sandboxes")
                .join("docker")
                .join(label_value(task_id));
            let home_dir = sandbox.join("home");
            let _ = std::fs::create_dir_all(&home_dir);
            writable.extend(["-v".into(), format!("{}:/root", home_dir.display())]);
            if !bind_ws && !ws_mounted {
                let ws = sandbox.join("workspace");
                let _ = std::fs::create_dir_all(&ws);
                writable.extend(["-v".into(), format!("{}:/workspace", ws.display())]);
            }
        } else {
            if !bind_ws && !ws_mounted {
                writable.extend(["--tmpfs".into(), "/workspace:rw,exec,size=10g".into()]);
            }
            writable.extend(
                [
                    "--tmpfs",
                    "/home:rw,exec,size=1g",
                    "--tmpfs",
                    "/root:rw,exec,size=1g",
                ]
                .iter()
                .map(|s| s.to_string()),
            );
        }
        if let (true, Some(h)) = (bind_ws, &host_cwd) {
            volume_args.splice(0..0, ["-v".to_owned(), format!("{h}:/workspace")]);
        }
        for (host, container) in
            crate::credential_files::credential_file_mounts(&ctx.state, &ctx.config, &ctx.home)
        {
            volume_args.extend(["-v".into(), format!("{host}:{container}:ro")]);
        }
        // Resources.
        let mut res = Vec::new();
        if cfg.container_cpu > 0.0 {
            res.extend([
                "--cpus".into(),
                hermes_core::pyjson::py_float(cfg.container_cpu),
            ]);
        }
        if cfg.container_memory > 0 {
            res.extend(["--memory".into(), format!("{}m", cfg.container_memory)]);
        }
        res.extend(["--pids-limit".into(), "2048".into()]);
        let shm = cfg.docker_shm_size.trim();
        if !shm.is_empty()
            && shm != "0"
            && !cfg
                .docker_extra_args
                .iter()
                .any(|a| a == "--shm-size" || a.starts_with("--shm-size="))
        {
            res.extend(["--shm-size".into(), shm.to_owned()]);
        }
        if !cfg.docker_network {
            let extra_net = cfg.docker_extra_args.iter().enumerate().find_map(|(i, a)| {
                if a == "--network" || a == "--net" {
                    Some(
                        cfg.docker_extra_args
                            .get(i + 1)
                            .cloned()
                            .unwrap_or_default(),
                    )
                } else {
                    a.strip_prefix("--network=")
                        .or_else(|| a.strip_prefix("--net="))
                        .map(str::to_owned)
                }
            });
            match extra_net {
                None => res.push("--network=none".into()),
                Some(n) if n != "none" => {
                    return Err(Degraded {
                        reason: format!(
                            "terminal.docker_network is false (air-gapped) but terminal.docker_extra_args requests --network={}. Remove the --network entry from docker_extra_args, or set docker_network: true to opt into that network.",
                            hermes_core::pyjson::py_repr_str(&n)
                        ),
                        retry_hint: "Fix terminal.docker_extra_args / terminal.docker_network."
                            .into(),
                    });
                }
                Some(_) => {}
            }
        }
        // Env: docker_env + forwarded passthrough, name-only `-e` (values via client env).
        let mut env_values: Vec<(String, String)> = cfg.docker_env.clone();
        for name in &cfg.docker_forward_env {
            if let Some(v) = hermes_core::config::get_env_value(&ctx.home, name) {
                env_values.push((name.clone(), v));
            }
        }
        for name in crate::env_passthrough::get_all_passthrough(&ctx.state, &ctx.config) {
            if !env_values.iter().any(|(k, _)| *k == name)
                && let Some(v) = hermes_core::config::get_env_value(&ctx.home, &name)
            {
                env_values.push((name, v));
            }
        }
        let env_args: Vec<String> = env_values
            .iter()
            .flat_map(|(k, _)| ["-e".to_owned(), k.clone()])
            .collect();
        let mut run_args = args;
        run_args.extend(user_args);
        run_args.extend(writable.iter().cloned());
        run_args.extend(res);
        run_args.extend(volume_args.iter().cloned());
        run_args.extend(env_args);
        run_args.extend(cfg.docker_extra_args.iter().cloned());

        let profile = if cfg.docker_shared_container_key.is_empty() {
            label_value(
                &hermes_core::home::profile_layout_name(&ctx.home)
                    .unwrap_or_else(|| "default".into()),
            )
        } else {
            let d =
                hermes_core::hex(&Sha256::digest(cfg.docker_shared_container_key.as_bytes())[..6]);
            format!(
                "{}-{d}",
                label_value(&cfg.docker_shared_container_key)
                    .chars()
                    .take(50)
                    .collect::<String>()
            )
        };
        let task_label = label_value(task_id);
        let mut labels = vec![
            ("hermes-agent".to_owned(), "1".to_owned()),
            ("hermes-task-id".into(), task_label.clone()),
            ("hermes-profile".into(), profile.clone()),
            ("hermes-egress".into(), "off".into()),
        ];
        if cfg.docker_shared_container_key.is_empty() {
            let mounts: Vec<String> = writable.iter().chain(volume_args.iter()).cloned().collect();
            let home = ctx.home.to_string_lossy();
            let payload = hermes_core::pyjson::dumps(&serde_json::json!({"hermes_home": home, "image": cfg.docker_image, "mount_args": mounts}), hermes_core::pyjson::Style::UNICODE)
                .replace(", ", ",")
                .replace(": ", ":");
            labels.push((
                "hermes-environment".into(),
                hermes_core::sha256_hex(payload.as_bytes())[..24].to_owned(),
            ));
        }
        // Reuse a labeled container.
        let mut container_id = None;
        if cfg.docker_persist_across_processes {
            let mut q: Vec<String> = vec!["ps".into(), "-a".into()];
            for (k, v) in &labels {
                q.extend(["--filter".into(), format!("label={k}={v}")]);
            }
            q.extend(["--format".into(), "{{.ID}}\t{{.State}}".into()]);
            let qa: Vec<&str> = q.iter().map(String::as_str).collect();
            if let Some(out) = docker_query(&exe, &qa, Duration::from_secs(10)) {
                let rows: Vec<(&str, String)> = out
                    .lines()
                    .filter_map(|l| l.split_once('\t'))
                    .map(|(i, s)| (i, s.trim().to_lowercase()))
                    .collect();
                if let Some((id, state)) = rows.iter().find(|r| r.1 == "running").or(rows.first())
                    && (state == "running"
                        || docker_query(&exe, &["start", id], Duration::from_secs(30)).is_some())
                {
                    container_id = Some((*id).to_owned());
                }
            }
        }
        let label_args: Vec<String> = labels
            .iter()
            .flat_map(|(k, v)| ["--label".to_owned(), format!("{k}={v}")])
            .collect();
        let mut run_argv: Vec<String> = vec!["run".into(), "-d".into()];
        if !cfg.docker_snap_compat {
            run_argv.push("--init".into());
        }
        run_argv.extend(["--name".into(), String::new()]);
        run_argv.extend(label_args);
        run_argv.extend(["-w".into(), cfg.cwd.clone()]);
        run_argv.extend(run_args);
        run_argv.extend([cfg.docker_image.clone(), "sleep".into(), "infinity".into()]);
        let env = DockerEnv {
            exe,
            container_id: Mutex::new(String::new()),
            host_cwd,
            run_argv,
            env_values,
            recreated: Mutex::new(false),
        };
        let id = match container_id {
            Some(id) => id,
            None => env.docker_run()?,
        };
        *env.container_id.lock().unwrap_or_else(|e| e.into_inner()) = id;
        Ok(env)
    }

    fn docker_run(&self) -> Result<String, Degraded> {
        let name = format!("hermes-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let mut argv = self.run_argv.clone();
        if let Some(i) = argv.iter().position(|a| a == "--name") {
            argv[i + 1] = name.clone();
        }
        let mut cmd = Command::new(&self.exe);
        cmd.args(&argv)
            .envs(self.env_values.iter().map(|(k, v)| (k, v)));
        match run_capture(&mut cmd, Duration::from_secs(900)) {
            Ok((true, out)) => Ok(out.trim().to_owned()),
            Ok((false, err)) => {
                let _ = run_capture(
                    Command::new(&self.exe).args(["rm", "-f", "-v", &name]),
                    Duration::from_secs(10),
                );
                Err(Degraded {
                    reason: format!("docker run failed: {}", err.trim()),
                    retry_hint: "Check the image name and Docker logs, then retry.".into(),
                })
            }
            Err(e) => {
                let _ = run_capture(
                    Command::new(&self.exe).args(["rm", "-f", "-v", &name]),
                    Duration::from_secs(10),
                );
                Err(Degraded {
                    reason: format!("docker run failed: {e}"),
                    retry_hint: "Check the image name and Docker logs, then retry.".into(),
                })
            }
        }
    }

    pub fn id(&self) -> String {
        self.container_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `docker exec` argv prefix (values of forwarded env travel via the client env).
    pub fn exec_prefix(&self, stdin: bool) -> Vec<String> {
        let mut v = vec![self.exe.clone(), "exec".into(), "-w".into(), "/".into()];
        if stdin {
            v.push("-i".into());
        }
        for (k, _) in &self.env_values {
            v.extend(["-e".into(), k.clone()]);
        }
        v.push(self.id());
        v
    }

    fn recreate(&self) -> bool {
        match self.docker_run() {
            Ok(id) => {
                *self.container_id.lock().unwrap_or_else(|e| e.into_inner()) = id;
                *self.recreated.lock().unwrap_or_else(|e| e.into_inner()) = true;
                true
            }
            Err(_) => false,
        }
    }
}

/// The child environment of a local terminal command: process env minus Hermes/provider secrets
/// (unless passthrough-registered), `HERMES_HOME`, scratch `TMPDIR`/`TMP`/`TEMP`.
pub fn local_child_env(ctx: &ToolCtx) -> Vec<(String, String)> {
    let pass = crate::env_passthrough::get_all_passthrough(&ctx.state, &ctx.config);
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            let up = k.to_uppercase();
            pass.contains(k)
                || !(crate::env_passthrough::is_hermes_internal_secret(&up)
                    || crate::env_passthrough::is_provider_env_blocklisted(&up))
        })
        .collect();
    for name in &pass {
        if !env.iter().any(|(k, _)| k == name)
            && let Some(v) = hermes_core::config::get_env_value(&ctx.home, name)
        {
            env.push((name.clone(), v));
        }
    }
    env.retain(|(k, _)| k != "HERMES_HOME");
    env.push((
        "HERMES_HOME".into(),
        ctx.home.to_string_lossy().into_owned(),
    ));
    // `apply_subprocess_home_env` (hermes_constants.py:1024).
    let real = hermes_core::home::get_real_home(&ctx.home);
    env.retain(|(k, _)| k != "HERMES_REAL_HOME");
    env.push((
        "HERMES_REAL_HOME".into(),
        real.to_string_lossy().into_owned(),
    ));
    let mode = tenv(ctx, "TERMINAL_HOME_MODE", "auto");
    if let Some(h) = hermes_core::home::get_subprocess_home(&ctx.home, &mode) {
        env.retain(|(k, _)| k != "HOME");
        env.push(("HOME".into(), h.to_string_lossy().into_owned()));
    }
    let scratch = hermes_core::home::scratch_dir(&ctx.home);
    let marker = env
        .iter()
        .find(|(k, _)| k == "HERMES_SCRATCH_DIR")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let user_tmp = env.iter().any(|(k, v)| {
        ["TMPDIR", "TMP", "TEMP"].contains(&k.as_str()) && !v.trim().is_empty() && *v != marker
    });
    if !user_tmp && std::fs::create_dir_all(&scratch).is_ok() {
        let s = scratch.to_string_lossy().into_owned();
        env.retain(|(k, _)| !["TMPDIR", "TMP", "TEMP", "HERMES_SCRATCH_DIR"].contains(&k.as_str()));
        for k in ["TMPDIR", "TMP", "TEMP", "HERMES_SCRATCH_DIR"] {
            env.push((k.into(), s.clone()));
        }
    }
    env
}

/// One foreground execution's raw result (`env.execute` dict).
#[derive(Debug, Default)]
pub struct ExecResult {
    pub output: String,
    pub returncode: i64,
    /// cwd reported by the marker (None when the command did not reach it).
    pub cwd: Option<String>,
    pub cwd_fallback: Option<(String, String)>,
    pub full_output_path: Option<String>,
    pub output_total_chars: Option<usize>,
    pub environment_recreated: bool,
}

fn sq(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// `_bash_safe_path`: a Windows path as Git Bash spells it (`C:\Users\x` → `/c/Users/x`; other
/// backslashes become `/`, which bash would otherwise eat).
fn bash_path(p: &str) -> String {
    let b = p.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let tail = p[2..].trim_start_matches(['\\', '/']).replace('\\', "/");
        format!("/{}/{tail}", (b[0] as char).to_ascii_lowercase())
    } else {
        p.replace('\\', "/")
    }
}

/// `_msys_to_windows_path`: `/c/Users/x`, `/cygdrive/c/x` or `/mnt/c/x` → `C:\Users\x`, so the
/// cwd Git Bash reports is a path this process can use; other paths unchanged.
fn native_path(p: &str) -> String {
    let drive = |r: &str| {
        let d = r.chars().next().filter(char::is_ascii_alphabetic)?;
        let tail = &r[1..];
        if !(tail.is_empty() || tail.starts_with('/')) {
            return None;
        }
        let tail = if tail.is_empty() {
            "\\".to_owned()
        } else {
            tail.replace('/', "\\")
        };
        Some(format!("{}:{tail}", d.to_ascii_uppercase()))
    };
    p.strip_prefix('/')
        .and_then(|r| {
            ["cygdrive/", "mnt/"]
                .iter()
                .find_map(|pre| r.strip_prefix(pre).and_then(drive))
                .or_else(|| drive(r))
        })
        .unwrap_or_else(|| p.to_owned())
}

/// A cwd as this process opens it (Windows: Git Bash spellings made native).
fn host_cwd(cwd: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        native_path(cwd).into()
    } else {
        cwd.into()
    }
}

fn task_file_name(task: &str) -> String {
    let clean: String = task
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if clean == task {
        clean
    } else {
        format!("{clean}-{}", &hermes_core::sha256_hex(task.as_bytes())[..8])
    }
}

const SNAPSHOT_PREFIX: &str = "hermes-snap-";

/// Remove the export snapshots of earlier processes. They hold the environment of that time: a
/// changed secret would not reach sessions that go on, and files in memory they name are gone.
pub fn clear_snapshots(home: &Path) {
    let Ok(entries) = std::fs::read_dir(hermes_core::home::scratch_dir(home)) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(SNAPSHOT_PREFIX)
            && let Err(err) = std::fs::remove_file(e.path())
        {
            tracing::warn!("could not remove {}: {err}", e.path().display());
        }
    }
}

/// Execute one foreground command.
pub struct ExecRequest<'a> {
    pub command: &'a str,
    pub cwd: &'a str,
    pub timeout: u64,
    pub allow_cwd_fallback: bool,
    pub stdin: Option<String>,
    pub task_key: &'a str,
    pub persistent: bool,
}

pub fn execute(ctx: &ToolCtx, backend: &Backend, req: &ExecRequest) -> std::io::Result<ExecResult> {
    let session = task_file_name(req.task_key);
    let marker = format!("__HERMES_CWD_{session}__");
    let fb_marker = format!("__HERMES_CWDFB_{session}__");
    let snap = match backend {
        Backend::Local => hermes_core::home::scratch_dir(&ctx.home)
            .join(format!("{SNAPSHOT_PREFIX}{session}.sh"))
            .to_string_lossy()
            .into_owned(),
        Backend::Docker(_) => format!("/tmp/{SNAPSHOT_PREFIX}{session}.sh"),
    };
    // Git Bash on Windows: paths inside the script in its spelling, reported cwds back in ours.
    let msys = cfg!(windows) && matches!(backend, Backend::Local);
    let shell_path = |p: &str| if msys { bash_path(p) } else { p.to_owned() };
    let qcwd = format!("'{}'", sq(&shell_path(req.cwd)));
    let cd = if req.allow_cwd_fallback {
        format!(
            "builtin cd -- {qcwd} 2>/dev/null || {{ __hermes_d={qcwd}\nwhile [ -n \"$__hermes_d\" ] && ! builtin cd -- \"$__hermes_d\" 2>/dev/null; do\n  case $__hermes_d in /*/*|[!/]*/*) __hermes_d=${{__hermes_d%/*}};; /?*) __hermes_d=/;; *) __hermes_d=;; esac\ndone\n[ -n \"$__hermes_d\" ] || builtin cd -- \"$HOME\" 2>/dev/null || builtin cd / || exit 126\nprintf '\\n{fb_marker}%s{fb_marker}\\n' \"$(pwd -P)\"; }}"
        )
    } else {
        format!("builtin cd -- {qcwd} || exit 126")
    };
    let qsnap = format!("'{}'", sq(&shell_path(&snap)));
    let mut script = String::from("exec 2>&1\n");
    if req.persistent {
        script.push_str(&format!(
            "[ -r {qsnap} ] && builtin source {qsnap} >/dev/null 2>&1\n"
        ));
    }
    script.push_str(&cd);
    script.push('\n');
    script.push_str(&format!("eval '{}\n'\n__hermes_rc=$?\n", sq(req.command)));
    if req.persistent {
        script.push_str(&format!(
            "builtin export -p 2>/dev/null | command grep -v -E '^declare -x (PWD|OLDPWD|SHLVL|_|HERMES_SESSION_ID)=' > {qsnap}.tmp 2>/dev/null && command mv -f {qsnap}.tmp {qsnap} 2>/dev/null\n"
        ));
    }
    script.push_str(&format!(
        "builtin printf '\\n{marker}%s{marker}\\n' \"$(pwd -P)\"\nbuiltin exit $__hermes_rc\n"
    ));

    // First command of a persistent session seeds the snapshot from a login shell.
    let need_init = req.persistent
        && match backend {
            Backend::Local => !Path::new(&snap).exists(),
            Backend::Docker(_) => true,
        };
    let mut argv: Vec<String> = match backend {
        Backend::Local => vec![],
        Backend::Docker(d) => d.exec_prefix(req.stdin.is_some()),
    };
    if need_init {
        if matches!(backend, Backend::Docker(_)) {
            script = format!("[ -r {qsnap} ] || builtin export -p > {qsnap} 2>/dev/null\n{script}");
            argv.extend(["bash".into(), "-l".into(), "-c".into(), script]);
        } else {
            let cwd = host_cwd(req.cwd);
            let mut init = Command::new("bash");
            init.args(["-l", "-c", &format!("builtin export -p | command grep -v -E '^declare -x (PWD|OLDPWD|SHLVL|_)=' > {qsnap}")])
                .env_clear()
                .envs(local_child_env(ctx))
                .current_dir(if Path::new(cwd.as_ref()).is_dir() { cwd.as_ref() } else { "/" });
            let _ = std::fs::create_dir_all(hermes_core::home::scratch_dir(&ctx.home));
            let _ = run_capture(&mut init, Duration::from_secs(10));
            argv.extend(["bash".into(), "-c".into(), script]);
        }
    } else {
        argv.extend(["bash".into(), "-c".into(), script]);
    }
    let mut result = spawn_and_wait(ctx, backend, &argv, req)?;
    if let Backend::Docker(d) = backend {
        let gone =
            result.output.contains("No such container") || result.output.contains("is not running");
        if gone && d.recreate() {
            let mut argv2 = d.exec_prefix(req.stdin.is_some());
            argv2.extend(argv.into_iter().skip_while(|a| a != "bash"));
            result = spawn_and_wait(ctx, backend, &argv2, req)?;
        }
        if std::mem::take(&mut *d.recreated.lock().unwrap_or_else(|e| e.into_inner())) {
            result.environment_recreated = true;
        }
    }
    // Strip control markers.
    if let Some((before, cwd, after)) = split_marker(&result.output, &marker) {
        result.cwd = Some(if msys { native_path(&cwd) } else { cwd });
        result.output = before + &after;
    }
    if req.allow_cwd_fallback
        && let Some((before, used, after)) = split_marker(&result.output, &fb_marker)
    {
        result.output = before + &after;
        let used = if msys { native_path(&used) } else { used };
        result.cwd_fallback = Some((req.cwd.to_owned(), used));
    }
    Ok(result)
}

/// `_split_cwd_marker`: the last `\n<m>value<m>\n` line → (before, value, after).
fn split_marker(output: &str, marker: &str) -> Option<(String, String, String)> {
    let end = output.rfind(marker)?;
    let start = output[..end].rfind(marker)?;
    let value = output[start + marker.len()..end].to_owned();
    let mut before = &output[..start];
    if let Some(b) = before.strip_suffix('\n') {
        before = b;
    }
    let mut after = &output[end + marker.len()..];
    if let Some(a) = after.strip_prefix('\n') {
        after = a;
    }
    Some((before.to_owned(), value, after.to_owned()))
}

fn spawn_and_wait(
    ctx: &ToolCtx,
    backend: &Backend,
    argv: &[String],
    req: &ExecRequest,
) -> std::io::Result<ExecResult> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if req.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    match backend {
        Backend::Local => {
            cmd.env_clear().envs(local_child_env(ctx));
            let cwd = host_cwd(req.cwd);
            if Path::new(cwd.as_ref()).is_dir() {
                cmd.current_dir(cwd.as_ref());
            }
        }
        Backend::Docker(d) => {
            cmd.envs(d.env_values.iter().map(|(k, v)| (k, v)));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    if let (Some(data), Some(mut si)) = (req.stdin.clone(), child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = si.write_all(data.as_bytes());
        });
    }
    let total = Arc::new(Mutex::new((Vec::<u8>::new(), 0usize)));
    let mut readers = Vec::new();
    for pipe in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let total = total.clone();
        let mut pipe = pipe;
        readers.push(std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut t = total.lock().unwrap_or_else(|e| e.into_inner());
                t.1 += n;
                let room = CAPTURE_CAP.saturating_sub(t.0.len());
                t.0.extend_from_slice(&buf[..n.min(room)]);
            }
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(req.timeout);
    let pid = child.id();
    let (code, timed_out) = loop {
        if let Some(st) = child.try_wait()? {
            break (exit_code(st), false);
        }
        if Instant::now() > deadline {
            match backend {
                Backend::Local => kill_group(pid),
                Backend::Docker(d) => {
                    // Killing the client does not stop the exec'd process (moby): kill inside too.
                    let _ = Command::new(&d.exe)
                        .args(["exec", &d.id(), "pkill", "-f", "hermes-snap"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    kill_group(pid);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            break (124, true);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    for r in readers {
        let _ = r.join();
    }
    let (bytes, total_bytes) =
        std::mem::take(&mut *total.lock().unwrap_or_else(|e| e.into_inner()));
    let mut output = String::from_utf8_lossy(&bytes).into_owned();
    if total_bytes > bytes.len() {
        output.push_str(&format!(
            "\n... [{} bytes of output not captured] ...",
            total_bytes - bytes.len()
        ));
    }
    if timed_out {
        output.push_str(&format!("\n[Command timed out after {}s]", req.timeout));
        if total_bytes == 0 {
            output = output.trim_start().to_owned();
        }
    }
    Ok(ExecResult {
        output,
        returncode: code,
        ..Default::default()
    })
}

#[cfg(unix)]
fn exit_code(st: std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt;
    st.code()
        .map_or_else(|| -(st.signal().unwrap_or(0) as i64), i64::from)
}

#[cfg(not(unix))]
fn exit_code(st: std::process::ExitStatus) -> i64 {
    st.code().map_or(-1, i64::from)
}

/// `_kill_process_windows`: `taskkill /T /F` ends the process and everything it started.
#[cfg(windows)]
pub(crate) fn taskkill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(windows)]
fn kill_group(pid: u32) {
    taskkill_tree(pid);
}

#[cfg(not(windows))]
fn kill_group(pid: u32) {
    for force in [false, true] {
        hermes_core::signal_tree(pid, force);
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_env_uses_profile_home() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("home")).unwrap();
        std::fs::write(
            t.path().join("config.yaml"),
            "terminal:\n  home_mode: profile\n",
        )
        .unwrap();
        let c = ToolCtx::new(
            Arc::new(hermes_core::Config::load(t.path()).unwrap()),
            t.path().to_path_buf(),
            t.path().to_path_buf(),
        );
        let env = local_child_env(&c);
        let get = |k: &str| {
            env.iter()
                .rev()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            get("HOME"),
            Some(t.path().join("home").to_string_lossy().into_owned())
        );
        assert_ne!(get("HERMES_REAL_HOME"), get("HOME"));
        assert_eq!(crate::files::subprocess_home(&c), t.path().join("home"));
    }

    #[test]
    fn docker_host_access_matches_upstream() {
        for v in [
            "/a:/b", "~/x:/y", "./d:/w", "../d:/w", "C:\\x:/y", "D:/x:/y",
        ] {
            assert!(docker_volume_uses_host_path(v), "{v}");
        }
        for v in ["named:/data", "", "C:x"] {
            assert!(!docker_volume_uses_host_path(v), "{v}");
        }
    }

    fn ctx(home: &Path) -> ToolCtx {
        ToolCtx::new(
            Arc::new(hermes_core::Config::default()),
            home.to_path_buf(),
            home.to_path_buf(),
        )
    }

    fn req<'a>(command: &'a str, cwd: &'a str) -> ExecRequest<'a> {
        ExecRequest {
            command,
            cwd,
            timeout: 10,
            allow_cwd_fallback: true,
            stdin: None,
            task_key: "t1",
            persistent: true,
        }
    }

    #[test]
    fn cwd_and_exports_persist_across_calls() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let sub = d.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let cwd = d.path().to_string_lossy().into_owned();
        let r = execute(
            &c,
            &Backend::Local,
            &req("cd sub && export HERMES_T=42; echo hi", &cwd),
        )
        .unwrap();
        assert_eq!(r.output, "hi\n");
        assert_eq!(r.returncode, 0);
        let observed = r.cwd.unwrap();
        assert_eq!(
            std::fs::canonicalize(&observed).unwrap(),
            std::fs::canonicalize(&sub).unwrap()
        );
        let r2 = execute(
            &c,
            &Backend::Local,
            &req("echo $HERMES_T; exit 3", &observed),
        )
        .unwrap();
        assert_eq!(r2.returncode, 3);
        assert!(r2.output.starts_with("42"));
    }

    #[test]
    fn cleared_snapshots_end_the_exports() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let cwd = d.path().to_string_lossy().into_owned();
        let run = |command| {
            execute(&c, &Backend::Local, &req(command, &cwd))
                .unwrap()
                .output
        };
        run("export HERMES_T=old");
        assert_eq!(run("echo [$HERMES_T]"), "[old]\n");
        let other = hermes_core::home::scratch_dir(d.path()).join("note.txt");
        std::fs::write(&other, "x").unwrap();
        clear_snapshots(d.path());
        assert_eq!(run("echo [$HERMES_T]"), "[]\n");
        assert!(other.exists(), "only snapshots are removed");
        clear_snapshots(&d.path().join("no-such-home"));
    }

    #[test]
    fn missing_cwd_falls_back_and_timeout_is_124() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let gone = d.path().join("gone/deeper").to_string_lossy().into_owned();
        let r = execute(&c, &Backend::Local, &req("pwd -P", &gone)).unwrap();
        let (requested, used) = r.cwd_fallback.unwrap();
        assert_eq!(requested, gone);
        // The nearest existing ancestor: the temp dir itself (resolved, as `pwd -P` reports it).
        let canon = |p: &str| std::fs::canonicalize(p).unwrap();
        assert_eq!(canon(&used), std::fs::canonicalize(d.path()).unwrap());
        let mut q = req("sleep 5", "/");
        q.timeout = 1;
        let r = execute(&c, &Backend::Local, &q).unwrap();
        assert_eq!(r.returncode, 124);
        assert!(r.output.ends_with("[Command timed out after 1s]"));
        let mut q = req("pwd", &gone);
        q.allow_cwd_fallback = false;
        assert_eq!(execute(&c, &Backend::Local, &q).unwrap().returncode, 126);
    }

    // Upstream `test_local_env_windows_msys.py`: the Git Bash ↔ Windows path spellings.
    #[test]
    fn git_bash_path_translation() {
        assert_eq!(bash_path(r"C:\Users\x"), "/c/Users/x");
        assert_eq!(bash_path("D:/a b/c"), "/d/a b/c");
        assert_eq!(bash_path(r"C:\"), "/c/");
        assert_eq!(bash_path(r"rel\dir"), "rel/dir");
        assert_eq!(native_path("/c/Users/x"), r"C:\Users\x");
        assert_eq!(native_path("/cygdrive/d/x"), r"D:\x");
        assert_eq!(native_path("/mnt/c"), r"C:\");
        assert_eq!(native_path("/c"), r"C:\");
        assert_eq!(native_path("/home/me"), "/home/me");
        assert_eq!(native_path(r"C:\Users\x"), r"C:\Users\x");
    }

    #[test]
    fn tenv_reads_config_then_default() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = hermes_core::Config::default();
        cfg.tree = serde_json::json!({"terminal": {"docker_shm_size": "2g"}});
        let c = ToolCtx::new(Arc::new(cfg), d.path().into(), d.path().into());
        assert_eq!(tenv(&c, "TERMINAL_DOCKER_SHM_SIZE", "1g"), "2g");
        assert_eq!(tenv(&c, "TERMINAL_HERMES_NOPE", "x"), "x");
    }
}
