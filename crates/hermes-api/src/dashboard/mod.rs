//! `hermes-rs dashboard`: the web UI backend (upstream `hermes_cli/web_server*.py`,
//! `main_dashboard.py`, `dashboard_password.py`). A separate process that serves the Svelte SPA,
//! the REST routes of `webui/ROUTES.md` and relays `/api/ws` to the profile owner. Reads open
//! `state.db` read-only; session mutations go through the owner.

pub mod auth;
mod routes;
mod routes_config;
mod routes_ops;
mod routes_sessions;
pub mod webui;
mod ws;

use crate::util::{self, json_response};
use axum::Router;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use hermes_gateway::client::GatewayClient;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

/// Exact refusal when the web UI is turned off.
pub const WEBUI_DISABLED: &str = "Web UI is disabled. Enable it with 'hermes-rs config set hermes_rs.webui.enabled true' or rerun 'hermes-rs setup'.";
/// `MAX_PASSWORD_BYTES`.
const MAX_PASSWORD_BYTES: usize = 1024;
/// `EXIT_INVALID`.
const EXIT_INVALID: u8 = 2;

/// What `hermes-rs dashboard` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DashboardCommand {
    /// Start the server.
    Serve,
    /// `--status`.
    Status,
    /// `--stop`.
    Stop,
    /// `password [--username] [--password-stdin]`.
    Password {
        username: Option<String>,
        password_stdin: bool,
    },
}

/// `hermes-rs dashboard` flags.
#[derive(Clone, Debug)]
pub struct DashboardOptions {
    pub home: PathBuf,
    /// `--host` (default `127.0.0.1`).
    pub host: String,
    /// `--port` (default 9119; 0 = OS-assigned).
    pub port: u16,
    /// `--no-open`.
    pub no_open: bool,
    pub command: DashboardCommand,
}

impl DashboardOptions {
    /// Upstream defaults for `home`.
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            host: "127.0.0.1".into(),
            port: 9119,
            no_open: false,
            command: DashboardCommand::Serve,
        }
    }
}

/// Shared server state.
pub struct DashInner {
    pub home: PathBuf,
    pub auth: auth::Auth,
    pub webui_dir: PathBuf,
    owners: tokio::sync::Mutex<HashMap<PathBuf, Arc<GatewayClient>>>,
    pub actions: routes_ops::Actions,
    pub started: std::time::Instant,
    /// `secret_scope.is_multiplex_active`: this backend serves several profiles (boot probe, or
    /// armed by the first request naming another profile). Unnamed destructive requests 400.
    pub multiplex: std::sync::atomic::AtomicBool,
    /// In-process owner standing in for the gateway socket in tests.
    #[cfg(test)]
    pub local_owner: std::sync::OnceLock<Arc<hermes_gateway::authority::Authority>>,
}

/// `activate_multi_profile_hosting_eagerly`: multiplexing is on and more than one profile is
/// servable from the default root.
fn multi_profile_host(home: &Path) -> bool {
    let Ok(cfg) = hermes_core::Config::load(home) else {
        return false;
    };
    if !hermes_gateway::multiplex::multiplex_enabled(&cfg) {
        return false;
    }
    let root = hermes_core::home::Resolver::process().default_root();
    hermes_gateway::multiplex::profiles_to_serve("default", &root, &root, true).len() > 1
}

/// An owner refusal as `{"detail": <message>}`; the status follows `data.reason`.
pub fn rpc_failure(message: &str, data: &Value) -> Response {
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(message);
    let status = match reason {
        "not_found" => 404,
        "invalid_params" | "operation_failed" => 400,
        "storage_unavailable" => 503,
        _ => 409,
    };
    auth::detail(status, message)
}

/// Handle passed to handlers.
pub type DashState = Arc<DashInner>;

