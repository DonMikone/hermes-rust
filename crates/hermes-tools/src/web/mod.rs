//! `web_search` / `web_extract` (`tools/web_tools*.py`, `tools/web_result_cache.py`,
//! `tools/website_policy.py`, `utils/url_safety.py`): backend selection, SSRF + website-policy
//! gates, search memo, extract disk cache, keyless rescue and the truncate-and-store pipeline.

mod cascade;
pub mod providers;

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::registry::{tool_error, tool_fail};
use crate::spec::{ToolCtx, ToolResult};
use hermes_core::pyjson;
use providers::{Provider, env, web_cfg, web_cfg_str};

pub const DEFAULT_EXTRACT_CHAR_LIMIT: usize = 15_000;
const MAX_STORED_TEXT_CHARS: usize = 2_000_000;
const LIMIT_BUCKETS: [i64; 4] = [10, 20, 50, 100];
const INDEX_MAX_ENTRIES: usize = 500;
const NO_RESULT_ERROR: &str = "Extract backend returned no result for this URL";
const EXTRACT_BACKENDS_HINT: &str = "firecrawl, tavily, keenable, exa, or parallel.";
const SSRF_BLOCKED: &str = "Blocked: URL targets a private or internal network address";

fn dumps2(v: &Value) -> String {
    pyjson::dumps(v, pyjson::Style::UNICODE.indent(2))
}

// ------------------------------------------------------------------ backend selection

fn has_env(ctx: &ToolCtx, n: &str) -> bool {
    !env(ctx, n).is_empty()
}

/// `_autodetect_backend` (managed gateway, ddgs and plugin providers are out).
fn autodetect(ctx: &ToolCtx) -> Option<&'static str> {
    [
        ("tavily", has_env(ctx, "TAVILY_API_KEY")),
        ("perplexity", has_env(ctx, "PERPLEXITY_API_KEY")),
        ("exa", has_env(ctx, "EXA_API_KEY")),
        ("parallel", has_env(ctx, "PARALLEL_API_KEY")),
        ("keenable", has_env(ctx, "KEENABLE_API_KEY")),
        (
            "firecrawl",
            has_env(ctx, "FIRECRAWL_API_KEY") || has_env(ctx, "FIRECRAWL_API_URL"),
        ),
        // Rust-only (ADR 0008): every API key comes before SearXNG.
        ("brave-free", has_env(ctx, "BRAVE_SEARCH_API_KEY")),
        ("searxng", has_env(ctx, "SEARXNG_URL")),
    ]
    .into_iter()
    .find(|(_, a)| *a)
    .map(|(b, _)| b)
}

/// `_keyless_backend`.
fn keyless_backend(ctx: &ToolCtx) -> Option<&'static str> {
    if !providers::keyless_enabled(ctx) {
        return None;
    }
    let start = providers::ring_cursor() % 4;
    let ring = providers::KEYLESS_RING;
    ring[start..]
        .iter()
        .chain(&ring[..start])
        .find(|p| p.is_keyless_available(ctx))
        .map(|p| p.name())
}

/// `_get_backend`.
fn get_backend(ctx: &ToolCtx) -> String {
    let c = web_cfg_str(ctx, "backend");
    if !c.is_empty() {
        return if c == "nous" { "firecrawl".into() } else { c };
    }
    autodetect(ctx)
        .or_else(|| keyless_backend(ctx))
        .unwrap_or("firecrawl")
        .to_owned()
}

fn search_backend(ctx: &ToolCtx) -> String {
    let pin = web_cfg_str(ctx, "search_backend");
    if !pin.is_empty() && pin != "nous" {
        return pin;
    }
    get_backend(ctx)
}

/// Nothing is chosen or configured: `web_search` asks the free cascade.
fn uses_cascade(ctx: &ToolCtx) -> bool {
    matches!(web_cfg_str(ctx, "search_backend").as_str(), "" | "nous")
        && web_cfg_str(ctx, "backend").is_empty()
        && autodetect(ctx).is_none()
        && providers::keyless_enabled(ctx)
}

fn extract_backend(ctx: &ToolCtx) -> String {
    let pin = web_cfg_str(ctx, "extract_backend");
    if pin == "nous" {
        return "firecrawl".into();
    }
    if pin.is_empty() {
        get_backend(ctx)
    } else {
        pin
    }
}

fn selection_exists(ctx: &ToolCtx) -> bool {
    ["backend", "search_backend", "extract_backend"]
        .iter()
        .any(|k| !web_cfg_str(ctx, k).is_empty())
}

fn strict_selection_error(cap: &str, backend: &str) -> String {
    format!(
        "web is configured to use '{backend}' (set via hermes tools), but no registered web {cap} provider has that name. Run 'hermes tools' to change it."
    )
}

/// `agent.web_search_registry._resolve` for the availability walk.
fn active_provider(ctx: &ToolCtx, cap: &str) -> Option<Provider> {
    let configured = {
        let c = web_cfg_str(ctx, &format!("{cap}_backend"));
        let c = if c.is_empty() {
            web_cfg_str(ctx, "backend")
        } else {
            c
        };
        if c == "nous" {
            Some(if cap == "search" {
                "perplexity".to_owned()
            } else {
                "firecrawl".to_owned()
            })
        } else {
            Some(c).filter(|c| !c.is_empty())
        }
    };
    let capable = |p: &Provider| cap == "search" || p.supports_extract();
    if let Some(p) = configured
        .as_deref()
        .and_then(Provider::by_name)
        .filter(capable)
    {
        return Some(p);
    }
    let eligible: Vec<Provider> = providers::ALL
        .iter()
        .copied()
        .filter(capable)
        .filter(|p| p.is_available(ctx))
        .collect();
    if eligible.len() == 1 {
        return Some(eligible[0]);
    }
    if let Some(p) = providers::ALL
        .iter()
        .copied()
        .find(|p| eligible.contains(p))
    {
        return Some(p);
    }
    if providers::keyless_enabled(ctx) {
        let start = providers::ring_cursor() % 4;
        let ring = providers::KEYLESS_RING;
        return ring[start..]
            .iter()
            .chain(&ring[..start])
            .copied()
            .find(|p| capable(p) && p.is_keyless_available(ctx));
    }
    None
}

/// `check_web_api_key` (no cache: config + env only).
pub fn check(ctx: &ToolCtx) -> bool {
    let configured = web_cfg_str(ctx, "backend");
    if Provider::by_name(&configured).is_some_and(|p| p.is_available(ctx)) {
        return true;
    }
    if providers::ALL
        .iter()
        .any(|p| *p != Provider::Xai && p.is_available(ctx))
    {
        return true;
    }
    [
        active_provider(ctx, "search"),
        active_provider(ctx, "extract"),
    ]
    .into_iter()
    .flatten()
    .any(|p| p != Provider::Xai && (p.is_available(ctx) || p.is_keyless_available(ctx)))
}

