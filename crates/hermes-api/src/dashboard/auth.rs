//! Dashboard authentication (upstream `hermes_cli/web_server.py` token gate,
//! `web_routers/webapp.py` launch/window tickets, `dashboard_auth/*` gated cookie sessions and the
//! bundled `basic` password provider): loopback binds use a per-process session token handed to
//! the browser through a one-use launch link; other binds require a `dashboard.basic_auth` login.

use crate::util::{self, json_response, ok_or_return};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use hmac::{KeyInit, Mac};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `LAUNCH_TICKET_TTL_SECONDS`.
pub const LAUNCH_TICKET_TTL: Duration = Duration::from_secs(60);
/// `ws_tickets.TTL_SECONDS`.
pub const WS_TICKET_TTL_SECONDS: u64 = 30;
const MAX_WINDOW_TICKETS: usize = 128;
/// Session-token header.
pub const SESSION_HEADER: &str = "x-hermes-session-token";
/// `SESSION_AT_COOKIE`.
pub const SESSION_COOKIE: &str = "hermes_session_at";
/// `PUBLIC_API_PATHS` (the subset this backend serves).
pub const PUBLIC_API_PATHS: [&str; 5] = [
    "/api/health",
    "/api/status",
    "/api/config/defaults",
    "/api/config/schema",
    "/api/model/info",
];
const SCRYPT_LOG_N: u8 = 14;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const DEFAULT_SESSION_TTL: u64 = 12 * 3600;

type HmacSha256 = hmac::Hmac<sha2::Sha256>;

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

fn b64url() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// `hash_password`: `scrypt$n$r$p$<salt_b64>$<dk_b64>`.
pub fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("os randomness");
    let params =
        scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P).expect("valid scrypt params");
    let mut dk = [0u8; 32];
    scrypt::scrypt(password.as_bytes(), &salt, &params, &mut dk).expect("scrypt output length");
    format!(
        "scrypt${}${SCRYPT_R}${SCRYPT_P}${}${}",
        1u64 << SCRYPT_LOG_N,
        b64().encode(salt),
        b64().encode(dk)
    )
}

