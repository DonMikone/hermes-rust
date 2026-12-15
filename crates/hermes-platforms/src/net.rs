//! SSRF-checked HTTP GET (`gateway/platforms/helpers.py::ssrf_checked_aiohttp_get` +
//! `read_httpx_body_with_limit`): redirects are followed by hand so every hop is vetted.

use hermes_core::Config;
use std::time::Duration;

const MAX_REDIRECTS: usize = 10;
const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// `Refused`: an SSRF-blocked hop, a credential-bearing cross-origin hop, too many redirects or
/// the byte cap (a retry would repeat it). `Transient`: network errors and timeouts.
#[derive(Debug)]
pub(crate) enum NetError {
    Refused(String),
    Transient(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Refused(m) | NetError::Transient(m) => f.write_str(m),
        }
    }
}

/// A client that never follows redirects on its own (for [`ssrf_get`]).
pub(crate) fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

fn origin(u: &reqwest::Url) -> (String, Option<String>, Option<u16>) {
    (
        u.scheme().to_string(),
        u.host_str().map(str::to_lowercase),
        u.port_or_known_default(),
    )
}

/// GET `url` with every hop checked by `is_safe_url` (`first_hop_vetted` skips the first, for a
/// caller that vetted it another way). `auth` is an `Authorization` value; a cross-origin hop
/// with it is refused. One `timeout` covers the whole chain and the body. The body is read only
/// for status < 400, capped at `max_bytes` (0 = no cap). → `(status, content-type, body)`.
pub(crate) async fn ssrf_get(
    http: &reqwest::Client,
    config: &Config,
    url: &str,
    auth: Option<&str>,
    first_hop_vetted: bool,
    max_bytes: u64,
    timeout: Duration,
) -> Result<(u16, Option<String>, Vec<u8>), NetError> {
    let run = async {
        let mut current =
            reqwest::Url::parse(url).map_err(|e| NetError::Refused(format!("invalid URL: {e}")))?;
        let source = origin(&current);
        for hop in 0..=MAX_REDIRECTS {
            if (hop > 0 || !first_hop_vetted)
                && !hermes_tools::web::is_safe_url_with(config, current.as_str()).await
            {
                return Err(NetError::Refused(
                    "Blocked URL targeting a private or internal address".into(),
                ));
            }
            if auth.is_some() && origin(&current) != source {
                return Err(NetError::Refused(
                    "Blocked credential-bearing cross-origin redirect".into(),
                ));
            }
            let mut rb = http.get(current.clone());
            if let Some(a) = auth {
                rb = rb.header("Authorization", a);
            }
            let mut resp = rb
                .send()
                .await
                .map_err(|e| NetError::Transient(e.to_string()))?;
            let status = resp.status().as_u16();
            if REDIRECT_STATUSES.contains(&status)
                && let Some(next) = resp
                    .headers()
                    .get("Location")
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| current.join(l).ok())
            {
                current = next;
                continue;
            }
            let ct = resp
                .headers()
                .get("Content-Type")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.split(';').next().unwrap_or("").trim().to_lowercase());
            if status >= 400 {
                return Ok((status, ct, Vec::new()));
            }
            let too_large = |size: u64| {
                NetError::Refused(format!(
                    "Inbound media payload is too large ({size} bytes > {max_bytes} bytes)"
                ))
            };
            if max_bytes > 0
                && let Some(l) = resp.content_length().filter(|l| *l > max_bytes)
            {
                return Err(too_large(l));
            }
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| NetError::Transient(e.to_string()))?
            {
                body.extend_from_slice(&chunk);
                if max_bytes > 0 && body.len() as u64 > max_bytes {
                    return Err(too_large(body.len() as u64));
                }
            }
            return Ok((status, ct, body));
        }
        Err(NetError::Refused("Too many redirects".into()))
    };
    tokio::time::timeout(timeout, run)
        .await
        .unwrap_or_else(|_| Err(NetError::Transient("timed out".into())))
}