// ------------------------------------------------------------------ caches

fn cache_enabled(ctx: &ToolCtx) -> bool {
    web_cfg(ctx, "cache_enabled").is_none_or(hermes_core::config::truthy)
}

fn ttl(ctx: &ToolCtx) -> Duration {
    let m = web_cfg(ctx, "cache_ttl_minutes")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(20.0);
    Duration::from_secs_f64(m.clamp(1.0, 1440.0) * 60.0)
}

pub fn bucket_limit(limit: i64) -> i64 {
    LIMIT_BUCKETS
        .iter()
        .copied()
        .find(|b| limit <= *b)
        .unwrap_or(100)
}

fn normalize_query(q: &str) -> String {
    q.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

type MemoKey = (String, String, i64);

/// In-memory search memo with per-key single-flight.
#[derive(Default)]
pub struct Cache {
    memo: Mutex<HashMap<MemoKey, (Instant, Value)>>,
    flights: Mutex<HashMap<MemoKey, Arc<tokio::sync::Mutex<()>>>>,
    index: Mutex<()>,
    /// When a free search service last refused because of too many requests.
    pauses: Mutex<HashMap<&'static str, Instant>>,
}

impl Cache {
    fn lookup(&self, ctx: &ToolCtx, key: &MemoKey) -> Option<Value> {
        if !cache_enabled(ctx) {
            return None;
        }
        let mut m = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        match m.get(key) {
            Some((exp, v)) if Instant::now() < *exp => Some(v.clone()),
            _ => {
                m.remove(key);
                None
            }
        }
    }

    fn store(&self, ctx: &ToolCtx, key: MemoKey, v: &Value) {
        if !cache_enabled(ctx) || !v.get("success").is_some_and(hermes_core::config::truthy) {
            return;
        }
        let mut m = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        m.retain(|_, (exp, _)| now < *exp);
        m.insert(key, (now + ttl(ctx), v.clone()));
    }

    fn flight(&self, key: &MemoKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut f = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if f.len() > 256 {
            f.retain(|_, l| l.try_lock().is_err());
        }
        f.entry(key.clone()).or_default().clone()
    }
}

fn slice_search(mut r: Value, limit: i64) -> Value {
    if let Some(w) = r.pointer_mut("/data/web").and_then(Value::as_array_mut) {
        w.truncate(limit.max(0) as usize);
    }
    r
}

fn web_cache_dir(home: &Path) -> PathBuf {
    home.join("cache").join("web")
}

fn host_slug(url: &str) -> String {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "page".into())
        .replace(':', "_");
    let s: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(60)
        .collect();
    let s = s.trim_matches('-').to_owned();
    if s.is_empty() { "page".into() } else { s }
}

fn sha_hex(s: &str) -> String {
    hermes_core::sha256_hex(s.as_bytes())
}

fn url_digest(url: &str, format: Option<&str>, provider: &str) -> String {
    sha_hex(&format!(
        "{url}\n{}\n{provider}",
        format.unwrap_or("markdown")
    ))[..16]
        .to_owned()
}

fn content_sha(c: &str) -> String {
    sha_hex(
        &c.trim_start_matches('\u{feff}')
            .replace("\r\n", "\n")
            .replace('\r', "\n"),
    )
}

fn is_local_dev_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return true;
    };
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
    {
        return true;
    }
    if !host.contains('.') && !host.contains(':') {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip_blocked(&ip))
}

fn host_matches(host: &str, pattern: &str) -> bool {
    let host = host.to_lowercase();
    let host = host.trim_matches('.');
    let p = pattern.trim().to_lowercase();
    let p = p.trim_matches('.');
    let p = p.strip_prefix("*.").unwrap_or(p);
    !p.is_empty() && (host == p || host.ends_with(&format!(".{p}")))
}

fn cacheable(ctx: &ToolCtx, url: &str) -> bool {
    if !cache_enabled(ctx) || is_local_dev_url(url) {
        return false;
    }
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let exempt = web_cfg(ctx, "cache_exempt_hosts")
        .and_then(Value::as_array)
        .is_some_and(|l| l.iter().any(|p| host_matches(&host, &pyjson::py_str(p))));
    !exempt
}