/// Verify against an upstream-format hash (`_parse_password_hash` + constant-time compare).
pub fn verify_password(encoded: &str, password: &str) -> bool {
    let parts: Vec<&str> = encoded.split('$').collect();
    let [scheme, n, r, p, salt, dk] = parts[..] else {
        return false;
    };
    let (Ok(n), Ok(r), Ok(p), Ok(salt), Ok(dk)) = (
        n.parse::<u64>(),
        r.parse::<u32>(),
        p.parse::<u32>(),
        b64().decode(salt),
        b64().decode(dk),
    ) else {
        return false;
    };
    if scheme != "scrypt" || n <= 1 || n & (n - 1) != 0 || r == 0 || p == 0 || dk.is_empty() {
        return false;
    }
    let Ok(params) = scrypt::Params::new(n.trailing_zeros() as u8, r, p) else {
        return false;
    };
    let mut out = vec![0u8; dk.len()];
    if scrypt::scrypt(password.as_bytes(), &salt, &params, &mut out).is_err() {
        return false;
    }
    out.iter().zip(&dk).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

/// `dashboard.basic_auth` (env `HERMES_DASHBOARD_BASIC_AUTH_*` wins when non-empty).
#[derive(Clone, Debug, Default)]
pub struct BasicAuth {
    pub username: String,
    pub password_hash: String,
    pub password: String,
    pub secret: String,
    pub session_ttl: u64,
}

impl BasicAuth {
    /// Read the provider settings; `None` when no credential is configured.
    pub fn from_config(config: &hermes_core::Config) -> Option<Self> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let cfg = |k: &str| {
            config
                .get(&format!("dashboard.basic_auth.{k}"))
                .filter(|v| !v.is_null())
                .map(hermes_core::pyjson::py_str)
                .unwrap_or_default()
        };
        let username =
            env("HERMES_DASHBOARD_BASIC_AUTH_USERNAME").unwrap_or_else(|| cfg("username"));
        let password_hash = env("HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH")
            .unwrap_or_else(|| cfg("password_hash"));
        let password =
            env("HERMES_DASHBOARD_BASIC_AUTH_PASSWORD").unwrap_or_else(|| cfg("password"));
        if username.trim().is_empty() || (password_hash.is_empty() && password.is_empty()) {
            return None;
        }
        let secret = Some(cfg("secret"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| hermes_core::token_urlsafe(32));
        let session_ttl = config
            .get_i64("dashboard.basic_auth.session_ttl_seconds")
            .filter(|n| *n > 0)
            .map_or(DEFAULT_SESSION_TTL, |n| n as u64);
        Some(Self {
            username: username.trim().to_string(),
            password_hash,
            password,
            secret,
            session_ttl,
        })
    }

    /// Check a login (always hashes, so an unknown user costs the same).
    pub fn check(&self, username: &str, password: &str) -> bool {
        let user_ok = hermes_core::secrets_match(username, &self.username);
        let pw_ok = if !self.password_hash.is_empty() {
            verify_password(&self.password_hash, password)
        } else {
            let _ = verify_password(&hash_password("x"), "y");
            hermes_core::secrets_match(password, &self.password)
        };
        user_ok && pw_ok
    }

    fn mac(&self, payload: &[u8]) -> HmacSha256 {
        let mut m = HmacSha256::new_from_slice(self.secret.as_bytes()).expect("hmac key");
        m.update(payload);
        m
    }

    /// A signed session token for `user` valid for `session_ttl`.
    pub fn mint_session(&self, user: &str, now: u64) -> String {
        let payload = serde_json::to_vec(&json!({"u": user, "exp": now + self.session_ttl}))
            .unwrap_or_default();
        let sig = self.mac(&payload).finalize().into_bytes();
        format!("{}.{}", b64url().encode(&payload), b64url().encode(sig))
    }

    /// `Ok((user, expires_at))`, `Err("unauthenticated"|"invalid_or_expired_session")`.
    pub fn verify_session(&self, token: &str, now: u64) -> Result<(String, u64), &'static str> {
        let (p, s) = token.split_once('.').ok_or("invalid_or_expired_session")?;
        let payload = b64url()
            .decode(p)
            .map_err(|_| "invalid_or_expired_session")?;
        let sig = b64url()
            .decode(s)
            .map_err(|_| "invalid_or_expired_session")?;
        self.mac(&payload)
            .verify_slice(&sig)
            .map_err(|_| "invalid_or_expired_session")?;
        let v: Value =
            serde_json::from_slice(&payload).map_err(|_| "invalid_or_expired_session")?;
        let exp = v["exp"].as_u64().unwrap_or(0);
        if exp <= now {
            return Err("invalid_or_expired_session");
        }
        Ok((v["u"].as_str().unwrap_or("").to_string(), exp))
    }
}

/// Live auth state of one dashboard process.
pub struct Auth {
    /// Loopback bind: session-token mode. Otherwise the gated cookie mode.
    pub auth_required: bool,
    pub session_token: String,
    pub basic: Option<BasicAuth>,
    tickets: Mutex<HashMap<String, Instant>>,
    ws_tickets: Mutex<HashMap<String, Instant>>,
    pub(super) logins: Mutex<HashMap<String, Vec<Instant>>>,
    ttl: Duration,
}

