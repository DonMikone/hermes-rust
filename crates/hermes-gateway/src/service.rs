//! `hermes-rs gateway …` subcommand logic (upstream `hermes_cli/gateway.py`,
//! `gateway_launchd.py`, `gateway_runtime_cli.py`, `gateway_setup_service.py`): service names,
//! systemd/launchd definitions (pure functions), install/uninstall/start/stop/restart/status,
//! `list`, `service-status`, `ensure` and `attach` verdicts.

use crate::client::{self, ClientError, Discovery, Endpoint};
use crate::status;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const SERVICE_BASE: &str = "hermes-gateway";
pub const SERVICE_DESCRIPTION: &str = "Hermes Agent Gateway - Messaging Platform Integration";
/// EX_TEMPFAIL: graceful restart through the service manager.
pub const GATEWAY_SERVICE_RESTART_EXIT_CODE: i32 = 75;
/// EX_CONFIG: fatal configuration error; supervisors stop restarting.
pub const GATEWAY_FATAL_CONFIG_EXIT_CODE: i32 = 78;
const SYSTEM_UNIT_DIR: &str = "/etc/systemd/system";
const CRON_DRAIN_CLEANUP_RESERVE_S: f64 = 10.0;
const SYSTEMD_STOP_HEADROOM_S: f64 = 30.0;
const SYSTEMD_TIMEOUT_STOP_SEC_FLOOR: f64 = 60.0;