fn load_index(dir: &Path) -> Map<String, Value> {
    std::fs::read_to_string(dir.join("extract-index.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_index(dir: &Path, mut index: Map<String, Value>) {
    if index.len() > INDEX_MAX_ENTRIES {
        let mut items: Vec<(String, Value)> = index.into_iter().collect();
        items.sort_by(|a, b| {
            b.1.get("fetched_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .partial_cmp(&a.1.get("fetched_at").and_then(Value::as_f64).unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        items.truncate(INDEX_MAX_ENTRIES);
        index = items.into_iter().collect();
    }
    let _ = hermes_core::fsutil::atomic_write(
        &dir.join("extract-index.json"),
        pyjson::dumps(&Value::Object(index), pyjson::Style::UNICODE).as_bytes(),
        hermes_core::fsutil::Mode::PreserveOr(0o644),
    );
}

fn extract_cache_get(
    ctx: &ToolCtx,
    url: &str,
    format: Option<&str>,
    provider: &str,
) -> Option<Map<String, Value>> {
    if !cacheable(ctx, url) {
        return None;
    }
    let dir = web_cache_dir(&ctx.home);
    let entry = {
        let _g = ctx
            .state
            .web_cache
            .index
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        load_index(&dir)
            .get(&url_digest(url, format, provider))
            .and_then(Value::as_object)
            .cloned()?
    };
    if hermes_core::now()
        - entry
            .get("fetched_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
        >= ttl(ctx).as_secs_f64()
    {
        return None;
    }
    let file = PathBuf::from(entry.get("file")?.as_str()?);
    let root = std::fs::canonicalize(&dir).ok()?;
    if !std::fs::canonicalize(&file).ok()?.starts_with(&root) {
        return None;
    }
    let content = std::fs::read_to_string(&file).ok()?;
    let content = content.trim_start_matches('\u{feff}').to_owned();
    if (entry.contains_key("content_sha256") || entry.contains_key("final_url"))
        && entry.get("content_sha256").and_then(Value::as_str)
            != Some(content_sha(&content).as_str())
    {
        return None;
    }
    let mut m = Map::new();
    m.insert("url".into(), url.into());
    m.insert(
        "title".into(),
        entry.get("title").cloned().unwrap_or_else(|| "".into()),
    );
    m.insert("content".into(), content.into());
    m.insert("error".into(), Value::Null);
    m.insert("cached".into(), true.into());
    m.insert(
        "final_url".into(),
        entry
            .get("final_url")
            .filter(|v| hermes_core::config::truthy(v))
            .cloned()
            .unwrap_or_else(|| url.into()),
    );
    Some(m)
}

fn extract_cache_put(
    ctx: &ToolCtx,
    url: &str,
    content: &str,
    title: &str,
    format: Option<&str>,
    provider: &str,
) -> bool {
    if content.is_empty() || !cacheable(ctx, url) || content.chars().count() > MAX_STORED_TEXT_CHARS
    {
        return false;
    }
    let dir = web_cache_dir(&ctx.home);
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let file = dir.join(format!(
        "{}-{}.cache.md",
        host_slug(url),
        url_digest(url, format, provider)
    ));
    if std::fs::write(&file, content).is_err() {
        return false;
    }
    let _g = ctx
        .state
        .web_cache
        .index
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut idx = load_index(&dir);
    idx.insert(
        url_digest(url, format, provider),
        json!({"url": url, "file": file.to_string_lossy(), "title": title, "fetched_at": hermes_core::now(), "content_sha256": content_sha(content)}),
    );
    save_index(&dir, idx);
    true
}

fn extract_cache_record_final_url(
    ctx: &ToolCtx,
    url: &str,
    final_url: &str,
    content: &str,
    format: Option<&str>,
    provider: &str,
) {
    let dir = web_cache_dir(&ctx.home);
    let _g = ctx
        .state
        .web_cache
        .index
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut idx = load_index(&dir);
    let key = url_digest(url, format, provider);
    let Some(e) = idx.get_mut(&key).and_then(Value::as_object_mut) else {
        return;
    };
    if e.get("content_sha256").and_then(Value::as_str) != Some(content_sha(content).as_str()) {
        return;
    }
    e.insert("final_url".into(), final_url.into());
    save_index(&dir, idx);
}

// ------------------------------------------------------------------ safety gates

/// `_embedded_ipv4` (url_safety.py:333): IPv4-mapped, IPv4-translated
/// (`::ffff:0:a.b.c.d`) and NAT64 well-known (`64:ff9b::a.b.c.d`) unwrap to IPv4.
fn embedded_ipv4(ip: &IpAddr) -> IpAddr {
    if let IpAddr::V6(v) = ip {
        if let Some(m) = v.to_ipv4_mapped() {
            return IpAddr::V4(m);
        }
        let s = v.segments();
        let translated = s[..4] == [0; 4] && s[4] == 0xffff && s[5] == 0;
        let nat64 = s[..6] == [0x64, 0xff9b, 0, 0, 0, 0];
        if translated || nat64 {
            return IpAddr::V4(std::net::Ipv4Addr::from(u128::from(*v) as u32));
        }
    }
    *ip
}

/// `_is_blocked_ip` (url_safety.py:412).
fn ip_blocked(ip: &IpAddr) -> bool {
    match embedded_ipv4(ip) {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_multicast()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_documentation()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            let in_net = |p: u16, mask: u16| s[0] & mask == p;
            // Python `is_reserved`: everything outside 2000::/3, fc00::/7, fe80::/10, ff00::/8
            // (covers ::/8 incl. IPv4-compatible, 100::/64, 64:ff9b:1::/48).
            let reserved = !(in_net(0x2000, 0xe000)
                || in_net(0xfc00, 0xfe00)
                || in_net(0xfe80, 0xffc0)
                || in_net(0xff00, 0xff00));
            // Python `is_private` within 2000::/3: 2001::/23 minus its global exceptions,
            // 2001:db8::/32, 2002::/16, 3fff::/20.
            let ietf = s[0] == 0x2001
                && s[1] < 0x200
                && !(s[1] == 1 && s[2..7] == [0; 5] && matches!(s[7], 1 | 2))
                && s[1] != 3
                && !(s[1] == 4 && s[2] == 0x112)
                && !(0x30..0x40).contains(&s[1]);
            reserved
                || v.is_multicast()
                || in_net(0xfc00, 0xfe00)
                || in_net(0xfe80, 0xffc0)
                || in_net(0xfec0, 0xffc0)
                || ietf
                || (s[0] == 0x2001 && s[1] == 0xdb8)
                || s[0] == 0x2002
                || in_net(0x3fff, 0xfff0)
                || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x20)
        }
    }
}

/// `_floor_ipv4_readings` (url_safety.py:374): the address plus every IPv4 it carries.
fn floor_readings(ip: &IpAddr) -> Vec<IpAddr> {
    use std::net::Ipv4Addr;
    let ip = embedded_ipv4(ip);
    let mut out = vec![ip];
    if let IpAddr::V6(v) = ip {
        let s = v.segments();
        let n = u128::from(v);
        let v4 =
            |hi: u16, lo: u16| IpAddr::V4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
        if s[0] == 0x2002 {
            out.push(v4(s[1], s[2]));
        }
        if s[0] == 0x2001 && s[1] == 0 {
            out.push(v4(s[2], s[3]));
            out.push(v4(!s[6], !s[7]));
        }
        if s[..6] == [0; 6] {
            out.push(IpAddr::V4(Ipv4Addr::from(n as u32)));
        }
        if s[..3] == [0x64, 0xff9b, 1] {
            let without_u = ((n >> 64) << 56) | (n & ((1u128 << 56) - 1));
            for p in [48u32, 56, 64] {
                out.push(IpAddr::V4(Ipv4Addr::from((without_u >> (88 - p)) as u32)));
            }
            out.push(IpAddr::V4(Ipv4Addr::from(n as u32)));
        }
    }
    out
}

/// `_is_always_blocked_ip`: cloud metadata, any reading.
fn metadata_ip(ip: &IpAddr) -> bool {
    floor_readings(ip).iter().any(|r| match r {
        IpAddr::V4(v) => {
            let o = v.octets();
            (o[0] == 169 && o[1] == 254) || o == [100, 100, 100, 200]
        }
        IpAddr::V6(v) => v.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254],
    })
}

/// `_global_allow_private_urls` (url_safety.py:160): explicit env wins either way,
/// then `security.allow_private_urls`, then legacy `browser.allow_private_urls`.
fn allow_private_urls(config: &hermes_core::Config) -> bool {
    let env = std::env::var("HERMES_ALLOW_PRIVATE_URLS")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    match env.as_str() {
        "true" | "1" | "yes" => true,
        "false" | "0" | "no" => false,
        _ => ["security", "browser"].iter().any(|s| {
            config
                .get(&format!("{s}.allow_private_urls"))
                .is_some_and(hermes_core::config::truthy)
        }),
    }
}

/// `is_safe_url`: http(s) only, no userinfo, every resolved address public (private allowed with
/// `security.allow_private_urls`; cloud metadata always blocked). Fails closed.
pub async fn is_safe_url(ctx: &ToolCtx, url: &str) -> bool {
    is_safe_url_with(&ctx.config, url).await
}

/// [`is_safe_url`] against a bare config (callers outside a tool context).
pub async fn is_safe_url_with(config: &hermes_core::Config, url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some()
    {
        return false;
    }
    let Some(host) = u.host_str().map(|h| {
        h.trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_lowercase()
    }) else {
        return false;
    };
    if host.is_empty() || matches!(host.as_str(), "metadata.google.internal" | "metadata.goog") {
        return false;
    }
    let allow_private = allow_private_urls(config);
    let port = u.port_or_known_default().unwrap_or(80);
    let addrs: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(it) => it.map(|a| a.ip()).collect(),
            Err(_) => {
                let proxy = [
                    "HTTPS_PROXY",
                    "https_proxy",
                    "HTTP_PROXY",
                    "http_proxy",
                    "ALL_PROXY",
                    "all_proxy",
                ]
                .iter()
                .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
                return proxy;
            }
        },
    };
    !addrs.is_empty()
        && addrs
            .iter()
            .all(|ip| !metadata_ip(ip) && (allow_private || !ip_blocked(ip)))
}

/// A website-policy refusal.
#[derive(Debug, Clone)]
pub struct PolicyBlock {
    pub host: String,
    pub rule: String,
    pub source: String,
    pub message: String,
}

fn normalize_rule(rule: &str) -> Option<String> {
    let v = rule.trim().to_lowercase();
    if v.is_empty() || v.starts_with('#') {
        return None;
    }
    let v = match v.split_once("://") {
        Some((_, rest)) => rest.to_owned(),
        None => v,
    };
    let host = v
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('.');
    let host = host.strip_prefix("www.").unwrap_or(host);
    (!host.is_empty()).then(|| host.to_owned())
}

/// `check_website_access` (`security.website_blocklist`); fails open on bad config.
pub fn check_website_access(ctx: &ToolCtx, url: &str) -> Option<PolicyBlock> {
    let wb = ctx.config.get("security.website_blocklist")?.as_object()?;
    if !wb
        .get("enabled")
        .is_none_or(|v| v.as_bool().unwrap_or(false))
    {
        return None;
    }
    let with_scheme = if url.contains("://") {
        url.to_owned()
    } else {
        format!("http://{url}")
    };
    let host = reqwest::Url::parse(&with_scheme)
        .ok()?
        .host_str()?
        .trim_end_matches('.')
        .to_lowercase();
    let mut rules: Vec<(String, String)> = wb
        .get("domains")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(normalize_rule)
        .map(|r| (r, "config".to_owned()))
        .collect();
    for f in wb
        .get("shared_files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|f| !f.trim().is_empty())
    {
        let p = PathBuf::from(crate::terminal::env::expand_tilde(f.trim()));
        let p = if p.is_absolute() { p } else { ctx.home.join(p) };
        if let Ok(text) = std::fs::read_to_string(&p) {
            rules.extend(
                text.lines()
                    .filter_map(normalize_rule)
                    .map(|r| (r, p.to_string_lossy().into_owned())),
            );
        }
    }
    for (pattern, source) in rules {
        let hit = if pattern.contains('*') {
            hermes_core::fnmatch::fnmatchcase(&host, &pattern)
        } else {
            host == pattern || host.ends_with(&format!(".{pattern}"))
        };
        if hit {
            return Some(PolicyBlock {
                message: format!(
                    "Blocked by website policy: '{host}' matched rule '{pattern}' from {source}"
                ),
                host,
                rule: pattern,
                source,
            });
        }
    }
    None
}

/// `normalize_url_for_request`: IDNA host, percent-encoded non-ASCII.
fn normalize_url(url: &str) -> String {
    static WS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z0-9+.-]*://)\s+").unwrap());
    let raw = WS.replace(url.trim(), "$1").into_owned();
    match reqwest::Url::parse(&raw) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && !raw.is_ascii() => u.to_string(),
        _ => raw,
    }
}

