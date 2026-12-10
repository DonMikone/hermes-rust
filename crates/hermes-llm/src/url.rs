//! Base-URL predicates with upstream `utils/urls.py` semantics (urlparse-compatible, scheme optional).

/// Parsed `scheme://user@host:port/path?query#fragment` (urlparse subset).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub scheme: &'a str,
    pub netloc: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub fragment: &'a str,
}

/// `urlparse(raw if "://" in raw else "//" + raw)`; `None` for blank input.
pub fn parse(base_url: &str) -> Option<Parsed<'_>> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return None;
    }
    let (scheme, rest) = match raw.find("://") {
        Some(i) => (&raw[..i], &raw[i + 3..]),
        None => ("", raw.strip_prefix("//").unwrap_or(raw)),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    let mut tail = &rest[end..];
    let mut fragment = "";
    if let Some(i) = tail.find('#') {
        fragment = &tail[i + 1..];
        tail = &tail[..i];
    }
    let (path, query) = match tail.find('?') {
        Some(i) => (&tail[..i], &tail[i + 1..]),
        None => (tail, ""),
    };
    Some(Parsed {
        scheme,
        netloc,
        path,
        query,
        fragment,
    })
}

impl Parsed<'_> {
    fn hostinfo(&self) -> &str {
        self.netloc.rsplit('@').next().unwrap_or("")
    }

    /// Lowercased hostname without a trailing dot (`""` when absent).
    pub fn hostname(&self) -> String {
        let hi = self.hostinfo();
        let host = if let Some(rest) = hi.strip_prefix('[') {
            rest.split(']').next().unwrap_or("")
        } else {
            hi.split(':').next().unwrap_or("")
        };
        host.to_ascii_lowercase().trim_end_matches('.').to_string()
    }

    /// Explicit port: `Ok(None)` when absent, `Err(())` when malformed (Python raises ValueError).
    #[allow(clippy::result_unit_err)]
    pub fn port(&self) -> Result<Option<u16>, ()> {
        let hi = self.hostinfo();
        let port = if hi.starts_with('[') {
            hi.split(']').nth(1).and_then(|r| r.strip_prefix(':'))
        } else {
            hi.split_once(':').map(|(_, p)| p)
        };
        match port {
            None | Some("") => Ok(None),
            Some(p) => p.parse::<u16>().map(Some).map_err(|_| ()),
        }
    }

    pub fn has_userinfo(&self) -> bool {
        self.netloc.contains('@')
    }
}

/// `base_url_hostname`.
pub fn hostname(base_url: &str) -> String {
    parse(base_url).map(|p| p.hostname()).unwrap_or_default()
}

/// `base_url_path`: lowercased path without the trailing slash.
pub fn path(base_url: &str) -> String {
    parse(base_url)
        .map(|p| {
            p.path
                .to_ascii_lowercase()
                .trim_end_matches('/')
                .to_string()
        })
        .unwrap_or_default()
}

/// `base_url_host_matches`: host equals `domain` or is a subdomain of it.
pub fn host_matches(base_url: &str, domain: &str) -> bool {
    let host = hostname(base_url);
    let domain = domain.trim().to_ascii_lowercase();
    let domain = domain.trim_end_matches('.');
    !host.is_empty()
        && !domain.is_empty()
        && (host == domain
            || (host.len() > domain.len()
                && host.ends_with(domain)
                && host.as_bytes()[host.len() - domain.len() - 1] == b'.'))
}

/// `base_url_origin`: `(scheme, host, effective port)`, `("", "", 0)` on no host / bad port.
pub fn origin(base_url: &str) -> (String, String, u16) {
    let Some(p) = parse(base_url) else {
        return Default::default();
    };
    let host = p.hostname();
    if host.is_empty() {
        return Default::default();
    }
    let scheme = p.scheme.to_ascii_lowercase();
    match p.port() {
        Err(()) => Default::default(),
        Ok(Some(port)) => (scheme, host, port),
        Ok(None) => {
            let port = match scheme.as_str() {
                "https" => 443,
                "http" => 80,
                _ => 0,
            };
            (scheme, host, port)
        }
    }
}