fn profile_id_ok(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// `_profile_name_from_home`: `<root>/profiles/<name>` with a service-safe name.
pub fn profile_name_from_home(home: &Path, default_root: &Path) -> Option<String> {
    let rel = home.strip_prefix(default_root.join("profiles")).ok()?;
    let mut parts = rel.components();
    let name = parts.next()?.as_os_str().to_str()?.to_string();
    (parts.next().is_none() && profile_id_ok(&name)).then_some(name)
}

/// `_profile_suffix`: `""` for the native default home, the profile name for
/// `<root>/profiles/<name>`, else `sha256(home)[:8]`.
// ponytail: the "home pinned by an installed bare unit" owner rule (sudo remaps) is not ported.
pub fn profile_suffix(home: &Path, native_home: &Path, default_root: &Path) -> String {
    if home == native_home {
        return String::new();
    }
    profile_name_from_home(home, default_root)
        .unwrap_or_else(|| hex8(&Sha256::digest(home.to_string_lossy().as_bytes())))
}

fn hex8(d: &[u8]) -> String {
    d.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// `--profile <name>` arguments for a named profile home.
pub fn profile_args(home: &Path, default_root: &Path) -> Vec<String> {
    if home == default_root {
        return Vec::new();
    }
    profile_name_from_home(home, default_root)
        .map(|n| vec!["--profile".into(), n])
        .unwrap_or_default()
}

/// `systemd` service name for a suffix.
pub fn service_name(suffix: &str) -> String {
    if suffix.is_empty() {
        SERVICE_BASE.into()
    } else {
        format!("{SERVICE_BASE}-{suffix}")
    }
}

/// launchd label for a suffix.
pub fn launchd_label(suffix: &str) -> String {
    if suffix.is_empty() {
        "ai.hermes.gateway".into()
    } else {
        format!("ai.hermes.gateway-{suffix}")
    }
}

/// `resolve_systemd_timeout_stop_sec`.
pub fn timeout_stop_sec(drain_timeout: f64, cron_drain_timeout: f64) -> u64 {
    let drain = drain_timeout.max(0.0);
    let cron = cron_drain_timeout.max(0.0);
    let cron_budget = if cron > 0.0 {
        cron + CRON_DRAIN_CLEANUP_RESERVE_S
    } else {
        0.0
    };
    SYSTEMD_TIMEOUT_STOP_SEC_FLOOR.max(drain.max(cron_budget) + SYSTEMD_STOP_HEADROOM_S) as u64
}

/// `_systemd_command`: quote argv for systemd, escaping its specifiers.
pub fn systemd_command(argv: &[String]) -> String {
    argv.iter()
        .map(|p| {
            format!(
                "\"{}\"",
                p.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('%', "%%")
                    .replace('$', "$$")
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A system-level unit's identity (`--system`).
#[derive(Clone, Debug)]
pub struct SystemUser {
    pub user: String,
    pub group: String,
    pub home_dir: PathBuf,
    pub uid: u32,
}

/// Inputs of a service definition.
#[derive(Clone, Debug)]
pub struct ServiceSpec {
    /// The `hermes-rs` binary.
    pub exe: PathBuf,
    pub hermes_home: PathBuf,
    /// `--profile <name>` args.
    pub profile_args: Vec<String>,
    pub working_dir: PathBuf,
    pub path: String,
    pub timeout_stop_sec: u64,
    pub label: String,
    pub system: Option<SystemUser>,
}

/// `generate_systemd_unit` (ExecStart runs `hermes-rs [--profile x] gateway run`).
// ponytail: no stop-mark / cgroup-cleanup helpers (Python modules) and no watchdog Type=notify;
// the Rust owner drains on SIGTERM itself.
pub fn generate_systemd_unit(s: &ServiceSpec) -> String {
    let mut argv = vec![s.exe.to_string_lossy().into_owned()];
    argv.extend(s.profile_args.iter().cloned());
    argv.extend(["gateway".into(), "run".into()]);
    let (ordering, identity, env, wanted_by) = match &s.system {
        Some(u) => (
            format!(
                "After=user@{uid}.service\nWants=user@{uid}.service\n",
                uid = u.uid
            ),
            format!("User={}\nGroup={}\n", u.user, u.group),
            format!(
                "Environment=\"HOME={home}\"\nEnvironment=\"USER={user}\"\nEnvironment=\"LOGNAME={user}\"\n",
                home = u.home_dir.display(),
                user = u.user
            ),
            "multi-user.target",
        ),
        None => (
            String::new(),
            String::new(),
            String::new(),
            "default.target",
        ),
    };
    format!(
        "[Unit]\nDescription={SERVICE_DESCRIPTION}\nAfter=network-online.target\nWants=network-online.target\n{ordering}StartLimitIntervalSec=0\n\n\
[Service]\nType=simple\n{identity}ExecStart={exec}\nWorkingDirectory={wd}\n{env}Environment=\"PATH={path}\"\n\n\
Environment=\"HERMES_HOME={home}\"\nEnvironment=\"HERMES_SUPERVISED_CHILD=1\"\nRestart=always\nRestartSec=5\n\
RestartForceExitStatus={rs}\nSuccessExitStatus={rs}\nRestartPreventExitStatus={fatal}\nKillMode=mixed\nKillSignal=SIGTERM\n\
ExecReload=/bin/kill -USR1 $MAINPID\nTimeoutStopSec={tss}\nStandardOutput=journal\nStandardError=journal\n\n\
[Install]\nWantedBy={wanted_by}\n",
        exec = systemd_command(&argv),
        wd = s.working_dir.display(),
        path = s.path,
        home = s.hermes_home.display(),
        rs = GATEWAY_SERVICE_RESTART_EXIT_CODE,
        fatal = GATEWAY_FATAL_CONFIG_EXIT_CODE,
        tss = s.timeout_stop_sec,
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// `generate_launchd_plist` (ProgramArguments run `hermes-rs [--profile x] gateway run`).
// ponytail: no osascript Local-Network wrapper and no stderr timestamp wrapper (both Python
// launchers); the Rust binary is launched directly.
pub fn generate_launchd_plist(s: &ServiceSpec) -> String {
    let mut argv = vec![s.exe.to_string_lossy().into_owned()];
    argv.extend(s.profile_args.iter().cloned());
    argv.extend([
        "gateway".into(),
        "run".into(),
        "--external-supervisor".into(),
    ]);
    let prog = argv
        .iter()
        .map(|a| format!("<string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n        ");
    let logs = s.hermes_home.join("logs");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>

    <key>ProgramArguments</key>
    <array>
        {prog}
    </array>
    
    <key>WorkingDirectory</key>
    <string>{wd}</string>
    
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>

        <key>HERMES_HOME</key>
        <string>{home}</string>
        <key>HERMES_SUPERVISED_CHILD</key>
        <string>1</string>
    </dict>

    <key>LimitLoadToSessionType</key>
    <array>
        <string>Aqua</string>
        <string>Background</string>
    </array>
    
    <key>RunAtLoad</key>
    <true/>
    
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>

    <key>ThrottleInterval</key>
    <integer>30</integer>

    <key>ExitTimeOut</key>
    <integer>60</integer>

    <key>StandardOutPath</key>
    <string>{out}</string>
    
    <key>StandardErrorPath</key>
    <string>{err}</string>
</dict>
</plist>
"#,
        label = xml_escape(&s.label),
        wd = xml_escape(&s.working_dir.to_string_lossy()),
        path = xml_escape(&s.path),
        home = xml_escape(&s.hermes_home.to_string_lossy()),
        out = xml_escape(&logs.join("gateway.log").to_string_lossy()),
        err = xml_escape(&logs.join("gateway.error.log").to_string_lossy()),
    )
}

/// Service backend of this host.
pub fn backend() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("launchd")
    } else if cfg!(target_os = "linux") && Path::new("/run/systemd/system").is_dir() {
        Some("systemd")
    } else {
        None
    }
}

/// Everything a service command needs about the selected profile.
#[derive(Clone, Debug)]
pub struct ServiceCtx {
    pub home: PathBuf,
    pub default_root: PathBuf,
    pub native_home: PathBuf,
    /// The account home (not a profile-isolated `HOME`).
    pub account_home: PathBuf,
    pub exe: PathBuf,
    pub suffix: String,
}

fn account_home() -> PathBuf {
    #[cfg(unix)]
    // SAFETY: getpwuid returns a pointer into static storage or null; read immediately.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let dir = std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .into_owned();
            if !dir.is_empty() {
                return PathBuf::from(dir);
            }
        }
    }
    std::env::var_os("HERMES_REAL_HOME")
        .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

impl ServiceCtx {
    /// Context for `home` with this process's resolver.
    pub fn detect(home: &Path) -> Self {
        let r = hermes_core::home::Resolver::process();
        let canon = |p: PathBuf| std::fs::canonicalize(&p).unwrap_or(p);
        let home = canon(home.to_path_buf());
        let default_root = canon(r.default_root());
        let native_home = canon(r.platform_default_home());
        let suffix = profile_suffix(&home, &native_home, &default_root);
        ServiceCtx {
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("hermes-rs")),
            account_home: account_home(),
            home,
            default_root,
            native_home,
            suffix,
        }
    }

    pub fn service_name(&self) -> String {
        service_name(&self.suffix)
    }

    pub fn label(&self) -> String {
        launchd_label(&self.suffix)
    }

    /// `get_systemd_unit_path`.
    pub fn systemd_unit_path(&self, system: bool) -> PathBuf {
        let name = format!("{}.service", self.service_name());
        if system {
            return Path::new(SYSTEM_UNIT_DIR).join(name);
        }
        let base = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.account_home.join(".config"));
        base.join("systemd").join("user").join(name)
    }

    /// `get_launchd_plist_path`.
    pub fn launchd_plist_path(&self) -> PathBuf {
        self.account_home
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", self.label()))
    }

    /// The definition this host would install.
    pub fn spec(&self, config: &hermes_core::Config, system: Option<SystemUser>) -> ServiceSpec {
        let num = |k: &str, d: f64| config.get(k).and_then(Value::as_f64).unwrap_or(d);
        let mut path: Vec<String> = Vec::new();
        if let Some(dir) = self.exe.parent() {
            path.push(dir.to_string_lossy().into_owned());
        }
        for p in std::env::var("PATH")
            .unwrap_or_default()
            .split(':')
            .filter(|p| !p.is_empty())
        {
            if !path.iter().any(|x| x == p) {
                path.push(p.to_string());
            }
        }
        for p in [
            "/usr/local/sbin",
            "/usr/local/bin",
            "/usr/sbin",
            "/usr/bin",
            "/sbin",
            "/bin",
        ] {
            if !path.iter().any(|x| x == p) {
                path.push(p.into());
            }
        }
        ServiceSpec {
            exe: self.exe.clone(),
            hermes_home: self.home.clone(),
            profile_args: profile_args(&self.home, &self.default_root),
            working_dir: self.home.clone(),
            path: path.join(":"),
            timeout_stop_sec: timeout_stop_sec(
                num("agent.restart_drain_timeout", 0.0),
                num("agent.cron_drain_timeout", 30.0),
            ),
            label: self.label(),
            system,
        }
    }

    /// Whether a service definition is installed.
    pub fn installed(&self, system: bool) -> bool {
        match backend() {
            Some("launchd") => self.launchd_plist_path().is_file(),
            Some("systemd") => self.systemd_unit_path(system).is_file(),
            _ => false,
        }
    }
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if err.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            err
        };
        Err(if msg.is_empty() {
            format!("{cmd} {} exited {}", args.join(" "), out.status)
        } else {
            msg
        })
    }
}

fn systemctl(system: bool, args: &[&str]) -> Result<String, String> {
    let mut v: Vec<&str> = if system { Vec::new() } else { vec!["--user"] };
    v.extend_from_slice(args);
    run("systemctl", &v)
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}
#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

fn launchd_domain(label: &str) -> String {
    let (gui, user) = (format!("gui/{}", uid()), format!("user/{}", uid()));
    for d in [&gui, &user] {
        if run("launchctl", &["print", &format!("{d}/{label}")]).is_ok() {
            return d.clone();
        }
    }
    if run("launchctl", &["managername"]).is_ok_and(|o| o.contains("Aqua")) {
        gui
    } else {
        user
    }
}

fn username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "root".into())
}