impl DashInner {
    /// Build the state.
    pub fn new(home: PathBuf, auth: auth::Auth, webui_dir: PathBuf) -> DashState {
        let multiplex = std::sync::atomic::AtomicBool::new(multi_profile_host(&home));
        Arc::new(DashInner {
            home,
            auth,
            webui_dir,
            owners: tokio::sync::Mutex::new(HashMap::new()),
            actions: routes_ops::Actions::default(),
            started: std::time::Instant::now(),
            multiplex,
            #[cfg(test)]
            local_owner: std::sync::OnceLock::new(),
        })
    }

    /// The profile home a request addresses (`?profile=` / body `profile`; empty = this server's).
    pub fn scoped_home(&self, profile: Option<&str>) -> Result<PathBuf, Response> {
        let p = profile.map(str::trim).unwrap_or("");
        if p.is_empty() || p == "current" {
            return Ok(self.home.clone());
        }
        let r = hermes_core::home::Resolver::process();
        let dir = if p == "default" {
            r.default_root()
        } else {
            r.profile_dir(p)
                .map_err(|e| auth::detail(400, &e.to_string()))?
        };
        if !dir.is_dir() {
            return Err(auth::detail(404, &format!("Profile '{p}' not found")));
        }
        if dir != self.home {
            // The lazy backstop: a cross-profile request is itself the activation.
            self.multiplex
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(dir)
    }

    /// `destructive_profile`: the home a destructive/privileged `route` acts on; an unnamed
    /// profile is refused (400) while several profiles are served.
    pub fn destructive_home(
        &self,
        profile: Option<&str>,
        route: &str,
    ) -> Result<PathBuf, Response> {
        if profile.is_none_or(|p| p.trim().is_empty())
            && self.multiplex.load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(auth::detail(
                400,
                &format!(
                    "{route} requires an explicit profile: this backend serves several profiles, so an unnamed target would act on the wrong profile's data."
                ),
            ));
        }
        self.scoped_home(profile)
    }

    /// The canonical client of `home`'s owner (started on demand).
    pub async fn owner(&self, home: &Path) -> Result<Arc<GatewayClient>, Response> {
        let mut m = self.owners.lock().await;
        if let Some(c) = m.get(home) {
            return Ok(c.clone());
        }
        let c = hermes_gateway::client::connect(home, true)
            .await
            .map(Arc::new)
            .map_err(|e| auth::detail(503, &e.to_string()))?;
        m.insert(home.to_path_buf(), c.clone());
        Ok(c)
    }

    /// One owner RPC (a dead connection is dropped and redialled once).
    pub async fn owner_rpc(
        &self,
        home: &Path,
        method: &str,
        params: Value,
    ) -> Result<Value, Response> {
        #[cfg(test)]
        if let Some(a) = self.local_owner.get() {
            let (viewer, _rx) =
                hermes_gateway::authority::Viewer::new("dashboard", vec!["session:control".into()]);
            let p = params.as_object().cloned().unwrap_or_default();
            return a
                .dispatch(&viewer, method, &p)
                .await
                .map_err(|e| rpc_failure(&e.message, &e.data));
        }
        for attempt in 0..2 {
            let c = self.owner(home).await?;
            match c.rpc(method, params.clone()).await {
                Ok(v) => return Ok(v),
                Err(hermes_gateway::client::ClientError::Rpc { reason, data, .. }) => {
                    return Err(rpc_failure(&reason, &data));
                }
                Err(e) if attempt == 1 => return Err(auth::detail(503, &e.to_string())),
                Err(_) => {
                    self.owners.lock().await.remove(home);
                }
            }
        }
        unreachable!("loop returns")
    }
}

/// `state.db` of `home`, read-only (`None` when absent).
pub fn ro_store(home: &Path) -> Option<hermes_state::Store> {
    let p = home.join("state.db");
    p.exists()
        .then(|| {
            hermes_state::Store::open(
                p,
                hermes_state::OpenOptions {
                    read_only: true,
                    ..Default::default()
                },
            )
            .ok()
        })
        .flatten()
}

/// Effective config of `home`.
pub fn load_config(home: &Path) -> hermes_core::Config {
    hermes_core::config::load(home)
        .map(|l| l.config)
        .unwrap_or_else(|_| hermes_core::Config {
            tree: hermes_core::config::defaults().clone(),
        })
}