/// `model_metadata.is_local_endpoint`: loopback, container DNS, unqualified/mDNS hosts, RFC 1918,
/// link-local and Tailscale CGNAT.
pub fn is_local_endpoint(base_url: &str) -> bool {
    let Some(p) = parse(base_url) else {
        return false;
    };
    let host = p.hostname();
    if ["localhost", "127.0.0.1", "::1", "0.0.0.0"].contains(&host.as_str())
        || [
            ".docker.internal",
            ".containers.internal",
            ".lima.internal",
            ".local",
        ]
        .iter()
        .any(|s| host.ends_with(s))
        || (!host.is_empty() && !host.contains('.') && !host.contains(':'))
    {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                let [a, b, ..] = v4.octets();
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || (a == 100 && (64..=127).contains(&b))
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    match (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
        (Ok(a), Ok(b)) => {
            a == 10
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 100 && (64..=127).contains(&b))
        }
        _ => false,
    }
}

/// `route_identity.normalize_route_base_url` (lowercased scheme/host, default port and trailing
/// slash dropped, fragment removed).
pub fn normalize_route(base_url: &str) -> String {
    let raw = base_url;
    if raw.is_empty() || raw.chars().any(|c| (c as u32) <= 0x20) {
        return raw.to_string();
    }
    let had_query = raw.split('#').next().unwrap_or("").contains('?');
    let Some(p) = parse(raw).filter(|p| !p.scheme.is_empty()) else {
        return raw.to_string();
    };
    let host = p.hostname();
    if host.is_empty() {
        return raw.to_string();
    }
    let Ok(port) = p.port() else {
        return raw.to_string();
    };
    let scheme = p.scheme.to_ascii_lowercase();
    let mut h = if p.hostinfo().starts_with('[') || host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    if let Some(port) = port
        && !matches!((scheme.as_str(), port), ("http", 80) | ("https", 443))
    {
        h = format!("{h}:{port}");
    }
    if let Some((user, _)) = p.netloc.rsplit_once('@') {
        h = format!("{user}@{h}");
    }
    let mut path = p.path;
    if path.ends_with('/') && !had_query {
        path = &path[..path.len() - 1];
    }
    let mut out = format!("{scheme}://{h}{path}");
    if !p.query.is_empty() {
        out.push('?');
        out.push_str(p.query);
    } else if had_query {
        out.push('?');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_matching_rejects_lookalikes() {
        assert!(host_matches(
            "https://openrouter.ai/api/v1",
            "openrouter.ai"
        ));
        assert!(host_matches("api.moonshot.ai", "moonshot.ai"));
        assert!(!host_matches("https://evil.com/moonshot.ai", "moonshot.ai"));
        assert!(!host_matches("https://moonshot.ai.evil", "moonshot.ai"));
        assert!(!host_matches("https://xmoonshot.ai", "moonshot.ai"));
        assert_eq!(
            hostname("HTTPS://API.Anthropic.com./v1"),
            "api.anthropic.com"
        );
    }

    #[test]
    fn origin_defaults_and_bad_port() {
        assert_eq!(origin("https://h/v1"), ("https".into(), "h".into(), 443));
        assert_eq!(origin("http://h:99999"), Default::default());
    }

    #[test]
    fn local_endpoints() {
        for u in [
            "http://127.0.0.1:1234/v1",
            "http://localhost:11434",
            "http://ollama:11434",
            "http://box.local",
            "http://192.168.1.5/v1",
            "http://100.100.1.1",
            "http://host.docker.internal:8000",
        ] {
            assert!(is_local_endpoint(u), "{u}");
        }
        assert!(!is_local_endpoint("https://api.openai.com/v1"));
    }

    #[test]
    fn route_normalization() {
        assert_eq!(
            normalize_route("HTTPS://Api.X.com:443/v1/"),
            "https://api.x.com/v1"
        );
        assert_eq!(normalize_route("http://h:8080/v1"), "http://h:8080/v1");
    }
}