/// `_print_linger_enable_warning` text.
pub fn linger_warning(user: &str, detail: Option<&str>, service: &str) -> String {
    let mut s =
        String::from("\n⚠ Linger not enabled — gateway may stop when you close this terminal.\n");
    if let Some(d) = detail {
        s.push_str(&format!("  Auto-enable failed: {d}\n"));
    }
    s.push_str(&format!(
        "\n  On headless servers (VPS, cloud instances) run:\n    sudo loginctl enable-linger {user}\n\n  Then restart the gateway:\n    systemctl --user restart {service}.service\n"
    ));
    s
}

fn ensure_linger(ctx: &ServiceCtx) {
    let user = username();
    if Path::new("/var/lib/systemd/linger").join(&user).exists() {
        println!("✓ Systemd linger is enabled (service survives logout)");
        return;
    }
    println!("Enabling linger so the gateway survives SSH logout...");
    match run("loginctl", &["enable-linger", &user]) {
        Ok(_) => println!("✓ Linger enabled — gateway will persist after logout"),
        Err(e) => print!("{}", linger_warning(&user, Some(&e), &ctx.service_name())),
    }
}

/// `gateway install` options.
#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    pub force: bool,
    pub system: bool,
    pub run_as_user: Option<String>,
    pub start_now: Option<bool>,
    pub start_on_login: Option<bool>,
    pub if_missing: bool,
}