impl Auth {
    /// New state; `HERMES_DASHBOARD_SESSION_TOKEN` provisions the token.
    pub fn new(auth_required: bool, basic: Option<BasicAuth>) -> Self {
        let session_token = std::env::var("HERMES_DASHBOARD_SESSION_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| hermes_core::token_urlsafe(32));
        Self {
            auth_required,
            session_token,
            basic,
            tickets: Mutex::new(HashMap::new()),
            ws_tickets: Mutex::new(HashMap::new()),
            logins: Mutex::new(HashMap::new()),
            ttl: LAUNCH_TICKET_TTL,
        }
    }

    /// Override the launch-ticket TTL (tests).
    pub fn with_ticket_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// `_mint_handoff_ticket`: a one-use 43-char ticket (`None` past 128 pending).
    pub fn mint_launch_ticket(&self) -> Option<String> {
        let now = Instant::now();
        let mut t = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        t.retain(|_, exp| *exp > now);
        if t.len() >= MAX_WINDOW_TICKETS {
            return None;
        }
        let ticket = hermes_core::token_urlsafe(32);
        t.insert(ticket.clone(), now + self.ttl);
        Some(ticket)
    }

    /// Spend a launch ticket: the session token, or `None` when expired/used/unknown.
    pub fn redeem_launch_ticket(&self, ticket: &str) -> Option<String> {
        let exp = self
            .tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(ticket)?;
        (exp > Instant::now()).then(|| self.session_token.clone())
    }

    /// `/api/auth/ws-ticket`.
    pub fn mint_ws_ticket(&self) -> String {
        let t = hermes_core::token_urlsafe(32);
        let now = Instant::now();
        let mut m = self.ws_tickets.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, exp| *exp > now);
        m.insert(t.clone(), now + Duration::from_secs(WS_TICKET_TTL_SECONDS));
        t
    }

    /// Spend a WS ticket.
    pub fn redeem_ws_ticket(&self, t: &str) -> bool {
        self.ws_tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(t)
            .is_some_and(|exp| exp > Instant::now())
    }

    /// `_has_valid_session_token`.
    pub fn has_valid_token(&self, headers: &HeaderMap) -> bool {
        let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("");
        let tok = h(SESSION_HEADER);
        (!tok.is_empty() && hermes_core::secrets_match(tok, &self.session_token))
            || hermes_core::secrets_match(
                h("authorization"),
                &format!("Bearer {}", self.session_token),
            )
    }

    /// The gated session cookie's verdict.
    pub fn cookie_session(&self, headers: &HeaderMap) -> Result<(String, u64), &'static str> {
        let basic = self.basic.as_ref().ok_or("unauthenticated")?;
        let cookie = cookie(headers, SESSION_COOKIE).ok_or("unauthenticated")?;
        basic.verify_session(&cookie, now_secs())
    }

    /// Ten attempts per minute per peer (`_password_rate_limited`, routes.py:527-551): a
    /// refused attempt is not recorded; at 4096 buckets expired ones are pruned, then the
    /// least recently touched is evicted.
    pub(super) fn rate_limited(&self, ip: &str) -> bool {
        const MAX_BUCKETS: usize = 4096;
        let window = Duration::from_secs(60);
        let now = Instant::now();
        let key = if ip.is_empty() { "_unknown_" } else { ip };
        let mut m = self.logins.lock().unwrap_or_else(|e| e.into_inner());
        if !m.contains_key(key) && m.len() >= MAX_BUCKETS {
            m.retain(|_, v| {
                v.retain(|t| now.duration_since(*t) < window);
                !v.is_empty()
            });
            while m.len() >= MAX_BUCKETS {
                let Some(lru) = m
                    .iter()
                    .min_by_key(|(_, v)| v.last().copied())
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                m.remove(&lru);
            }
        }
        let v = m.entry(key.to_string()).or_default();
        v.retain(|t| now.duration_since(*t) < window);
        if v.len() >= 10 {
            return true;
        }
        v.push(now);
        false
    }
}

/// `_browser_says_other_page` (middleware.py:107-112).
fn browser_says_other_page(headers: &HeaderMap) -> bool {
    headers
        .get_all("sec-fetch-site")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| matches!(v.trim().to_lowercase().as_str(), "same-site" | "cross-site"))
}

fn now_secs() -> u64 {
    hermes_core::now() as u64
}

/// One cookie value.
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// `{"detail": …}` error.
pub fn detail(status: u16, msg: &str) -> Response {
    json_response(status, json!({"detail": msg}), &[])
}

/// `X-Forwarded-Prefix` normalised (`_normalise_prefix`).
pub fn prefix(headers: &HeaderMap) -> String {
    let raw = headers
        .get("x-forwarded-prefix")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .trim_end_matches('/');
    if raw.is_empty() || raw.contains("..") || !raw.starts_with('/') {
        return String::new();
    }
    raw.to_string()
}