// ------------------------------------------------------------------ truncation

/// `convert_base64_images_to_links`.
pub fn convert_base64_images(text: &str) -> String {
    static MD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"!\[(?P<alt>[^\]]*)\]\(\s*data:image/[^;]+;base64,[A-Za-z0-9+/=\s]+\)").unwrap()
    });
    static PAREN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\(\s*data:image/[^;]+;base64,[A-Za-z0-9+/=\s]+\)").unwrap());
    static BARE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"data:image/[^;]+;base64,[A-Za-z0-9+/=]+").unwrap());
    if !text.contains("base64,") {
        return text.to_owned();
    }
    let out = MD.replace_all(text, |c: &regex::Captures| {
        let alt = c.name("alt").map_or("", |m| m.as_str()).trim();
        if alt.is_empty() {
            "[IMAGE]".to_owned()
        } else {
            format!("[IMAGE: {alt}]")
        }
    });
    let out = PAREN.replace_all(&out, "[IMAGE]");
    BARE.replace_all(&out, "[IMAGE]").into_owned()
}

fn clamp_char_limit(v: Option<&Value>) -> usize {
    match v.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    }) {
        Some(n) => (n as i64).clamp(2000, 500_000) as usize,
        None => DEFAULT_EXTRACT_CHAR_LIMIT,
    }
}