#[cfg(unix)]
fn system_user(name: &str) -> Result<SystemUser, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: getpwnam/getgrgid return static storage or null; fields are copied out immediately.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            return Err(format!("Unknown user: {name}"));
        }
        let home = std::ffi::CStr::from_ptr((*pw).pw_dir)
            .to_string_lossy()
            .into_owned();
        let gr = libc::getgrgid((*pw).pw_gid);
        let group = if gr.is_null() {
            name.to_string()
        } else {
            std::ffi::CStr::from_ptr((*gr).gr_name)
                .to_string_lossy()
                .into_owned()
        };
        Ok(SystemUser {
            user: name.into(),
            group,
            home_dir: home.into(),
            uid: (*pw).pw_uid,
        })
    }
}
#[cfg(not(unix))]
fn system_user(name: &str) -> Result<SystemUser, String> {
    Err(format!("system services are not supported here ({name})"))
}

/// `gateway install`.
pub fn install(
    ctx: &ServiceCtx,
    config: &hermes_core::Config,
    o: &InstallOptions,
) -> Result<(), String> {
    let be = backend().ok_or("No supported service manager (systemd or launchd) on this host. Run `hermes-rs gateway run` under your own supervisor.")?;
    if o.if_missing && ctx.installed(o.system) {
        println!("Gateway service already installed.");
        return Ok(());
    }
    let start_now = o.start_now.unwrap_or(true);
    let on_login = o.start_on_login.unwrap_or(true);
    match be {
        "systemd" => {
            let sys = if o.system {
                let user = o
                    .run_as_user
                    .clone()
                    .or_else(|| std::env::var("SUDO_USER").ok())
                    .unwrap_or_else(username);
                Some(system_user(&user)?)
            } else {
                None
            };
            let unit = generate_systemd_unit(&ctx.spec(config, sys));
            let path = ctx.systemd_unit_path(o.system);
            if path.is_file() && !o.force && std::fs::read_to_string(&path).is_ok_and(|t| t == unit)
            {
                println!("Service already installed and current: {}", path.display());
            } else {
                if let Some(p) = path.parent() {
                    std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                }
                std::fs::write(&path, &unit).map_err(|e| format!("{}: {e}", path.display()))?;
                println!("✓ Installed {}", path.display());
            }
            systemctl(o.system, &["daemon-reload"])?;
            let name = format!("{}.service", ctx.service_name());
            if on_login {
                systemctl(o.system, &["enable", &name])?;
            }
            if start_now {
                systemctl(o.system, &["restart", &name])?;
                println!("✓ Started {name}");
            }
            if !o.system {
                ensure_linger(ctx);
            }
        }
        _ => {
            let plist = generate_launchd_plist(&ctx.spec(config, None));
            let path = ctx.launchd_plist_path();
            std::fs::create_dir_all(ctx.home.join("logs")).map_err(|e| e.to_string())?;
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, &plist).map_err(|e| format!("{}: {e}", path.display()))?;
            println!("✓ Installed {}", path.display());
            let label = ctx.label();
            let domain = launchd_domain(&label);
            let _ = run("launchctl", &["bootout", &format!("{domain}/{label}")]);
            if start_now || on_login {
                run(
                    "launchctl",
                    &["bootstrap", &domain, &path.to_string_lossy()],
                )?;
                println!("✓ Loaded {label}");
            }
        }
    }
    Ok(())
}

