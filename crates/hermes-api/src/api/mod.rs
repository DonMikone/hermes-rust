//! OpenAI-compatible API server (upstream `gateway/platforms/api_server*.py`): `/v1/*`, the
//! `/api/sessions*` client resource API and `/api/jobs*`, served by the owner process on top of
//! its session authority.

pub mod activity;
pub mod chat;
pub mod info;
pub mod jobs;
pub mod responses;
pub mod routing;
pub mod runs;
pub mod sessions;
pub mod turn;

use crate::util::{self, err_code, error_response, json_response};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use hermes_gateway::authority::Authority;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// `DEFAULT_HOST`.
pub const DEFAULT_HOST: &str = "127.0.0.1";
/// `DEFAULT_PORT`.
pub const DEFAULT_PORT: u16 = 8642;

/// Listener settings (`platforms.api_server` + env fallbacks + `gateway.api_server.*`).
#[derive(Clone, Debug)]
pub struct ApiServerConfig {
    pub host: String,
    pub port: u16,
    /// `extra.key` or `API_SERVER_KEY`.
    pub key: String,
    pub cors_origins: Vec<String>,
    /// Advertised `/v1/models` id.
    pub model_name: String,
    /// `gateway.api_server.max_concurrent_runs` (0 disables).
    pub max_concurrent_runs: usize,
    /// `extra.tool_progress_events` (`hermes.tool.progress` SSE frames; default on).
    pub tool_progress_events: bool,
    /// `extra.direct_model_requests`.
    pub direct_model_requests: bool,
    /// `extra.model_routes` (alias → route), in config order.
    pub model_routes: Vec<(String, routing::Route)>,
}