async fn static_files(State(st): State<DashState>, headers: HeaderMap, req: Request) -> Response {
    let mut path = req.uri().path().to_string();
    if let Some(rest) = path.strip_prefix("/p/") {
        path = rest
            .split_once('/')
            .map_or("/".into(), |(_, t)| format!("/{t}"));
    }
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.split('/').any(|seg| seg == ".." || seg.is_empty()) && rel != "index.html" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let file = st.webui_dir.join(rel);
    let file = if file.is_file() {
        file
    } else {
        st.webui_dir.join("index.html")
    };
    let Ok(bytes) = std::fs::read(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    let ctype = match ext {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    let body = if ext == "html" {
        // Injected globals (ROUTES.md §1): prefix and auth-gate shape; never the session token.
        let p = auth::prefix(&headers);
        let script = format!(
            "<script>window.__HERMES_BASE_PATH__={};window.__HERMES_AUTH_REQUIRED__={};</script>",
            serde_json::to_string(&p)
                .unwrap_or_default()
                .replace("</", "<\\/"),
            st.auth.auth_required
        );
        let html = String::from_utf8_lossy(&bytes);
        match html.find("</head>") {
            Some(i) => format!("{}{script}{}", &html[..i], &html[i..]).into_bytes(),
            None => format!("{script}{html}").into_bytes(),
        }
    } else {
        bytes
    };
    let cache = if ext == "html" {
        "no-store"
    } else {
        "public, max-age=31536000, immutable"
    };
    (
        StatusCode::OK,
        [("content-type", ctype), ("cache-control", cache)],
        body,
    )
        .into_response()
}

async fn host_guard(State(st): State<DashState>, req: Request, next: Next) -> Response {
    // DNS-rebinding guard for the loopback token mode: only loopback Host names.
    if !st.auth.auth_required {
        let host = req
            .headers()
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let name = host.rsplit_once(':').map_or(host, |(h, p)| {
            if p.chars().all(|c| c.is_ascii_digit()) {
                h
            } else {
                host
            }
        });
        if !host.is_empty() && !crate::api::is_loopback(name) {
            return auth::detail(400, "Invalid Host header");
        }
    }
    let mut r = next.run(req).await;
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
    ] {
        if !r.headers().contains_key(k) {
            util::add_headers(r.headers_mut(), &[(k, v.to_string())]);
        }
    }
    r
}

/// The dashboard router.
pub fn router(st: DashState) -> Router {
    let api = Router::new()
        .route(
            "/api/health",
            get(|| async { json_response(200, json!({"status": "ok"}), &[]) }),
        )
        .route("/api/auth/providers", get(auth::providers))
        .route("/api/auth/me", get(auth::me))
        .route("/api/auth/ws-ticket", post(auth::ws_ticket))
        .route("/api/ws", get(ws::relay))
        .merge(routes::router())
        .merge(routes_sessions::router())
        .merge(routes_config::router())
        .merge(routes_ops::router())
        .layer(axum::extract::DefaultBodyLimit::max(
            util::MAX_REQUEST_BYTES,
        ));
    let app = Router::new()
        .route("/webapp/launch", get(auth::launch_page))
        .route("/webapp/window-session", post(auth::window_session))
        .route("/auth/password-login", post(auth::password_login))
        .route("/auth/logout", post(auth::logout))
        .merge(api)
        .fallback(static_files)
        .layer(middleware::from_fn_with_state(st.clone(), auth::gate));
    Router::new()
        .nest("/p/{profile}", app.clone())
        .merge(app)
        .layer(middleware::from_fn_with_state(st.clone(), host_guard))
        .with_state(st)
}

/// Write each leaf of `value` under the dotted `key` (comment-preserving `write_config_key`).
fn write_leaves(home: &Path, key: &str, value: &Value) -> Result<(), String> {
    match value {
        Value::Object(m) if !m.is_empty() => m
            .iter()
            .try_for_each(|(k, v)| write_leaves(home, &format!("{key}.{k}"), v)),
        other => hermes_core::config::write_config_key(home, key, Some(other.clone()))
            .map_err(|e| e.to_string()),
    }
}

/// Write each leaf of `data` as one dotted key (comment-preserving `write_config_key`).
pub fn set_config_keys(home: &Path, data: &serde_json::Map<String, Value>) -> Result<(), String> {
    data.iter().try_for_each(|(k, v)| write_leaves(home, k, v))
}

/// [`write_leaves`] with a 500 `{"detail"}` on failure.
pub(crate) fn set_config(home: &Path, key: &str, value: &Value) -> Result<(), Response> {
    write_leaves(home, key, value).map_err(|e| auth::detail(500, &e))
}

/// Query-string parameters.
pub(crate) type Q = Query<HashMap<String, String>>;

/// The JSON object body, else FastAPI's 422.
pub(crate) fn obj(b: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(b) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(json_response(
            422,
            json!({"detail": [{"msg": "Input should be a valid dictionary"}]}),
            &[],
        )),
    }
}