/// The auth gate: public paths pass; `/api/*` needs the token (loopback) or a session cookie.
pub async fn gate(State(st): State<super::DashState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let path = path
        .strip_prefix("/p/")
        .and_then(|rest| rest.split_once('/').map(|(_, t)| format!("/{t}")))
        .unwrap_or(path);
    let gated = path.starts_with("/api/")
        && path != "/api/ws"
        && !PUBLIC_API_PATHS.contains(&path.as_str());
    if !gated || path == "/api/auth/me" || path == "/api/auth/providers" {
        return next.run(req).await;
    }
    let a = &st.auth;
    if !a.auth_required {
        if a.has_valid_token(req.headers()) {
            return next.run(req).await;
        }
        return detail(401, "Unauthorized");
    }
    // `_cookie_write_refusal` (middleware.py:281-297): a cookie write the browser itself says
    // another page made (`Sec-Fetch-Site: same-site|cross-site`) is refused.
    if !matches!(
        *req.method(),
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    ) && cookie(req.headers(), SESSION_COOKIE).is_some()
        && browser_says_other_page(req.headers())
    {
        return detail(
            403,
            "Cookie-authenticated writes must come from this dashboard's own page.",
        );
    }
    match a.cookie_session(req.headers()) {
        Ok(_) => next.run(req).await,
        Err(reason) => {
            let p = prefix(req.headers());
            json_response(
                401,
                json!({"error": if reason == "invalid_or_expired_session" { "session_expired" } else { "unauthenticated" },
                    "detail": "Unauthorized", "reason": reason, "login_url": format!("{p}/login")}),
                &[],
            )
        }
    }
}

/// The credential-free launch page script (`_LAUNCH_SCRIPT`).
const LAUNCH_SCRIPT: &str = r#"
const basePath = __BASE_PATH__;
const params = new URLSearchParams(location.hash.slice(1));
history.replaceState(null, '', location.pathname);
const ticket = params.get('ticket') || '';
const show = message => { document.getElementById('status').textContent = message; };
const fail = () => show('This launch link was already used or has expired. Run __COMMAND__ again for a new one.');
if (!/^[A-Za-z0-9_-]{43}$/.test(ticket)) {
  fail();
} else {
  fetch(`${basePath}/webapp/window-session`, {
    method: 'POST', credentials: 'same-origin', headers: {'X-Hermes-Window-Ticket': ticket}
  }).then(response => response.ok ? response.json() : Promise.reject()).then(({token}) => {
    // Any value the backend accepts: a provisioned token (HERMES_DASHBOARD_SESSION_TOKEN) has no fixed form.
    if (typeof token !== 'string' || !token) throw new Error();
    try {
      sessionStorage.setItem(`hermes.webapp.session.v1:${JSON.stringify([location.origin, basePath])}`, token);
    } catch {
      show('This browser does not let Hermes keep its sign-in in this tab. Allow site data for this '
        + 'address, then run __COMMAND__ again.');
      return;
    }
    const target = new URL(`${basePath}/`, location.origin);
    target.search = params.get('query') || '';
    location.replace(target.href);
  }).catch(fail);
}
"#;