impl ApiServerConfig {
    /// Resolve from the profile's config and environment (`listen_address`, `__init__`).
    pub fn from_config(home: &std::path::Path, config: &hermes_core::Config) -> Self {
        let extra = config
            .get("platforms.api_server.extra")
            .cloned()
            .unwrap_or(Value::Null);
        let env = |k: &str| {
            std::env::var(k)
                .ok()
                .or_else(|| hermes_core::config::get_env_value(home, k))
        };
        let xs = |k: &str| {
            extra
                .get(k)
                .filter(|v| !v.is_null())
                .map(hermes_core::pyjson::py_str)
        };
        let host = xs("host")
            .or_else(|| env("API_SERVER_HOST"))
            .unwrap_or_else(|| DEFAULT_HOST.into());
        let port = xs("port")
            .or_else(|| env("API_SERVER_PORT"))
            .and_then(|p| p.trim().parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(DEFAULT_PORT);
        let key = xs("key")
            .or_else(|| env("API_SERVER_KEY"))
            .unwrap_or_default();
        let cors = match extra.get("cors_origins") {
            Some(Value::Array(a)) => a.iter().map(hermes_core::pyjson::py_str).collect(),
            Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
            _ => env("API_SERVER_CORS_ORIGINS")
                .map(|s| s.split(',').map(str::to_string).collect())
                .unwrap_or_else(Vec::new),
        };
        let cors_origins = cors
            .into_iter()
            .map(|s: String| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let explicit = xs("model_name")
            .or_else(|| env("API_SERVER_MODEL_NAME"))
            .unwrap_or_default();
        let profile = hermes_gateway::status::profile_label_for_home(home).unwrap_or_default();
        let model_name = if !explicit.trim().is_empty() {
            explicit.trim().to_string()
        } else if !profile.is_empty() && profile != "default" && profile != "custom" {
            profile
        } else {
            "hermes-agent".into()
        };
        let max_concurrent_runs = config
            .get_i64("gateway.api_server.max_concurrent_runs")
            .unwrap_or(10)
            .max(0) as usize;
        Self {
            host,
            port,
            key,
            cors_origins,
            model_name,
            max_concurrent_runs,
            tool_progress_events: util::coerce_bool(extra.get("tool_progress_events"), true),
            direct_model_requests: util::coerce_bool(extra.get("direct_model_requests"), false),
            model_routes: routing::parse_model_routes(extra.get("model_routes")),
        }
    }

    /// `_api_key_passes_startup_guard`: `Err(<upstream log line>)` when the key is unusable.
    pub fn startup_guard(&self) -> Result<(), String> {
        if self.key.is_empty() {
            return Err(format!(
                "[api_server] Refusing to start: API_SERVER_KEY is required for the API server, including loopback-only binds on {}.",
                self.host
            ));
        }
        if !util::has_usable_secret(&self.key, 16) {
            return Err(format!(
                "[api_server] Refusing to start: API_SERVER_KEY is a placeholder or too short (<16 chars). This endpoint dispatches terminal-capable agent work — a guessable key is remote code execution. Generate a strong secret (e.g. `openssl rand -hex 32`) and set API_SERVER_KEY before starting the API server on {}.",
                self.host
            ));
        }
        Ok(())
    }
}

/// Shared server state.
pub struct ApiInner {
    pub authority: Arc<Authority>,
    pub cfg: ApiServerConfig,
    pub home: PathBuf,
    inflight: AtomicUsize,
    pub draining: AtomicBool,
    pub runs: runs::RunRegistry,
    pub responses: responses::ResponseStore,
    pub cron: hermes_cron::CronStore,
    pub started_at: f64,
}

/// Handle passed to handlers.
pub type ApiState = Arc<ApiInner>;

/// One reserved agent-run slot; released on drop.
pub struct RunSlot(ApiState);

impl Drop for RunSlot {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ApiInner {
    /// Build the state (opens `response_store.db`).
    pub fn new(authority: Arc<Authority>, cfg: ApiServerConfig) -> ApiState {
        let home = authority.home.clone();
        Arc::new(ApiInner {
            responses: responses::ResponseStore::open(&home),
            cron: hermes_cron::CronStore::open(&home),
            authority,
            cfg,
            home,
            inflight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            runs: runs::RunRegistry::default(),
            started_at: hermes_core::now(),
        })
    }

    /// `_check_auth`: `None` when the bearer key matches.
    pub fn check_auth(&self, headers: &HeaderMap) -> Option<Response> {
        if self.cfg.key.is_empty() {
            return None;
        }
        let ok = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|t| hermes_core::secrets_match(t.trim(), &self.cfg.key));
        if ok {
            None
        } else {
            tracing::warn!("API server rejected invalid API key");
            Some(json_response(
                401,
                json!({"error": {"message": "Invalid gateway API key (API_SERVER_KEY)", "type": "gateway_auth_error", "code": "gateway_auth_failed"}}),
                &[],
            ))
        }
    }

    /// `_concurrency_limited_response` + reservation: a slot or the 429.
    pub fn reserve(self: &Arc<Self>) -> Result<RunSlot, Response> {
        let limit = self.cfg.max_concurrent_runs;
        let n = self.inflight.fetch_add(1, Ordering::SeqCst);
        if limit > 0 && n >= limit {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            return Err((
                [(axum::http::header::RETRY_AFTER, "1")],
                error_response(
                    &format!("Too many concurrent runs (max {limit})"),
                    429,
                    "rate_limit_error",
                    None,
                    Some("rate_limit_exceeded"),
                ),
            )
                .into_response());
        }
        Ok(RunSlot(self.clone()))
    }

    /// In-flight agent runs.
    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }

    /// `_draining_response`.
    pub fn draining_response(&self) -> Option<Response> {
        self.draining.load(Ordering::Relaxed).then(|| {
            (
                [(axum::http::header::RETRY_AFTER, "1")],
                err_code(
                    "Gateway is draining existing work; retry shortly.",
                    503,
                    "gateway_draining",
                ),
            )
                .into_response()
        })
    }

    /// `_parse_session_key_header`.
    pub fn session_key_header(&self, headers: &HeaderMap) -> Result<Option<String>, Response> {
        let raw = headers
            .get("x-hermes-session-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_string();
        if raw.is_empty() {
            return Ok(None);
        }
        if self.cfg.key.is_empty() {
            return Err(util::err(
                "X-Hermes-Session-Key requires API key authentication. Configure API_SERVER_KEY to enable this feature.",
                403,
            ));
        }
        if util::has_control(&raw) {
            return Err(util::invalid_request("Invalid session key"));
        }
        if raw.len() > util::MAX_SESSION_HEADER_LEN {
            return Err(util::invalid_request("Session key too long"));
        }
        Ok(Some(raw))
    }

    /// CORS headers for an allowed origin (`_cors_headers_for_origin`).
    pub fn cors_headers(&self, origin: &str) -> Vec<(&'static str, String)> {
        let base = |allow: String| {
            vec![
                (
                    "Access-Control-Allow-Methods",
                    "GET, POST, DELETE, OPTIONS".to_string(),
                ),
                (
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, Idempotency-Key, X-Hermes-Session-Id".to_string(),
                ),
                ("Access-Control-Allow-Origin", allow),
                ("Access-Control-Max-Age", "600".to_string()),
            ]
        };
        if origin.is_empty() || self.cfg.cors_origins.is_empty() {
            return Vec::new();
        }
        if self.cfg.cors_origins.iter().any(|o| o == "*") {
            return base("*".into());
        }
        if !self.cfg.cors_origins.iter().any(|o| o == origin) {
            return Vec::new();
        }
        let mut h = base(origin.to_string());
        h.push(("Vary", "Origin".into()));
        h
    }

    /// `_sse_headers`.
    pub fn sse_headers(
        &self,
        headers: &HeaderMap,
        extra: &[(&str, String)],
    ) -> Vec<(String, String)> {
        let mut h = vec![
            ("Content-Type".to_string(), "text/event-stream".to_string()),
            ("Cache-Control".into(), "no-cache".into()),
            ("X-Accel-Buffering".into(), "no".into()),
        ];
        let origin = headers
            .get("origin")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        h.extend(
            self.cors_headers(origin)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v)),
        );
        h.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        h
    }