/// FastAPI's 422 for a missing body field.
pub(crate) fn missing() -> Response {
    json_response(422, json!({"detail": [{"msg": "Field required"}]}), &[])
}

/// The addressed profile home: body `profile`, else `?profile=`.
pub(crate) fn scoped(
    st: &DashInner,
    q: &HashMap<String, String>,
    b: Option<&serde_json::Map<String, Value>>,
) -> Result<PathBuf, Response> {
    st.scoped_home(
        b.and_then(|b| b.get("profile"))
            .and_then(Value::as_str)
            .or(q.get("profile").map(String::as_str)),
    )
}

/// `scoped` for a destructive/privileged route (`destructive_profile`).
pub(crate) fn destructive(
    st: &DashInner,
    q: &HashMap<String, String>,
    b: Option<&serde_json::Map<String, Value>>,
    route: &str,
) -> Result<PathBuf, Response> {
    st.destructive_home(
        b.and_then(|b| b.get("profile"))
            .and_then(Value::as_str)
            .or(q.get("profile").map(String::as_str)),
        route,
    )
}

/// `<home>/dashboard.json`: this host's running dashboard (for `--status` / `--stop`).
fn pid_file(home: &Path) -> PathBuf {
    home.join("dashboard.json")
}

// ponytail: a pid file instead of upstream's process-table scan; upgrade = scan cmdlines.
fn running_dashboard(home: &Path) -> Option<(i64, Value)> {
    let rec: Value = serde_json::from_slice(&std::fs::read(pid_file(home)).ok()?).ok()?;
    let pid = rec["pid"].as_i64()?;
    if hermes_gateway::status::pid_exists(pid) {
        Some((pid, rec))
    } else {
        let _ = std::fs::remove_file(pid_file(home));
        None
    }
}

fn status(home: &Path) -> ExitCode {
    match running_dashboard(home) {
        None => {
            println!("No hermes dashboard or serve processes running.");
            ExitCode::SUCCESS
        }
        Some((pid, rec)) => {
            println!("1 hermes dashboard/serve process(es) running:");
            println!(
                "    PID {pid} [dashboard]: {}",
                rec["command"].as_str().unwrap_or("hermes-rs dashboard")
            );
            ExitCode::from(1)
        }
    }
}