/// `gateway uninstall`.
pub fn uninstall(ctx: &ServiceCtx, system: bool, keep_running: bool) -> Result<(), String> {
    match backend() {
        Some("systemd") => {
            let name = format!("{}.service", ctx.service_name());
            let _ = systemctl(system, &["disable", &name]);
            if !keep_running {
                let _ = systemctl(system, &["stop", &name]);
                let path = ctx.systemd_unit_path(system);
                if path.exists() {
                    std::fs::remove_file(&path).map_err(|e| e.to_string())?;
                    println!("✓ Removed {}", path.display());
                }
                let _ = systemctl(system, &["daemon-reload"]);
            }
        }
        Some(_) => {
            let label = ctx.label();
            let path = ctx.launchd_plist_path();
            if !keep_running {
                let _ = run(
                    "launchctl",
                    &["bootout", &format!("{}/{label}", launchd_domain(&label))],
                );
            }
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| e.to_string())?;
                println!("✓ Removed {}", path.display());
            }
        }
        None => println!("No gateway service is installed."),
    }
    Ok(())
}

/// `gateway start`: the installed service, else a detached owner.
pub async fn start(ctx: &ServiceCtx, system: bool) -> Result<(), String> {
    if ctx.installed(system) {
        return match backend() {
            Some("systemd") => systemctl(
                system,
                &["start", &format!("{}.service", ctx.service_name())],
            )
            .map(|_| println!("✓ Service started")),
            _ => {
                let label = ctx.label();
                let domain = launchd_domain(&label);
                if run("launchctl", &["kickstart", &format!("{domain}/{label}")]).is_err() {
                    run(
                        "launchctl",
                        &[
                            "bootstrap",
                            &domain,
                            &ctx.launchd_plist_path().to_string_lossy(),
                        ],
                    )?;
                }
                println!("✓ Service started");
                Ok(())
            }
        };
    }
    crate::owner::check_python_owner(&ctx.home).map_err(|e| e.message)?;
    if let Some(pid) = status::get_running_pid(&ctx.home) {
        println!("Gateway already running (PID {pid}).");
        return Ok(());
    }
    client::spawn_unmanaged_gateway(&ctx.home, false, false).map_err(|e| e.to_string())?;
    for _ in 0..100 {
        if let Discovery::Ready(_) = discover(&ctx.home).await {
            println!(
                "✓ Gateway started (no service installed; `hermes-rs gateway install` makes it persistent)"
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!(
        "Gateway did not become ready; see {}",
        ctx.home.join("logs/gateway-stdio.log").display()
    ))
}

async fn discover(home: &Path) -> Discovery {
    let h = home.to_path_buf();
    tokio::task::spawn_blocking(move || client::discover(&h))
        .await
        .unwrap_or(Discovery::Absent)
}

/// Stop the owner of `home` by PID (planned-stop marker first so it exits 0).
pub async fn stop_pid(home: &Path) -> bool {
    let Some(pid) = status::get_running_pid(home) else {
        return false;
    };
    status::write_planned_stop_marker(home, pid);
    let _ = status::terminate_pid(pid, false, None);
    for _ in 0..150 {
        if !status::pid_exists(pid) || !status::is_runtime_lock_active(home) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = status::terminate_pid(pid, true, status::process_start_time(pid));
    true
}

/// `gateway stop [--all]`.
pub async fn stop(ctx: &ServiceCtx, system: bool, all: bool) -> Result<(), String> {
    let homes = if all {
        all_profile_homes(&ctx.default_root)
    } else {
        vec![ctx.home.clone()]
    };
    let mut stopped = 0;
    if ctx.installed(system) {
        match backend() {
            Some("systemd") => {
                systemctl(
                    system,
                    &["stop", &format!("{}.service", ctx.service_name())],
                )?;
                stopped += 1;
            }
            _ => {
                let label = ctx.label();
                if run(
                    "launchctl",
                    &["bootout", &format!("{}/{label}", launchd_domain(&label))],
                )
                .is_ok()
                {
                    stopped += 1;
                }
            }
        }
    }
    for h in homes {
        if stop_pid(&h).await {
            stopped += 1;
        }
    }
    if stopped == 0 {
        println!("Gateway is not running.");
    } else {
        println!("✓ Gateway stopped");
    }
    Ok(())
}

/// `gateway restart`.
pub async fn restart(ctx: &ServiceCtx, system: bool) -> Result<(), String> {
    if ctx.installed(system) && backend() == Some("systemd") {
        return systemctl(
            system,
            &["restart", &format!("{}.service", ctx.service_name())],
        )
        .map(|_| println!("✓ Service restarted"));
    }
    if ctx.installed(system) {
        let label = ctx.label();
        return run(
            "launchctl",
            &[
                "kickstart",
                "-k",
                &format!("{}/{label}", launchd_domain(&label)),
            ],
        )
        .map(|_| println!("✓ Service restarted"));
    }
    stop_pid(&ctx.home).await;
    start(ctx, system).await
}

/// Homes of the default root and every named profile.
pub fn all_profile_homes(default_root: &Path) -> Vec<PathBuf> {
    let mut v = vec![default_root.to_path_buf()];
    if let Ok(rd) = std::fs::read_dir(default_root.join("profiles")) {
        let mut named: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && hermes_core::home::named_profile_is_live(p))
            .collect();
        named.sort();
        v.extend(named);
    }
    v
}

/// `gateway list`: profile name, running PID.
pub fn list(default_root: &Path) -> Vec<(String, Option<i64>)> {
    all_profile_homes(default_root)
        .into_iter()
        .map(|h| {
            let name = if h == default_root {
                "default".to_string()
            } else {
                h.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            (name, status::get_running_pid(&h))
        })
        .collect()
}

/// `gateway list` text.
pub fn list_text(default_root: &Path) -> String {
    let mut out = String::new();
    for (name, pid) in list(default_root) {
        match pid {
            Some(p) => out.push_str(&format!("  ● {name:<20} running (PID {p})\n")),
            None => out.push_str(&format!("  ○ {name:<20} stopped\n")),
        }
    }
    out
}

/// `gateway status` text.
pub fn status_text(ctx: &ServiceCtx, system: bool) -> String {
    let mut out = String::new();
    match status::get_running_pid(&ctx.home) {
        Some(pid) => out.push_str(&format!("✓ Gateway is running (PID: {pid})\n")),
        None => out.push_str("✗ Gateway is not running\n"),
    }
    if let Some(st) = status::read_runtime_status(&ctx.home) {
        if let Some(s) = st.get("gateway_state").and_then(Value::as_str) {
            out.push_str(&format!("  State: {s}\n"));
        }
        if let Some(Value::Object(p)) = st.get("platforms") {
            for (name, v) in p {
                let state = v.get("state").and_then(Value::as_str).unwrap_or("unknown");
                let err = v
                    .get("error_message")
                    .and_then(Value::as_str)
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default();
                out.push_str(&format!("  {name}: {state}{err}\n"));
            }
        }
    }
    match backend() {
        Some(be) if ctx.installed(system) => {
            let unit = if be == "systemd" {
                ctx.systemd_unit_path(system)
            } else {
                ctx.launchd_plist_path()
            };
            out.push_str(&format!("  Service: {be} ({})\n", unit.display()));
        }
        Some(be) => out.push_str(&format!(
            "  Service: not installed ({be} available — `hermes-rs gateway install`)\n"
        )),
        None => out.push_str("  Service: no supported service manager\n"),
    }
    out
}

fn service_enabled(ctx: &ServiceCtx, be: &str) -> bool {
    match be {
        "systemd" => systemctl(
            false,
            &["is-enabled", &format!("{}.service", ctx.service_name())],
        )
        .is_ok_and(|o| o.trim() == "enabled"),
        _ => ctx.launchd_plist_path().is_file(),
    }
}

/// `gateway service-status --json` payload.
pub fn service_status(ctx: &ServiceCtx) -> Value {
    let be = backend();
    let installed = be.is_some() && ctx.installed(false);
    let enabled = installed && be.is_some_and(|b| service_enabled(ctx, b));
    json!({
        "available": be.is_some(),
        "backend": be,
        "installed": installed,
        "enabled": enabled,
        "choice": Value::Null,
        "managed": std::env::var("HERMES_MANAGED").is_ok_and(|v| !v.is_empty()),
        "reason": if be.is_some() { Value::Null } else { json!("unsupported_platform") },
    })
}

/// `endpoint_payload`.
pub fn endpoint_payload(ep: &Endpoint) -> Value {
    let id = &ep.identify;
    let mut caps: Vec<Value> = id
        .get("capabilities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    caps.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    let mut m = Map::new();
    m.insert("api_origin".into(), json!(ep.api_origin));
    m.insert("authority_epoch".into(), json!(ep.authority_epoch));
    m.insert("capabilities".into(), Value::Array(caps));
    for k in [
        "code_sha",
        "pid",
        "runtime_protocol",
        "served_profiles",
        "version",
    ] {
        if let Some(v) = id.get(k) {
            m.insert(k.into(), v.clone());
        }
    }
    m.insert("instance_id".into(), json!(ep.instance_id));
    m.insert("profile_id".into(), json!(ep.profile_id));
    Value::Object(m)
}

/// `ensure_exit_code`.
pub fn ensure_exit_code(state: &str, reason_code: Option<&str>) -> i32 {
    match reason_code {
        Some("deadline") => return 5,
        Some(
            "authorization" | "profile_mismatch" | "gateway_elevated" | "gateway_other_session",
        ) => return 4,
        _ => {}
    }
    match state {
        "ready" => 0,
        "incompatible" => 3,
        "draining" => 6,
        "inaccessible" | "conflict" => 7,
        _ => 5,
    }
}

fn verdict(
    state: &str,
    reason: Option<&str>,
    detail: Option<&str>,
    endpoint: Option<&Endpoint>,
) -> (Value, i32) {
    let mut v = json!({
        "state": state,
        "reason_code": reason,
        "detail": detail,
        "endpoint": endpoint.map(endpoint_payload),
        "client_code_sha": Value::Null,
    });
    sort_keys(&mut v);
    (v, ensure_exit_code(state, reason))
}

fn sort_keys(v: &mut Value) {
    if let Value::Object(m) = v {
        let mut entries: Vec<(String, Value)> = std::mem::take(m).into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        m.extend(entries);
    }
}

fn error_verdict(e: &ClientError) -> (Value, i32) {
    match e {
        ClientError::Unavailable { state, reason } => {
            let (code, detail) = match reason.split_once(" (") {
                Some((c, d)) => (c, Some(d.trim_end_matches(')'))),
                None => (reason.as_str(), None),
            };
            verdict(state, Some(code), detail, None)
        }
        ClientError::Exit(x) => verdict("conflict", Some("python_owner"), Some(&x.message), None),
        other => verdict(
            "inaccessible",
            Some("connect"),
            Some(&other.to_string()),
            None,
        ),
    }
}

/// `gateway ensure --json`: `(payload, exit code)`.
pub async fn ensure(home: &Path, timeout: Duration) -> (Value, i32) {
    match client::ensure_gateway_runtime(home, false, timeout).await {
        Ok(ep) => verdict("ready", None, None, Some(&ep)),
        Err(e) => error_verdict(&e),
    }
}

/// `gateway attach --json [--start|--recover]`: `(payload, exit code)`; prints the ticket only
/// when attachable.
pub async fn attach(home: &Path, start: bool, recover: bool, timeout: Duration) -> (Value, i32) {
    let ep = if start || recover {
        match client::ensure_gateway_runtime(home, false, timeout).await {
            Ok(ep) => ep,
            Err(e) => return failure(error_verdict(&e)),
        }
    } else {
        match discover(home).await {
            Discovery::Ready(ep) => ep,
            Discovery::Absent => {
                return failure(verdict("absent", Some("not_running"), None, None));
            }
            Discovery::Starting => {
                return failure(verdict("starting", Some("pending"), None, None));
            }
            Discovery::Draining(r) => return failure(verdict("draining", Some(&r), None, None)),
            Discovery::Incompatible(r) => {
                return failure(verdict("incompatible", Some(&r), None, None));
            }
        }
    };
    let ticket = match client::session_ticket(&ep, "interactive", None) {
        Ok(t) => t,
        Err(e) => {
            return failure(verdict(
                "inaccessible",
                Some("ticket_unavailable"),
                Some(&e.to_string()),
                None,
            ));
        }
    };
    let (url, protocols) = client::ws_target(&ep, &ticket);
    let (mut v, _) = verdict("ready", None, None, Some(&ep));
    v["start_context"] = json!({"windows_service_session": false});
    v["url"] = json!(url);
    v["protocol"] = json!(crate::authority::GATEWAY_PROTOCOL);
    v["protocols"] = json!(protocols);
    v["ticket"] = json!(ticket);
    sort_keys(&mut v);
    (v, 0)
}

fn failure((mut v, code): (Value, i32)) -> (Value, i32) {
    let state = v["state"].as_str().unwrap_or("").to_string();
    let reason = v["reason_code"].as_str().unwrap_or("unknown").to_string();
    let message = format!("gateway {state}: {reason}");
    eprintln!("{message}");
    v["start_context"] = json!({"windows_service_session": false});
    v["message"] = json!(message);
    sort_keys(&mut v);
    (v, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(home: &str, profile: &[&str]) -> ServiceSpec {
        ServiceSpec {
            exe: "/home/u/.local/bin/hermes-rs".into(),
            hermes_home: home.into(),
            profile_args: profile.iter().map(|s| s.to_string()).collect(),
            working_dir: home.into(),
            path: "/home/u/.local/bin:/usr/bin:/bin".into(),
            timeout_stop_sec: timeout_stop_sec(0.0, 30.0),
            label: "ai.hermes.gateway-work".into(),
            system: None,
        }
    }

    #[test]
    fn service_names_follow_profile_layout() {
        let root = Path::new("/home/u/.hermes");
        assert_eq!(profile_suffix(root, root, root), "");
        let work = root.join("profiles/work");
        assert_eq!(profile_suffix(&work, root, root), "work");
        assert_eq!(service_name("work"), "hermes-gateway-work");
        assert_eq!(launchd_label(""), "ai.hermes.gateway");
        assert_eq!(profile_args(&work, root), ["--profile", "work"]);
        assert!(profile_args(root, root).is_empty());
        // Outside the profile root (Docker /opt/data, temp homes): short path hash.
        let other = profile_suffix(Path::new("/opt/data"), root, root);
        assert_eq!(other.len(), 8);
        assert_eq!(other, hex8(&Sha256::digest(b"/opt/data")));
        assert_eq!(
            profile_name_from_home(&root.join("profiles/Bad Name"), root),
            None
        );
    }

    #[test]
    fn stop_budget_covers_cron_drain() {
        assert_eq!(timeout_stop_sec(0.0, 30.0), 70);
        assert_eq!(timeout_stop_sec(0.0, 0.0), 60);
        assert_eq!(timeout_stop_sec(120.0, 30.0), 150);
    }

    #[test]
    fn systemd_unit_matches_upstream_layout() {
        let unit = generate_systemd_unit(&spec(
            "/home/u/.hermes/profiles/work",
            &["--profile", "work"],
        ));
        assert_eq!(
            unit,
            "[Unit]\nDescription=Hermes Agent Gateway - Messaging Platform Integration\nAfter=network-online.target\nWants=network-online.target\nStartLimitIntervalSec=0\n\n\
[Service]\nType=simple\nExecStart=\"/home/u/.local/bin/hermes-rs\" \"--profile\" \"work\" \"gateway\" \"run\"\nWorkingDirectory=/home/u/.hermes/profiles/work\n\
Environment=\"PATH=/home/u/.local/bin:/usr/bin:/bin\"\n\nEnvironment=\"HERMES_HOME=/home/u/.hermes/profiles/work\"\nEnvironment=\"HERMES_SUPERVISED_CHILD=1\"\n\
Restart=always\nRestartSec=5\nRestartForceExitStatus=75\nSuccessExitStatus=75\nRestartPreventExitStatus=78\nKillMode=mixed\nKillSignal=SIGTERM\n\
ExecReload=/bin/kill -USR1 $MAINPID\nTimeoutStopSec=70\nStandardOutput=journal\nStandardError=journal\n\n[Install]\nWantedBy=default.target\n"
        );
        let mut s = spec("/srv/h", &[]);
        s.system = Some(SystemUser {
            user: "hermes".into(),
            group: "hermes".into(),
            home_dir: "/srv".into(),
            uid: 1001,
        });
        let sys = generate_systemd_unit(&s);
        assert!(
            sys.contains(
                "After=user@1001.service\nWants=user@1001.service\nStartLimitIntervalSec=0"
            )
        );
        assert!(sys.contains("User=hermes\nGroup=hermes\nExecStart="));
        assert!(sys.contains("Environment=\"HOME=/srv\"\nEnvironment=\"USER=hermes\"\nEnvironment=\"LOGNAME=hermes\"\n"));
        assert!(sys.ends_with("WantedBy=multi-user.target\n"));
    }

    #[test]
    fn systemd_command_escapes_specifiers() {
        assert_eq!(
            systemd_command(&["/a b/x".into(), "50%".into(), "$HOME".into(), "q\"".into()]),
            "\"/a b/x\" \"50%%\" \"$$HOME\" \"q\\\"\""
        );
    }

    #[test]
    fn launchd_plist_runs_the_binary_with_profile() {
        let p = generate_launchd_plist(&spec(
            "/Users/u/.hermes/profiles/work",
            &["--profile", "work"],
        ));
        assert!(p.contains("<key>Label</key>\n    <string>ai.hermes.gateway-work</string>"));
        assert!(p.contains(
            "<string>/home/u/.local/bin/hermes-rs</string>\n        <string>--profile</string>\n        <string>work</string>\n        <string>gateway</string>\n        <string>run</string>"
        ));
        assert!(p.contains(
            "<key>HERMES_HOME</key>\n        <string>/Users/u/.hermes/profiles/work</string>"
        ));
        assert!(p.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(
            p.contains("<string>/Users/u/.hermes/profiles/work/logs/gateway.error.log</string>")
        );
    }

    #[test]
    fn ensure_exit_codes_match_upstream() {
        assert_eq!(ensure_exit_code("ready", None), 0);
        assert_eq!(ensure_exit_code("starting", Some("deadline")), 5);
        assert_eq!(ensure_exit_code("inaccessible", Some("authorization")), 4);
        assert_eq!(
            ensure_exit_code("incompatible", Some("runtime_protocol")),
            3
        );
        assert_eq!(ensure_exit_code("draining", Some("restart")), 6);
        assert_eq!(ensure_exit_code("conflict", None), 7);
        assert_eq!(ensure_exit_code("absent", None), 5);
    }
}