/// GET /webapp/launch.
pub async fn launch_page(State(st): State<super::DashState>, headers: HeaderMap) -> Response {
    if st.auth.auth_required {
        return detail(404, "Private Webapp window handoff is unavailable");
    }
    let p = prefix(&headers);
    let nonce = hermes_core::token_urlsafe(16);
    let base = serde_json::to_string(&p)
        .unwrap_or_default()
        .replace("</", "<\\/");
    let script = LAUNCH_SCRIPT
        .replace("__COMMAND__", "hermes-rs dashboard")
        .replace("__BASE_PATH__", &base);
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Opening Hermes</title><p id=\"status\">Opening Hermes…</p><script nonce=\"{nonce}\">{script}</script>"
    );
    let mut r = (
        StatusCode::OK,
        [("content-type", "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    util::add_headers(
        r.headers_mut(),
        &[
            ("Cache-Control", "no-store".into()),
            ("Referrer-Policy", "no-referrer".into()),
            (
                "Content-Security-Policy",
                format!(
                    "default-src 'none'; script-src 'nonce-{nonce}'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
                ),
            ),
        ],
    );
    r
}

fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = rest.split('/').next()?.to_lowercase();
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// POST /webapp/window-session.
pub async fn window_session(State(st): State<super::DashState>, headers: HeaderMap) -> Response {
    if st.auth.auth_required {
        return detail(404, "Private Webapp window handoff is unavailable");
    }
    let origins: Vec<&str> = headers
        .get_all("origin")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let target = origin_of(&format!("http://{host}"));
    let origin = (origins.len() == 1)
        .then(|| origin_of(origins[0]))
        .flatten();
    if origin.is_none() || origin != target {
        return detail(403, "Webapp window handoff requires a same-origin request");
    }
    let ticket = headers
        .get("x-hermes-window-ticket")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match st.auth.redeem_launch_ticket(ticket) {
        Some(token) => json_response(
            200,
            json!({"token": token}),
            &[("Cache-Control", "no-store".into())],
        ),
        None => detail(
            403,
            "Webapp window link expired or was already used; open a new window",
        ),
    }
}

/// GET /api/auth/providers.
pub async fn providers(State(st): State<super::DashState>) -> Response {
    if st.auth.basic.is_none() {
        return detail(503, "No dashboard auth providers are registered");
    }
    json_response(
        200,
        json!({"providers": [{"name": "basic", "display_name": "Username & Password", "supports_password": true}]}),
        &[],
    )
}

/// POST /auth/password-login.
pub async fn password_login(
    State(st): State<super::DashState>,
    ext: axum::http::Extensions,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // The connection peer, never client-supplied X-Forwarded-For (request_utils.py:20-27).
    let ip = ext
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip().to_string())
        .unwrap_or_default();
    if st.auth.rate_limited(&ip) {
        return detail(429, "Too many login attempts. Try again shortly.");
    }
    let b = ok_or_return!(super::obj(&body));
    let field = |k: &str| b.get(k).and_then(Value::as_str);
    let (Some(provider), Some(username), Some(password)) =
        (field("provider"), field("username"), field("password"))
    else {
        return super::missing();
    };
    let Some(basic) = st.auth.basic.as_ref().filter(|_| provider == "basic") else {
        return detail(404, "Unknown provider");
    };
    if !basic.check(username, password) {
        return detail(401, "Invalid credentials");
    }
    let next = field("next")
        .filter(|n| n.starts_with('/') && !n.starts_with("//"))
        .unwrap_or("/");
    let p = prefix(&headers);
    let token = basic.mint_session(&basic.username, now_secs());
    let mut r = json_response(200, json!({"ok": true, "next": format!("{p}{next}")}), &[]);
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        == Some("https");
    util::add_headers(
        r.headers_mut(),
        &[(
            "Set-Cookie",
            format!(
                "{SESSION_COOKIE}={token}; Path={}; HttpOnly; SameSite=Lax; Max-Age={}{}",
                if p.is_empty() { "/" } else { &p },
                basic.session_ttl,
                if secure { "; Secure" } else { "" }
            ),
        )],
    );
    r
}

/// POST /auth/logout.
pub async fn logout(headers: HeaderMap) -> Response {
    let p = prefix(&headers);
    let mut r = Response::builder()
        .status(302)
        .header("location", format!("{p}/login"))
        .body(Body::empty())
        .unwrap_or_default();
    util::add_headers(
        r.headers_mut(),
        &[(
            "Set-Cookie",
            format!(
                "{SESSION_COOKIE}=; Path={}; Max-Age=0",
                if p.is_empty() { "/" } else { &p }
            ),
        )],
    );
    r
}