fn store_full_text(home: &Path, url: &str, content: &str) -> Option<String> {
    let dir = web_cache_dir(home);
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{}-{}.md", host_slug(url), &sha_hex(url)[..10]));
    let total = content.chars().count();
    let body = if total > MAX_STORED_TEXT_CHARS {
        format!(
            "{}\n\n[... stored copy truncated at {} chars of {}; re-extract a more specific URL for the rest ...]",
            content
                .chars()
                .take(MAX_STORED_TEXT_CHARS)
                .collect::<String>(),
            hermes_core::group_thousands(MAX_STORED_TEXT_CHARS as u64),
            hermes_core::group_thousands(total as u64)
        )
    } else {
        content.to_owned()
    };
    std::fs::write(&path, body).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// `_truncate_with_footer`.
fn truncate_with_footer(home: &Path, content: &str, url: &str, limit: usize) -> (String, bool) {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= limit {
        return (content.to_owned(), false);
    }
    let head_budget = (limit as f64 * 0.75) as usize;
    let tail_budget = limit - head_budget;
    let mut head: String = chars[..head_budget].iter().collect();
    let mut tail: String = chars[chars.len() - tail_budget..].iter().collect();
    if let Some(nl) = head.rfind('\n')
        && head[..nl].chars().count() as f64 > head_budget as f64 * 0.5
    {
        head.truncate(nl);
    }
    if let Some(nl) = tail.find('\n')
        && (tail[..nl].chars().count() as f64) < tail_budget as f64 * 0.5
    {
        tail = tail[nl + 1..].to_owned();
    }
    let rule = "─".repeat(8);
    let mut footer = vec![
        String::new(),
        format!("{rule} [TRUNCATED] {rule}"),
        format!(
            "Showing {} chars (head) + {} chars (tail) of {} total clean characters.",
            hermes_core::group_thousands(head.chars().count() as u64),
            hermes_core::group_thousands(tail.chars().count() as u64),
            hermes_core::group_thousands(chars.len() as u64)
        ),
    ];
    match store_full_text(home, url, content) {
        Some(p) => {
            let start = head.matches('\n').count() + 2;
            footer.push(format!("Full text saved to: {p}"));
            footer.push(format!("To read the omitted middle: read_file path=\"{p}\" offset={start} limit=200  (the file is the complete page; raise/lower offset to page through it)."));
        }
        None => footer.push("Full text could not be stored; re-run web_extract on a more specific URL or open it in the browser for the complete page.".into()),
    }
    footer.push("─".repeat(29));
    (
        format!(
            "{head}\n\n[... middle omitted — see footer ...]\n\n{tail}\n{}",
            footer.join("\n")
        ),
        true,
    )
}

/// `_binary_payload_kind`.
fn binary_kind(text: &str) -> Option<&'static str> {
    let head: Vec<u8> = text
        .chars()
        .take(32)
        .filter(|c| (*c as u32) < 256 && *c != '\0')
        .map(|c| c as u32 as u8)
        .collect();
    const SIGS: &[(&[u8], &str)] = &[
        (b"SQLite format 3", "SQLite database"),
        (b"PK\x03\x04", "ZIP archive"),
        (b"\x1f\x8b", "gzip archive"),
        (b"BZh", "bzip2 archive"),
        (b"\xfd7zXZ", "xz archive"),
        (b"7z\xbc\xaf\x27\x1c", "7-Zip archive"),
        (b"\x7fELF", "ELF executable"),
        (b"\xcf\xfa\xed\xfe", "Mach-O binary"),
        (b"\x89PNG", "PNG image"),
        (b"\xff\xd8\xff", "JPEG image"),
        (b"GIF8", "GIF image"),
        (b"II*", "TIFF image"),
        (b"MM*", "TIFF image"),
        (b"fLaC", "FLAC audio"),
        (b"OggS", "Ogg media"),
    ];
    SIGS.iter()
        .find(|(sig, _)| {
            let s: Vec<u8> = sig.iter().copied().filter(|b| *b != 0).collect();
            !s.is_empty() && head.starts_with(&s)
        })
        .map(|(_, n)| *n)
}

fn truncate_results(home: &Path, results: &mut [Value], limit: usize) {
    for r in results.iter_mut() {
        let url = r
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let raw = [r.get("raw_content"), r.get("content")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        if r.get("error").is_some_and(hermes_core::config::truthy) {
            if let Some(body) = r
                .get("content")
                .and_then(Value::as_str)
                .filter(|b| !b.is_empty())
                .map(str::to_owned)
            {
                r["content"] =
                    truncate_with_footer(home, &convert_base64_images(&body), &url, limit)
                        .0
                        .into();
            }
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        if let Some(kind) = binary_kind(&raw) {
            r["content"] = "".into();
            r["error"] = format!("URL returned binary content ({kind}), not a page. Download it with the terminal (curl -L -o) and use read_file (SQLite/Office/PDF auto-extract) or terminal utilities on the file.").into();
            continue;
        }
        r["content"] = truncate_with_footer(home, &convert_base64_images(&raw), &url, limit)
            .0
            .into();
    }
}

fn trim_results(results: &[Value]) -> Vec<Value> {
    results
        .iter()
        .map(|r| {
            let mut m = Map::new();
            m.insert(
                "url".into(),
                r.get("url").cloned().unwrap_or_else(|| "".into()),
            );
            m.insert(
                "title".into(),
                r.get("title").cloned().unwrap_or_else(|| "".into()),
            );
            m.insert(
                "content".into(),
                r.get("content").cloned().unwrap_or_else(|| "".into()),
            );
            m.insert(
                "error".into(),
                r.get("error").cloned().unwrap_or(Value::Null),
            );
            if let Some(b) = r.get("blocked_by_policy") {
                m.insert("blocked_by_policy".into(), b.clone());
            }
            Value::Object(m)
        })
        .collect()
}

fn result_entry(url: &str, err: &str) -> Value {
    json!({"url": url, "title": "", "content": "", "error": err})
}

// ------------------------------------------------------------------ rescue

fn rescue_eligible(ctx: &ToolCtx, p: Provider) -> bool {
    let enabled = web_cfg(ctx, "keyless_rescue").is_none_or(hermes_core::config::truthy)
        && providers::keyless_enabled(ctx);
    if !enabled {
        return false;
    }
    if !providers::KEYLESS_RING.contains(&p) {
        return true;
    }
    let walked = match p {
        Provider::Firecrawl => providers::firecrawl_keyless(ctx),
        _ => {
            let key = env(
                ctx,
                match p {
                    Provider::Exa => "EXA_API_KEY",
                    Provider::Parallel => "PARALLEL_API_KEY",
                    _ => "KEENABLE_API_KEY",
                },
            );
            providers::use_keyless(ctx, p.name(), &key)
        }
    };
    !walked
}

async fn rescue_search(ctx: &ToolCtx, name: &str, err: &str, query: &str, limit: i64) -> Value {
    let mut r = cascade::search(ctx, None, Some(name), query, limit).await;
    if r.get("success").is_some_and(hermes_core::config::truthy) {
        let e: String = (if err.is_empty() { "unknown error" } else { err })
            .chars()
            .take(300)
            .collect();
        if !r.get("data").is_some_and(Value::is_object) {
            r["data"] = json!({});
        }
        r["data"]["rescued_from"] = name.into();
        r["data"]["backend_error"] = format!("Configured backend '{name}' failed this call ({e}); result served by the keyless free tier. The next call will use '{name}' again.").into();
        return r;
    }
    json!({"success": false, "error": format!("{} (keyless rescue also failed: {})", if err.is_empty() { "search failed" } else { err }, r.get("error").map_or_else(|| "unknown".into(), pyjson::py_str))})
}

async fn rescue_extract(
    ctx: &ToolCtx,
    name: &str,
    urls: &[String],
    results: Vec<Value>,
) -> Vec<Value> {
    let blocked = |r: &Value| {
        r.get("blocked_by_policy").is_some()
            || r.get("error")
                .map(pyjson::py_str)
                .unwrap_or_default()
                .to_lowercase()
                .contains("blocked by website policy")
    };
    let parity = results.len() == urls.len();
    let idx: Vec<usize> = (0..results.len())
        .filter(|i| !parity || !blocked(&results[*i]))
        .collect();
    if idx.is_empty() {
        return results;
    }
    let rescue_urls: Vec<String> = if parity {
        idx.iter().map(|i| urls[*i].clone()).collect()
    } else {
        urls.to_vec()
    };
    let original = idx
        .iter()
        .filter_map(|i| {
            results
                .get(*i)?
                .get("error")
                .filter(|e| hermes_core::config::truthy(e))
                .map(pyjson::py_str)
        })
        .next()
        .unwrap_or_else(|| "extract failed".into());
    let mut rescued = providers::extract_with_failover(ctx, name, &rescue_urls).await;
    if !rescued.is_empty()
        && rescued
            .iter()
            .all(|r| r.get("error").is_some_and(hermes_core::config::truthy))
    {
        return results;
    }
    for r in rescued
        .iter_mut()
        .filter(|r| !r.get("error").is_some_and(hermes_core::config::truthy))
    {
        if !r.get("metadata").is_some_and(Value::is_object) {
            r["metadata"] = json!({});
        }
        r["metadata"]["rescued_from"] = name.into();
        r["metadata"]["backend_error"] = original.chars().take(300).collect::<String>().into();
    }
    if parity && rescued.len() == idx.len() {
        let mut out = results;
        for (i, r) in idx.into_iter().zip(rescued) {
            out[i] = r;
        }
        return out;
    }
    rescued
}

// ------------------------------------------------------------------ tools

pub fn handle_search(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let limit = args
            .get("limit")
            .map_or(Some(5), |v| {
                v.as_i64()
                    .or_else(|| v.as_f64().map(|f| f as i64))
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .unwrap_or(5)
            .clamp(1, 100);
        let query = match args.get("query") {
            Some(Value::String(q)) if !q.trim().is_empty() => q.clone(),
            _ => return Ok(tool_fail("web_search needs a non-empty 'query' string.")),
        };
        Ok(web_search(&ctx, &query, limit).await)
    })
}

pub async fn web_search(ctx: &ToolCtx, query: &str, limit: i64) -> String {
    // `None`: the free cascade.
    let provider = if uses_cascade(ctx) {
        None
    } else {
        let backend = search_backend(ctx);
        let chosen = match Provider::by_name(&backend) {
            Some(p) => Some(p),
            None if !backend.is_empty() && selection_exists(ctx) => {
                return dumps2(
                    &json!({"success": false, "error": strict_selection_error("search", &backend)}),
                );
            }
            None => active_provider(ctx, "search"),
        };
        if chosen.is_none() {
            return dumps2(
                &json!({"success": false, "error": "No web search provider configured. Run `hermes tools` to set one up."}),
            );
        }
        chosen
    };
    let name = provider.map_or("auto", Provider::name);
    let key: MemoKey = (name.into(), normalize_query(query), bucket_limit(limit));
    let cache = &ctx.state.web_cache;
    let resp = match cache.lookup(ctx, &key) {
        Some(r) => r,
        None => {
            let lock = cache.flight(&key);
            let _g = lock.lock().await;
            match cache.lookup(ctx, &key) {
                Some(r) => r,
                None => {
                    let fetch = bucket_limit(limit);
                    let r = match provider {
                        Some(p) => providers::search(ctx, p, query, fetch).await,
                        None => cascade::search(ctx, None, None, query, fetch).await,
                    };
                    if !r.get("success").is_some_and(hermes_core::config::truthy)
                        && provider.is_some_and(|p| rescue_eligible(ctx, p))
                    {
                        let e = r.get("error").map(pyjson::py_str).unwrap_or_default();
                        rescue_search(ctx, name, &e, query, fetch).await
                    } else {
                        cache.store(ctx, key, &r);
                        r
                    }
                }
            }
        }
    };
    dumps2(&slice_search(resp, limit))
}

pub fn handle_extract(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let urls: Vec<Value> = args
            .get("urls")
            .and_then(Value::as_array)
            .map(|a| a.iter().take(5).cloned().collect())
            .unwrap_or_default();
        Ok(web_extract(
            &ctx,
            &urls,
            Some("markdown"),
            args.get("char_limit").filter(|v| !v.is_null()),
        )
        .await)
    })
}