fn stop(home: &Path) -> ExitCode {
    match running_dashboard(home) {
        None => {
            println!("No hermes dashboard or serve processes running.");
            ExitCode::SUCCESS
        }
        Some((pid, _)) => match hermes_gateway::status::terminate_pid(pid, false, None) {
            Ok(()) => {
                println!("Stopped hermes dashboard (PID {pid}).");
                let _ = std::fs::remove_file(pid_file(home));
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("✗ Could not stop PID {pid}: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

fn refuse(msg: &str) -> ExitCode {
    eprintln!("✗ {msg}; nothing was changed.");
    ExitCode::from(EXIT_INVALID)
}

/// Read the password from `input` (`--password-stdin`): first line, `\n`/`\r\n` stripped.
pub fn read_password_line(input: &mut impl BufRead) -> Result<String, String> {
    let mut buf = Vec::new();
    std::io::Read::take(input, (MAX_PASSWORD_BYTES + 3) as u64)
        .read_until(b'\n', &mut buf)
        .map_err(|e| e.to_string())?;
    if buf.ends_with(b"\r\n") {
        buf.truncate(buf.len() - 2);
    } else if buf.ends_with(b"\n") {
        buf.pop();
    }
    if buf.len() > MAX_PASSWORD_BYTES {
        return Err(format!(
            "The password is longer than {MAX_PASSWORD_BYTES} bytes"
        ));
    }
    String::from_utf8(buf)
        .map_err(|_| "The password on standard input is not UTF-8 text".to_string())
}

/// `store_basic_auth`: write `dashboard.basic_auth.*`; true when a signing secret was created.
pub fn store_basic_auth(home: &Path, username: &str, password: &str) -> Result<bool, String> {
    let cfg = load_config(home);
    let created_secret = cfg
        .get_str("dashboard.basic_auth.secret")
        .is_none_or(|s| s.trim().is_empty());
    let mut basic = json!({"username": username, "password_hash": auth::hash_password(password), "password": ""});
    if created_secret {
        basic["secret"] = json!(hermes_core::token_urlsafe(32));
    }
    write_leaves(home, "dashboard.basic_auth", &basic)
        .map_err(|e| format!("Failed to write config.yaml: {e}"))?;
    Ok(created_secret)
}

fn password(home: &Path, username: Option<String>, password_stdin: bool) -> ExitCode {
    let cfg = load_config(home);
    let env_user = hermes_core::config::get_env_value(home, "HERMES_DASHBOARD_BASIC_AUTH_USERNAME")
        .filter(|s| !s.trim().is_empty());
    let username = username
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .or(env_user)
        .or_else(|| {
            cfg.get_str("dashboard.basic_auth.username")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "admin".into());
    if username.chars().any(char::is_whitespace) {
        eprintln!("✗ The username cannot contain spaces.");
        return ExitCode::from(EXIT_INVALID);
    }
    let pw = if password_stdin {
        if std::io::stdin().is_terminal() {
            return refuse(
                "--password-stdin reads a pipe or a file, and standard input is a terminal that would show the password: run without --password-stdin to type it at a hidden prompt",
            );
        }
        match read_password_line(&mut std::io::stdin().lock()) {
            Ok(p) => p,
            Err(e) => return refuse(&e),
        }
    } else {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            eprintln!(
                "✗ No terminal to ask for the password: pass --password-stdin and write it to standard input."
            );
            return ExitCode::from(EXIT_INVALID);
        }
        // `getpass`: the terminal does not echo the typed password.
        let ask = |prompt: &str| rpassword::prompt_password(prompt).ok();
        let (Some(a), Some(b)) = (ask("  Password: "), ask("  Confirm password: ")) else {
            eprintln!("\n  Cancelled.");
            return ExitCode::FAILURE;
        };
        if a != b {
            return refuse("Passwords don't match");
        }
        a
    };
    if pw.is_empty() {
        eprintln!("✗ Empty password; nothing was changed.");
        return ExitCode::from(EXIT_INVALID);
    }
    let created = match store_basic_auth(home, &username, &pw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("✗ {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut removed = Vec::new();
    for name in [
        "HERMES_DASHBOARD_BASIC_AUTH_USERNAME",
        "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD",
        "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH",
    ] {
        if hermes_core::dotenv::remove_env_value(home, name).unwrap_or(false) {
            removed.push(name);
        }
    }
    println!(
        "✓ Dashboard sign-in set for user '{username}' (config.yaml, dashboard.basic_auth: a password hash, never the password)."
    );
    if created {
        println!(
            "  Created a signing secret (dashboard.basic_auth.secret) so sign-ins survive a restart."
        );
    }
    if !removed.is_empty() {
        println!(
            "  Removed {} from .env: it overrode config.yaml.",
            removed.join(", ")
        );
    }
    println!(
        "  Sign-ins made with the old password end once a listener restarts with the new one. The same sign-in works on hermes dashboard / hermes serve and on the gateway's Webapp; it is asked for on a non-loopback address or a public URL, while a loopback-only listener opens without it."
    );
    if running_dashboard(home).is_some() {
        println!(
            "  hermes dashboard / hermes serve is running: restart it to use the new sign-in."
        );
    } else {
        println!("  A gateway or hermes dashboard / hermes serve started from now on uses it.");
    }
    ExitCode::SUCCESS
}

fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/C", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = std::process::Command::new(cmd.0)
        .args(cmd.1)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Start serving (the `Serve` command); returns the exit code.
pub async fn serve(opts: DashboardOptions) -> ExitCode {
    let home = opts.home.clone();
    let cfg = load_config(&home);
    if !cfg.webui_enabled() {
        eprintln!("{WEBUI_DISABLED}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = hermes_gateway::owner::check_python_owner(&home) {
        eprintln!("{}", e.message);
        return ExitCode::from(e.code as u8);
    }
    let version = env!("CARGO_PKG_VERSION");
    let dir = webui::webui_dir(&home, version);
    if let Err(e) = webui::ensure(&dir, webui::RELEASE_BASE, version).await {
        eprintln!("✗ Could not install the web UI: {e}");
        return ExitCode::FAILURE;
    }
    let public_url = cfg
        .get_str("dashboard.public_url")
        .unwrap_or("")
        .trim()
        .to_string();
    let public_remote = !public_url.is_empty()
        && !public_url
            .split("://")
            .nth(1)
            .and_then(|r| r.split(['/', ':']).next())
            .is_some_and(crate::api::is_loopback);
    let auth_required = !crate::api::is_loopback(&opts.host) || public_remote;
    let basic = auth::BasicAuth::from_config(&cfg);
    if auth_required && basic.is_none() {
        println!(
            "\n⚠ Dashboard authentication is required for this configuration ({}).",
            opts.host
        );
        println!(
            "  Non-loopback binds and configured external dashboard.public_url values require authentication (--insecure does not bypass this)."
        );
        println!(
            "  Set a username and password with `hermes-rs dashboard password`, then start again."
        );
        return ExitCode::FAILURE;
    }
    let listener = match tokio::net::TcpListener::bind((opts.host.as_str(), opts.port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: could not bind {}:{}: {e}", opts.host, opts.port);
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(opts.port);
    let st = DashInner::new(home.clone(), auth::Auth::new(auth_required, basic), dir);
    let rec = json!({"pid": std::process::id(), "host": opts.host, "port": port, "started_at": hermes_core::now(),
        "command": std::env::args().collect::<Vec<_>>().join(" ")});
    let _ = std::fs::write(pid_file(&home), rec.to_string());
    let shown = if opts.host == "0.0.0.0" || opts.host == "::" {
        "127.0.0.1"
    } else {
        opts.host.as_str()
    };
    let host_fmt = if shown.contains(':') {
        format!("[{shown}]")
    } else {
        shown.to_string()
    };
    let origin = format!("http://{host_fmt}:{port}");
    println!("  Hermes Web UI → {origin}");
    if auth_required {
        if !opts.no_open {
            open_browser(&format!("{origin}/"));
        }
    } else if let Some(ticket) = st.auth.mint_launch_ticket() {
        let link = format!("{origin}/webapp/launch#ticket={ticket}");
        if std::io::stdout().is_terminal() || opts.no_open {
            println!(
                "  Open Hermes with this one-use link (valid for {} seconds; run `hermes-rs dashboard` again for a new one):",
                auth::LAUNCH_TICKET_TTL.as_secs()
            );
            println!("  {link}");
        } else {
            println!(
                "  Run `hermes-rs dashboard` in a terminal on this computer for a one-use link that opens it."
            );
        }
        if !opts.no_open
            && let Some(t) = st.auth.mint_launch_ticket()
        {
            open_browser(&format!("{origin}/webapp/launch#ticket={t}"));
        }
    }
    let _ = std::io::stdout().flush();
    let app = router(st).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let r = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = hermes_gateway::runner::wait_for_signal().await;
        })
        .await;
    let _ = std::fs::remove_file(pid_file(&home));
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Async entry point for callers that already run a tokio runtime.
pub async fn run_dashboard_async(opts: DashboardOptions) -> ExitCode {
    match opts.command.clone() {
        DashboardCommand::Status => status(&opts.home),
        DashboardCommand::Stop => stop(&opts.home),
        DashboardCommand::Password {
            username,
            password_stdin,
        } => password(&opts.home, username, password_stdin),
        DashboardCommand::Serve => serve(opts).await,
    }
}

/// `hermes-rs dashboard …` (builds its own runtime).
pub fn run_dashboard(opts: DashboardOptions) -> ExitCode {
    match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(run_dashboard_async(opts)),
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    pub struct H {
        pub dir: tempfile::TempDir,
        pub st: DashState,
    }

    pub fn harness(auth_required: bool) -> H {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        hermes_core::home::ensure_hermes_home(&home).unwrap();
        let web = home.join("webui");
        std::fs::create_dir_all(web.join("assets")).unwrap();
        std::fs::write(
            web.join("index.html"),
            "<html><head></head><body>ui</body></html>",
        )
        .unwrap();
        std::fs::write(web.join("assets/app.js"), "console.log(1)").unwrap();
        let basic = auth_required.then(|| auth::BasicAuth {
            username: "admin".into(),
            password_hash: auth::hash_password("pw"),
            secret: "sec".into(),
            session_ttl: 3600,
            ..Default::default()
        });
        let st = DashInner::new(home, auth::Auth::new(auth_required, basic), web);
        H { dir, st }
    }

    impl H {
        pub fn home(&self) -> &Path {
            self.dir.path()
        }

        /// Stand an in-process owner (real authority over this home's `state.db`) behind
        /// `owner_rpc`.
        pub fn with_owner(self) -> Self {
            let home = self.home().to_path_buf();
            let store = Arc::new(
                hermes_state::Store::open(home.join("state.db"), Default::default()).unwrap(),
            );
            let factory: hermes_gateway::agent::AgentFactory =
                Arc::new(|_| Box::pin(async { Err("no agent".to_string()) }));
            let a = hermes_gateway::authority::Authority::new(
                hermes_gateway::authority::AuthorityOptions {
                    home,
                    profile_id: "default".into(),
                    instance_id: "dash-test".into(),
                    config: Arc::new(hermes_core::Config::default()),
                    store: Some(store),
                    factory,
                },
            );
            let _ = self.st.local_owner.set(a);
            self
        }

        pub async fn call(
            &self,
            method: &str,
            path: &str,
            body: Option<Value>,
            headers: &[(&str, &str)],
        ) -> (u16, HeaderMap, Vec<u8>) {
            let mut b = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:9119");
            if !headers.iter().any(|(k, _)| {
                k.eq_ignore_ascii_case(auth::SESSION_HEADER) || k.eq_ignore_ascii_case("cookie")
            }) {
                b = b.header(auth::SESSION_HEADER, self.st.auth.session_token.as_str());
            }
            for (k, v) in headers {
                b = b.header(*k, *v);
            }
            let body = match body {
                Some(v) => {
                    b = b.header("content-type", "application/json");
                    Body::from(serde_json::to_vec(&v).unwrap())
                }
                None => Body::empty(),
            };
            let r = router(self.st.clone())
                .oneshot(b.body(body).unwrap())
                .await
                .unwrap();
            let s = r.status().as_u16();
            let h = r.headers().clone();
            (
                s,
                h,
                axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
        }

        pub async fn json(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
            let (s, _, b) = self.call(method, path, body, &[]).await;
            (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
        }
    }
}

#[cfg(test)]
mod tests;