    /// `_run_idempotency_scope`: `sha256(profile \0 expected key)`.
    pub fn idempotency_scope(&self) -> String {
        hermes_core::sha256_hex(
            format!("{}\0{}", self.authority.profile_id, self.cfg.key).as_bytes(),
        )
    }
}

/// Response header helper.
/// An SSE response from a frame stream.
pub fn sse_response(
    headers: Vec<(String, String)>,
    frames: impl futures::Stream<Item = String> + Send + 'static,
) -> Response {
    use futures::StreamExt;
    let body =
        Body::from_stream(frames.map(|f| Ok::<_, std::io::Error>(axum::body::Bytes::from(f))));
    let mut r = Response::new(body);
    let pairs: Vec<(&str, String)> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    util::add_headers(r.headers_mut(), &pairs);
    r
}

/// Parse a JSON body (`await request.json()`): `None` for invalid JSON.
pub fn parse_json(body: &[u8]) -> Option<Value> {
    serde_json::from_slice(body).ok()
}

/// `_read_json_body`.
pub fn read_json_object(body: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    match parse_json(body) {
        None => Err(util::err("Invalid JSON in request body", 400)),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err(util::err("Request body must be a JSON object", 400)),
    }
}

const SECURITY_HEADERS: [(&str, &str); 7] = [
    (
        "Content-Security-Policy",
        "default-src 'none'; frame-ancestors 'none'",
    ),
    (
        "Permissions-Policy",
        "camera=(), microphone=(), geolocation=()",
    ),
    (
        "Strict-Transport-Security",
        "max-age=31536000; includeSubDomains",
    ),
    ("X-Content-Type-Options", "nosniff"),
    ("X-Frame-Options", "DENY"),
    ("X-XSS-Protection", "0"),
    ("Referrer-Policy", "no-referrer"),
];

async fn outer_middleware(State(st): State<ApiState>, req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let allowed = origin.is_empty() || st.cfg.cors_origins.iter().any(|o| o == "*" || *o == origin);
    let mut resp = if !allowed {
        StatusCode::FORBIDDEN.into_response()
    } else if req.method() == Method::OPTIONS {
        let cors = st.cors_headers(&origin);
        if cors.is_empty() {
            StatusCode::FORBIDDEN.into_response()
        } else {
            let mut r = StatusCode::OK.into_response();
            util::add_headers(r.headers_mut(), &cors);
            r
        }
    } else {
        let too_large = matches!(*req.method(), Method::POST | Method::PUT | Method::PATCH)
            .then(|| req.headers().get("content-length"))
            .flatten()
            .map(|cl| {
                cl.to_str()
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
            });
        match too_large {
            Some(None) => err_code(
                "Invalid Content-Length header.",
                400,
                "invalid_content_length",
            ),
            Some(Some(n)) if n > util::MAX_REQUEST_BYTES => {
                err_code("Request body too large.", 413, "body_too_large")
            }
            _ => {
                let mut r = next.run(req).await;
                if r.status() == StatusCode::PAYLOAD_TOO_LARGE
                    && r.headers()
                        .get("content-type")
                        .is_none_or(|v| v != "application/json")
                {
                    r = err_code("Request body too large.", 413, "body_too_large");
                }
                let cors = st.cors_headers(&origin);
                if !r.headers().contains_key("access-control-allow-origin") {
                    util::add_headers(r.headers_mut(), &cors);
                }
                r
            }
        }
    };
    for (k, v) in SECURITY_HEADERS {
        if !resp.headers().contains_key(k) {
            util::add_headers(resp.headers_mut(), &[(k, v.to_string())]);
        }
    }
    resp
}