fn merge_in_order(
    total: usize,
    mut fixed: HashMap<usize, Value>,
    positions: &[usize],
    fetch_urls: &[String],
    results: &[Value],
) -> Vec<Value> {
    for (i, pos) in positions.iter().enumerate() {
        fixed.insert(
            *pos,
            results
                .get(i)
                .cloned()
                .unwrap_or_else(|| result_entry(&fetch_urls[i], NO_RESULT_ERROR)),
        );
    }
    (0..total)
        .map(|i| fixed.remove(&i).unwrap_or(Value::Null))
        .collect()
}

pub async fn web_extract(
    ctx: &ToolCtx,
    urls: &[Value],
    format: Option<&str>,
    char_limit: Option<&Value>,
) -> String {
    // `_validate_extract_urls`.
    let mut norm: Vec<String> = Vec::new();
    let mut norm_idx: Vec<usize> = Vec::new();
    let mut fixed: HashMap<usize, Value> = HashMap::new();
    for (i, item) in urls.iter().enumerate() {
        let u = match item {
            Value::Object(m) => m
                .get("url")
                .filter(|v| hermes_core::config::truthy(v))
                .or(m.get("href"))
                .and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        }
        .map(str::trim)
        .filter(|s| !s.is_empty());
        let Some(u) = u else {
            fixed.insert(i, result_entry("", &format!("Invalid URL item at index {i}: expected a URL string or an object with a string 'url' or 'href' field")));
            continue;
        };
        let n = normalize_url(u);
        if crate::redact::url_carries_secret(u) || crate::redact::url_carries_secret(&n) {
            return pyjson::dumps(
                &json!({"success": false, "error": "Blocked: URL contains what appears to be an API key or token. Secrets must not be sent in URLs."}),
                pyjson::Style::DEFAULT,
            );
        }
        norm.push(n);
        norm_idx.push(i);
    }
    // SSRF.
    let (mut safe, mut safe_idx) = (Vec::new(), Vec::new());
    for (i, u) in norm_idx.iter().zip(&norm) {
        if is_safe_url(ctx, u).await {
            safe.push(u.clone());
            safe_idx.push(*i);
        } else {
            fixed.insert(*i, result_entry(u, SSRF_BLOCKED));
        }
    }
    let mut results: Vec<Value> = Vec::new();
    if !safe.is_empty() {
        let backend = extract_backend(ctx);
        let provider = match Provider::by_name(&backend) {
            Some(p) if p.supports_extract() => p,
            Some(p) => {
                return pyjson::dumps(
                    &json!({"success": false, "error": format!("{} is a search-only backend and cannot extract URL content. Set web.extract_backend to {EXTRACT_BACKENDS_HINT}", p.display_name())}),
                    pyjson::Style::UNICODE,
                );
            }
            None if !backend.is_empty() && selection_exists(ctx) => {
                return pyjson::dumps(
                    &json!({"success": false, "error": strict_selection_error("extract", &backend)}),
                    pyjson::Style::UNICODE,
                );
            }
            None => match active_provider(ctx, "extract") {
                Some(p) => p,
                None => {
                    return pyjson::dumps(
                        &json!({"success": false, "error": format!("No web extract provider configured. Set web.extract_backend to {EXTRACT_BACKENDS_HINT}")}),
                        pyjson::Style::UNICODE,
                    );
                }
            },
        };
        results = extract_safe_urls(ctx, provider, &safe, format).await;
    }
    if !fixed.is_empty() {
        results = merge_in_order(urls.len(), fixed, &safe_idx, &safe, &results);
    }
    let limit = match char_limit {
        Some(v) => clamp_char_limit(Some(v)),
        None => clamp_char_limit(web_cfg(ctx, "extract_char_limit")),
    };
    truncate_results(&ctx.home, &mut results, limit);
    let trimmed = trim_results(&results);
    let out = if trimmed.is_empty() {
        tool_error("Content was inaccessible or not found")
    } else {
        dumps2(&json!({"results": trimmed}))
    };
    convert_base64_images(&out)
}