/// GET /api/auth/me.
pub async fn me(State(st): State<super::DashState>, headers: HeaderMap) -> Response {
    if !st.auth.auth_required {
        if !st.auth.has_valid_token(&headers) {
            return detail(401, "Unauthorized");
        }
        return json_response(
            200,
            json!({"user_id": "local", "email": "", "display_name": "Local", "org_id": "", "provider": "loopback", "expires_at": 0}),
            &[],
        );
    }
    match st.auth.cookie_session(&headers) {
        Ok((user, exp)) => json_response(
            200,
            json!({"user_id": user, "email": "", "display_name": user, "org_id": "", "provider": "basic", "expires_at": exp}),
            &[],
        ),
        Err(_) => detail(401, "Unauthorized"),
    }
}

/// POST /api/auth/ws-ticket.
pub async fn ws_ticket(State(st): State<super::DashState>, headers: HeaderMap) -> Response {
    if !st.auth.auth_required || st.auth.cookie_session(&headers).is_err() {
        return detail(401, "Unauthorized");
    }
    json_response(
        200,
        json!({"ticket": st.auth.mint_ws_ticket(), "ttl_seconds": WS_TICKET_TTL_SECONDS}),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrypt_hash_round_trip_and_upstream_format() {
        let h = hash_password("pw");
        let parts: Vec<&str> = h.split('$').collect();
        assert_eq!(parts[..4], ["scrypt", "16384", "8", "1"]);
        assert!(verify_password(&h, "pw"));
        assert!(!verify_password(&h, "nope"));
        assert!(!verify_password("scrypt$3$8$1$AA==$AA==", "pw"));
        assert!(!verify_password("bcrypt$x", "pw"));
    }

    /// `hashlib.scrypt(b"secret", salt=bytes(range(16)), n=16384, r=8, p=1, dklen=32)` from the pinned venv.
    #[test]
    fn verifies_python_hash() {
        let h = "scrypt$16384$8$1$AAECAwQFBgcICQoLDA0ODw==$lUTkiXnaPIlt+39/W8AV+zIOgQ+DcviNZtmSHaWiqmU=";
        assert!(verify_password(h, "secret"));
        assert!(!verify_password(h, "Secret"));
    }

    #[test]
    fn launch_ticket_is_one_use_and_expires() {
        let a = Auth::new(false, None).with_ticket_ttl(Duration::from_millis(30));
        let t = a.mint_launch_ticket().unwrap();
        assert_eq!(t.len(), 43);
        assert_eq!(a.redeem_launch_ticket(&t), Some(a.session_token.clone()));
        assert_eq!(a.redeem_launch_ticket(&t), None, "one use");
        let t2 = a.mint_launch_ticket().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(a.redeem_launch_ticket(&t2), None, "expired");
    }

    #[test]
    fn launch_ticket_cap() {
        let a = Auth::new(false, None);
        for _ in 0..MAX_WINDOW_TICKETS {
            assert!(a.mint_launch_ticket().is_some());
        }
        assert!(a.mint_launch_ticket().is_none());
    }

    #[test]
    fn session_cookie_sign_verify_expire() {
        let b = BasicAuth {
            username: "admin".into(),
            password_hash: hash_password("pw"),
            secret: "s".into(),
            session_ttl: 10,
            ..Default::default()
        };
        let t = b.mint_session("admin", 100);
        assert_eq!(b.verify_session(&t, 105), Ok(("admin".into(), 110)));
        assert!(b.verify_session(&t, 111).is_err());
        let forged = format!("{}x", t);
        assert!(b.verify_session(&forged, 105).is_err());
        assert!(b.check("admin", "pw"));
        assert!(!b.check("root", "pw"));
    }

    #[test]
    fn token_header_and_bearer() {
        let a = Auth::new(false, None);
        let mut h = HeaderMap::new();
        assert!(!a.has_valid_token(&h));
        h.insert(SESSION_HEADER, a.session_token.parse().unwrap());
        assert!(a.has_valid_token(&h));
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            format!("Bearer {}", a.session_token).parse().unwrap(),
        );
        assert!(a.has_valid_token(&h));
    }
}