async fn profile_prefix(
    State(st): State<ApiState>,
    AxPath(params): AxPath<std::collections::HashMap<String, String>>,
    req: Request,
    next: Next,
) -> Response {
    let p = params.get("profile").map(String::as_str).unwrap_or("");
    let served =
        p == st.authority.profile_id || (p == "hermes" && st.authority.profile_id == "default");
    if !served {
        return json_response(
            404,
            json!({"error": "Unknown or unconfigured profile", "code": "profile_unknown"}),
            &[],
        );
    }
    next.run(req).await
}

fn routes(st: &ApiState) -> Router<ApiState> {
    Router::new()
        .route("/health", get(info::health))
        .route("/v1/health", get(info::health))
        .route("/health/detailed", get(info::health_detailed))
        .route("/v1/models", get(info::models))
        .route("/api/model/options", get(info::model_options))
        .route("/v1/capabilities", get(info::capabilities))
        .route("/v1/skills", get(info::skills))
        .route("/v1/toolsets", get(info::toolsets))
        .route("/api/sessions", get(sessions::list).post(sessions::create))
        .route(
            "/api/sessions/{session_id}",
            get(sessions::get_one)
                .patch(sessions::patch)
                .delete(sessions::delete),
        )
        .route(
            "/api/sessions/{session_id}/messages",
            get(sessions::messages),
        )
        .route(
            "/api/sessions/{session_id}/messages/{message_id}",
            get(sessions::message),
        )
        .route("/api/sessions/{session_id}/fork", post(sessions::fork))
        .route("/api/sessions/{session_id}/chat", post(sessions::chat))
        .route(
            "/api/sessions/{session_id}/chat/stream",
            post(sessions::chat_stream),
        )
        .route(
            "/api/sessions/{session_id}/model",
            post(sessions::model_lock),
        )
        .route("/v1/chat/completions", post(chat::chat_completions))
        .route("/v1/responses", post(responses::create))
        .route(
            "/v1/responses/{response_id}",
            get(responses::get_one).delete(responses::delete),
        )
        .route("/api/jobs", get(jobs::list).post(jobs::create))
        .route(
            "/api/jobs/{job_id}",
            get(jobs::get_one).patch(jobs::update).delete(jobs::delete),
        )
        .route("/api/jobs/{job_id}/pause", post(jobs::pause))
        .route("/api/jobs/{job_id}/resume", post(jobs::resume))
        .route("/api/jobs/{job_id}/run", post(jobs::run))
        .route("/v1/runs", post(runs::start))
        .route("/v1/runs/{run_id}", get(runs::status))
        .route("/v1/runs/{run_id}/events", get(runs::events))
        .route("/v1/runs/{run_id}/approval", post(runs::approval))
        .route("/v1/runs/{run_id}/clarify", post(runs::clarify))
        .route("/v1/runs/{run_id}/steer", post(runs::steer))
        .route(
            "/v1/runs/{run_id}/resolve-unknown",
            post(runs::resolve_unknown),
        )
        .route("/v1/runs/{run_id}/stop", post(runs::stop))
        .route("/api/activity", get(activity::snapshot))
        .route("/api/activity/stream", get(activity::stream))
        .route("/api/activity/interrupt", post(activity::interrupt))
        .route("/api/approvals", get(activity::approvals))
        .route("/api/approvals/{prompt_id}", post(activity::respond))
        .route("/api/pairing", get(activity::pairing))
        .route("/api/pairing/approve", post(activity::pairing_approve))
        .route("/api/pairing/revoke", post(activity::pairing_revoke))
        .route("/api/pairing/clear-pending", post(activity::pairing_clear))
        .layer(axum::extract::DefaultBodyLimit::max(
            util::MAX_REQUEST_BYTES,
        ))
        .with_state(st.clone())
}