async fn cached_final_allowed(
    ctx: &ToolCtx,
    hit: &mut Map<String, Value>,
    requested: &str,
) -> bool {
    let final_url = hit
        .remove("final_url")
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| requested.to_owned());
    if final_url == requested {
        return true;
    }
    check_website_access(ctx, &final_url).is_none() && is_safe_url(ctx, &final_url).await
}

async fn extract_safe_urls(
    ctx: &ToolCtx,
    p: Provider,
    urls: &[String],
    format: Option<&str>,
) -> Vec<Value> {
    let mut cached: HashMap<usize, Value> = HashMap::new();
    let (mut fetch, mut positions) = (Vec::new(), Vec::new());
    for (i, u) in urls.iter().enumerate() {
        if let Some(b) = check_website_access(ctx, u) {
            let mut e = result_entry(u, &b.message);
            e["blocked_by_policy"] = json!({"host": b.host, "rule": b.rule, "source": b.source});
            cached.insert(i, e);
            continue;
        }
        let mut hit = extract_cache_get(ctx, u, format, p.name());
        if let Some(h) = hit.as_mut()
            && !cached_final_allowed(ctx, h, u).await
        {
            hit = None;
        }
        match hit {
            Some(h) => {
                cached.insert(i, Value::Object(h));
            }
            None => {
                fetch.push(u.clone());
                positions.push(i);
            }
        }
    }
    if fetch.is_empty() {
        return (0..urls.len())
            .map(|i| cached.remove(&i).unwrap_or(Value::Null))
            .collect();
    }
    let results = dispatch_extract(ctx, p, &fetch, format).await;
    if cached.is_empty() {
        return results;
    }
    merge_in_order(urls.len(), cached, &positions, &fetch, &results)
}

async fn dispatch_extract(
    ctx: &ToolCtx,
    p: Provider,
    urls: &[String],
    format: Option<&str>,
) -> Vec<Value> {
    let timeout = web_cfg(ctx, "extract_timeout")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(120.0);
    let fut = providers::extract(ctx, p, urls, format);
    let mut results: Vec<Value>;
    let mut rescued = false;
    let r = if timeout > 0.0 {
        tokio::time::timeout(Duration::from_secs_f64(timeout), fut)
            .await
            .ok()
    } else {
        Some(fut.await)
    };
    match r {
        None => {
            let failed: Vec<Value> = urls
                .iter()
                .map(|u| {
                    result_entry(
                        u,
                        &format!("Extract timed out after {timeout:.0}s via {}", p.name()),
                    )
                })
                .collect();
            if rescue_eligible(ctx, p) {
                results = rescue_extract(ctx, p.name(), urls, failed).await;
                rescued = true;
            } else {
                results = failed;
            }
        }
        Some(r) => {
            let whole_failed = !r.is_empty()
                && r.iter()
                    .all(|x| x.get("error").is_some_and(hermes_core::config::truthy))
                && !r.iter().any(|x| {
                    providers::is_origin_http_error(
                        x.get("error").and_then(Value::as_str).unwrap_or(""),
                    )
                });
            if whole_failed && rescue_eligible(ctx, p) {
                results = rescue_extract(ctx, p.name(), urls, r).await;
                rescued = true;
            } else {
                results = r;
            }
        }
    }
    // Re-gate redirect targets.
    for f in results.iter_mut() {
        let Some(u) = f.get("url").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if u.is_empty()
            || urls.contains(&u)
            || f.get("error").is_some_and(hermes_core::config::truthy)
        {
            continue;
        }
        let title = f.get("title").cloned().unwrap_or_else(|| "".into());
        let refusal = |err: &str| json!({"url": u, "title": title, "content": "", "raw_content": "", "error": err});
        if let Some(b) = check_website_access(ctx, &u) {
            let mut r = refusal(&b.message);
            r["blocked_by_policy"] = json!({"host": b.host, "rule": b.rule, "source": b.source});
            *f = r;
        } else if !is_safe_url(ctx, &u).await {
            *f = refusal(SSRF_BLOCKED);
        }
    }
    if rescued {
        return results;
    }
    for f in &results {
        let src = f.pointer("/metadata/sourceURL").and_then(Value::as_str);
        let Some(url) = [f.get("url").and_then(Value::as_str), src]
            .into_iter()
            .flatten()
            .find(|u| urls.iter().any(|x| x == u))
        else {
            continue;
        };
        let content = [f.get("raw_content"), f.get("content")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|s| !s.is_empty())
            .unwrap_or("");
        if content.is_empty() || f.get("error").is_some_and(hermes_core::config::truthy) {
            continue;
        }
        let title = f.get("title").and_then(Value::as_str).unwrap_or("");
        if extract_cache_put(ctx, url, content, title, format, p.name())
            && let Some(fu) = f.get("url").and_then(Value::as_str).filter(|fu| *fu != url)
        {
            extract_cache_record_final_url(ctx, url, fu, content, format, p.name());
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with(home: &Path, tree: Value) -> ToolCtx {
        let mut cfg = hermes_core::Config::default();
        cfg.tree = tree;
        ToolCtx::new(Arc::new(cfg), home.into(), home.into())
    }

    #[test]
    fn buckets_and_base64() {
        assert_eq!(
            (
                bucket_limit(1),
                bucket_limit(11),
                bucket_limit(51),
                bucket_limit(1000)
            ),
            (10, 20, 100, 100)
        );
        assert_eq!(
            convert_base64_images(
                "![logo](data:image/png;base64,AAAA) x data:image/gif;base64,BBBB"
            ),
            "[IMAGE: logo] x [IMAGE]"
        );
        assert_eq!(
            convert_base64_images("![](data:image/png;base64,AA==)"),
            "[IMAGE]"
        );
    }

    #[test]
    fn truncation_footer_and_store() {
        let d = tempfile::tempdir().unwrap();
        let content = (0..3000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (t, cut) = truncate_with_footer(d.path(), &content, "https://example.com/a", 2000);
        assert!(cut);
        assert!(t.contains("[... middle omitted — see footer ...]"));
        assert!(t.contains("──────── [TRUNCATED] ────────"));
        let p = t
            .lines()
            .find_map(|l| l.strip_prefix("Full text saved to: "))
            .unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), content);
        let stored = Path::new(p);
        assert_eq!(stored.parent(), Some(web_cache_dir(d.path()).as_path()));
        assert!(
            stored
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("example.com-")
        );
        assert_eq!(
            truncate_with_footer(d.path(), "short", "u", 2000),
            ("short".to_owned(), false)
        );
    }

    #[tokio::test]
    async fn ssrf_gate() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx_with(d.path(), json!({}));
        assert!(!is_safe_url(&c, "http://127.0.0.1/").await);
        assert!(!is_safe_url(&c, "http://169.254.169.254/latest").await);
        assert!(!is_safe_url(&c, "ftp://example.com/").await);
        assert!(!is_safe_url(&c, "http://user:pw@example.com/").await);
        let c2 = ctx_with(d.path(), json!({"security": {"allow_private_urls": true}}));
        assert!(is_safe_url(&c2, "http://10.0.0.1/").await);
        assert!(!is_safe_url(&c2, "http://169.254.169.254/").await);
        assert!(!is_safe_url(&c2, "http://100.100.100.200/").await);
        let c3 = ctx_with(d.path(), json!({"browser": {"allow_private_urls": true}}));
        assert!(is_safe_url(&c3, "http://10.0.0.1/").await);
    }

    #[test]
    fn ipv6_ssrf_classes() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for a in [
            "64:ff9b::a00:1",
            "::ffff:0:a00:1",
            "::1:2:3",
            "100::1",
            "2001::1",
            "2001:2::1",
            "2001:20::1",
            "fec0::1",
            "2002::1",
            "64:ff9b:1::1",
        ] {
            assert!(ip_blocked(&ip(a)), "{a}");
        }
        for a in [
            "64:ff9b::808:808",
            "2606:4700::1111",
            "2001:4860::8888",
            "2001:3::1",
        ] {
            assert!(!ip_blocked(&ip(a)), "{a}");
        }
        // Metadata carried in 6to4 / Teredo / NAT64 / IPv4-compatible forms.
        for a in [
            "2002:a9fe:a9fe::",
            "2001:0:a9fe:a9fe::",
            "2001:0:1:1::5601:5601",
            "64:ff9b::a9fe:a9fe",
            "::a9fe:a9fe",
            "64:ff9b:1::a9fe:a9fe",
            "::ffff:100.100.100.200",
            "fd00:ec2::254",
        ] {
            assert!(metadata_ip(&ip(a)), "{a}");
        }
        assert!(!metadata_ip(&ip("2606:4700::1111")));
    }

    #[test]
    fn website_policy() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx_with(
            d.path(),
            json!({"security": {"website_blocklist": {"enabled": true, "domains": ["https://www.Bad.com/path", "*.evil.org"]}}}),
        );
        let b = check_website_access(&c, "https://sub.bad.com/x").unwrap();
        assert_eq!(
            b.message,
            "Blocked by website policy: 'sub.bad.com' matched rule 'bad.com' from config"
        );
        assert!(check_website_access(&c, "https://a.evil.org").is_some());
        assert!(check_website_access(&c, "https://good.com").is_none());
    }

    #[tokio::test]
    async fn extract_gates_before_any_fetch() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx_with(d.path(), json!({"web": {"extract_backend": "tavily"}}));
        let r = web_extract(
            &c,
            &[json!(
                "https://x.com/?k=sk-ant-api03-abcdefghijklmnopqrstuvwxyz"
            )],
            Some("markdown"),
            None,
        )
        .await;
        assert!(r.contains("Blocked: URL contains what appears to be an API key or token."));
        let r: Value = serde_json::from_str(
            &web_extract(
                &c,
                &[json!(7), json!("http://127.0.0.1/a")],
                Some("markdown"),
                None,
            )
            .await,
        )
        .unwrap();
        assert!(
            r["results"][0]["error"]
                .as_str()
                .unwrap()
                .starts_with("Invalid URL item at index 0")
        );
        assert_eq!(r["results"][1]["error"], SSRF_BLOCKED);
    }

    #[test]
    fn free_cascade_only_without_any_choice() {
        let run = |env: &str, web: Value| {
            let d = tempfile::tempdir().unwrap();
            std::fs::write(d.path().join(".env"), env).unwrap();
            let c = ctx_with(d.path(), json!({"web": web}));
            (uses_cascade(&c), search_backend(&c))
        };
        assert!(run("", json!({})).0);
        assert!(run("", json!({"search_backend": "nous"})).0);
        for env in [
            "EXA_API_KEY=k",
            "BRAVE_SEARCH_API_KEY=k",
            "SEARXNG_URL=http://127.0.0.1:1",
        ] {
            assert!(!run(env, json!({})).0, "{env}");
        }
        for web in [
            json!({"backend": "searxng"}),
            json!({"search_backend": "tavily"}),
            json!({"keyless_fallback": false}),
        ] {
            assert!(!run("", web.clone()).0, "{web}");
        }

        let both = "SEARXNG_URL=http://127.0.0.1:1\nBRAVE_SEARCH_API_KEY=k";
        assert_eq!(run(both, json!({})).1, "brave-free");
        assert_eq!(run(both, json!({"backend": "searxng"})).1, "searxng");
    }

    #[tokio::test]
    async fn rescue_can_be_switched_off() {
        let run = async |web: Value| {
            let d = tempfile::tempdir().unwrap();
            std::fs::write(d.path().join(".env"), "SEARXNG_URL=http://127.0.0.1:1").unwrap();
            let c = ctx_with(d.path(), json!({"web": web}));
            let r: Value = serde_json::from_str(&web_search(&c, "x", 5).await).unwrap();
            assert_eq!(r["success"], false);
            r["error"].as_str().unwrap().to_owned()
        };
        let e = run(json!({"keyless_rescue": false})).await;
        assert!(e.contains("SearXNG") && !e.contains("rescue"), "{e}");
        let e = run(
            json!({"provider_tier": {"parallel": "paid", "exa": "paid", "firecrawl": "paid",
            "keenable": "paid", "startpage": "paid", "duckduckgo": "paid"}}),
        )
        .await;
        assert!(
            e.contains("SearXNG")
                && e.contains("keyless rescue also failed: All keyless web providers are pinned to paid tiers."),
            "{e}"
        );
    }

    #[tokio::test]
    async fn search_validation() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx_with(d.path(), json!({"web": {"search_backend": "nope"}}));
        let e = handle_search(c.clone(), json!({"query": "  "}))
            .await
            .unwrap();
        assert!(
            e.contains("web_search needs a non-empty 'query' string.")
                && e.contains("\"success\": false")
        );
        let r: Value =
            serde_json::from_str(&handle_search(c, json!({"query": "x"})).await.unwrap()).unwrap();
        assert_eq!(
            r["error"],
            "web is configured to use 'nope' (set via hermes tools), but no registered web search provider has that name. Run 'hermes tools' to change it."
        );
    }
}