/// The full router: native routes, their `/p/<profile>/` mirrors, and the middlewares.
pub fn router(st: ApiState) -> Router {
    let native = routes(&st);
    let mirrored =
        routes(&st).route_layer(middleware::from_fn_with_state(st.clone(), profile_prefix));
    Router::new()
        .nest("/p/{profile}", mirrored)
        .merge(native)
        .layer(middleware::from_fn_with_state(st.clone(), outer_middleware))
        .with_state(st)
}

/// Serve the API server for the owner's `authority` until the future is dropped. Refuses to start
/// (error, nothing bound) when the key fails the startup guard.
pub async fn serve_api(authority: Arc<Authority>, cfg: ApiServerConfig) -> std::io::Result<()> {
    if let Err(msg) = cfg.startup_guard() {
        tracing::error!("{msg}");
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            msg,
        ));
    }
    let addr = format!("{}:{}", cfg.host, cfg.port);
    // `_BIND_ATTEMPTS = 5`: EADDRINUSE retries while a restart's predecessor releases the port.
    let mut attempt = 0;
    let listener = loop {
        match tokio::net::TcpListener::bind(&addr).await {
            Ok(l) => break l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 4 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(200 * attempt)).await;
            }
            Err(e) => {
                tracing::error!(
                    "[api_server] Could not bind {}:{}: {e}. Set a different port in config.yaml: platforms.api_server.port",
                    cfg.host,
                    cfg.port
                );
                return Err(e);
            }
        }
    };
    if !is_loopback(&cfg.host)
        && authority
            .config
            .get_str("terminal.backend")
            .unwrap_or("local")
            .eq_ignore_ascii_case("local")
    {
        tracing::warn!(
            "[api_server] API server is network-accessible ({}) AND the terminal backend is 'local' (unsandboxed). Agent work dispatched through this endpoint runs as the host user with full terminal/file access. Strongly consider a sandboxed backend (terminal.backend: docker) and firewalling this port to trusted networks only.",
            cfg.host
        );
    }
    let st = ApiInner::new(authority, cfg);
    tracing::info!(
        "[api_server] API server listening on http://{}:{} (model: {})",
        st.cfg.host,
        st.cfg.port,
        st.cfg.model_name
    );
    let sweeper = runs::spawn_sweeper(st.clone());
    let r = axum::serve(listener, router(st)).await;
    sweeper.abort();
    r
}

/// Loopback-only bind address (`127.x`, `localhost`, `::1`).
pub fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod router_tests;
#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(key: &str) -> ApiServerConfig {
        ApiServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            key: key.into(),
            cors_origins: vec![],
            model_name: "hermes-agent".into(),
            max_concurrent_runs: 10,
            tool_progress_events: true,
            direct_model_requests: false,
            model_routes: vec![],
        }
    }

    #[test]
    fn startup_guard_refuses_missing_and_short_keys() {
        let e = cfg("").startup_guard().unwrap_err();
        assert!(e.contains("API_SERVER_KEY is required for the API server, including loopback-only binds on 127.0.0.1."));
        let e = cfg("short-key-123").startup_guard().unwrap_err();
        assert!(e.contains("placeholder or too short (<16 chars)"));
        assert!(cfg("changeme").startup_guard().is_err());
        assert!(cfg("0123456789abcdef").startup_guard().is_ok());
    }

    #[tokio::test]
    async fn serve_api_refuses_short_key_without_binding() {
        let t = testing::harness().await;
        let mut c = cfg("tooshort");
        c.port = 1; // would fail differently if it tried to bind
        let e = serve_api(t.authority.clone(), c).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    }

    /// Go `TestAPILoopbackAddresses`.
    #[test]
    fn api_loopback_addresses() {
        for (h, want) in [
            ("127.0.0.1", true),
            ("127.1.2.3", true),
            ("localhost", true),
            ("LocalHost", true),
            ("[::1]", true),
            ("::1", true),
            ("0.0.0.0", false),
            ("::", false),
            ("", false),
            ("192.168.1.10", false),
            ("example.com", false),
        ] {
            assert_eq!(is_loopback(h), want, "{h}");
        }
    }
}
