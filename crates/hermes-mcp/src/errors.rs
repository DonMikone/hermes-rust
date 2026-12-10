//! MCP error taxonomy and classification (port of `tools/mcp/errors.py`).

use std::fmt;

use serde_json::Value;

use crate::util::sanitize_error;

pub(crate) const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const JSONRPC_INTERNAL_ERROR: i64 = -32603;
pub(crate) const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
const TS_SESSION_GATE_CODE: i64 = -32000;

/// Every failure the client surfaces. The variant replaces Python's exception class, so the
/// classifiers below check structure first and message markers second, like upstream.
#[derive(Debug, Clone)]
pub enum McpError {
    /// JSON-RPC error object answered by the server.
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// Non-2xx HTTP answer that carried no JSON-RPC error body.
    Http {
        status: u16,
        method: String,
        url: String,
        body: String,
    },
    /// The transport closed (EOF, connection reset, session terminated).
    Closed(String),
    /// A request or connect deadline elapsed.
    Timeout(String),
    /// OAuth flow failure or a non-interactive context that would need a browser.
    Auth(String),
    /// 401/403 on a connect carrying configured header credentials.
    CredentialsRejected { status: u16, message: String },
    /// A 2xx answer that is not an MCP endpoint (e.g. `text/html`).
    NonMcpEndpoint(String),
    /// `url` is not parseable http(s).
    InvalidUrl(String),
    /// Missing executable or file (`FileNotFoundError`).
    NotFound { path: String, message: String },
    /// A stdio server's native addon built for another Node ABI.
    NodeAbi(String),
    /// The stdio child exited; `in_flight` when that happened after dispatch.
    StdioExited { in_flight: bool, message: String },
    /// Anything else (`RuntimeError`, `ValueError`).
    Other(String),
}

impl McpError {
    pub(crate) fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    /// Python exception class name the upstream messages embed.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Rpc { .. } => "MCPError",
            Self::Http { .. } => "HTTPStatusError",
            Self::Closed(_) => "ClosedResourceError",
            Self::Timeout(_) => "TimeoutError",
            Self::Auth(_) => "OAuthFlowError",
            Self::CredentialsRejected { .. } => "McpCredentialsRejectedError",
            Self::NonMcpEndpoint(_) => "NonMcpEndpointError",
            Self::InvalidUrl(_) => "InvalidMcpUrlError",
            Self::NotFound { .. } => "FileNotFoundError",
            Self::NodeAbi(_) => "NodeAbiMismatchError",
            Self::StdioExited { .. } => "_StdioChildExited",
            Self::Other(_) => "RuntimeError",
        }
    }

    pub fn rpc_code(&self) -> Option<i64> {
        match self {
            Self::Rpc { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } | Self::CredentialsRejected { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc { message, .. } => f.write_str(message),
            Self::Http {
                status,
                method,
                url,
                body,
            } => {
                write!(f, "HTTP {status} from {method} {url}")?;
                if !body.is_empty() {
                    write!(f, ": {body}")?;
                }
                Ok(())
            }
            Self::Closed(m)
            | Self::Timeout(m)
            | Self::Auth(m)
            | Self::NonMcpEndpoint(m)
            | Self::InvalidUrl(m)
            | Self::NodeAbi(m)
            | Self::Other(m) => f.write_str(m),
            Self::CredentialsRejected { message, .. }
            | Self::NotFound { message, .. }
            | Self::StdioExited { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for McpError {}

/// `str(exc)` or the class name for an empty message (`models.py::_exc_str`).
pub(crate) fn exc_str(err: &McpError) -> String {
    let text = err.to_string();
    let text = text.trim();
    if text.is_empty() {
        err.type_name().to_owned()
    } else {
        text.to_owned()
    }
}

/// OAuth failure, or HTTP 401 (`errors.py::_is_auth_error`).
pub fn is_auth_error(err: &McpError) -> bool {
    matches!(err, McpError::Auth(_)) || matches!(err, McpError::Http { status: 401, .. })
}

/// `'permanent'` vs `'transient'` (`errors.py::_classify_mcp_failure`).
pub fn is_permanent(err: &McpError) -> bool {
    is_auth_error(err)
        || matches!(
            err,
            McpError::NonMcpEndpoint(_)
                | McpError::CredentialsRejected { .. }
                | McpError::InvalidUrl(_)
                | McpError::NotFound { .. }
                | McpError::NodeAbi(_)
                | McpError::Http {
                    status: 401 | 403,
                    ..
                }
        )
}

/// JSON-RPC method-not-found, structurally or by message (`errors.py:113`).
pub fn is_method_not_found(err: &McpError) -> bool {
    if err.rpc_code() == Some(JSONRPC_METHOD_NOT_FOUND) {
        return true;
    }
    let msg = err.to_string().to_lowercase();
    [
        "-32601",
        "method not found",
        "unknown method",
        "not found: ping",
    ]
    .iter()
    .any(|m| msg.contains(m))
}

const SESSION_EXPIRED_MARKERS: &[&str] = &[
    "invalid or expired session",
    "expired session",
    "session expired",
    "session not found",
    "unknown session",
    "session terminated",
    "closedresourceerror",
    "closed resource",
    "transport is closed",
    "connection closed",
    "broken pipe",
    "end of file",
];

/// Transport session expiry / dead transport (`errors.py::_is_session_expired_error`).
pub fn is_session_expired(err: &McpError) -> bool {
    if matches!(err, McpError::Closed(_)) || err.rpc_code() == Some(404) {
        return true;
    }
    let msg = err.to_string().to_lowercase();
    SESSION_EXPIRED_MARKERS.iter().any(|m| msg.contains(m))
}

/// The TS SDK's HTTP session gate (`errors.py::_is_ts_session_gate_error`).
pub fn is_ts_session_gate(err: &McpError) -> bool {
    match err {
        McpError::Rpc { code, message, .. } => {
            *code == TS_SESSION_GATE_CODE
                && matches!(
                    message.trim().to_lowercase().as_str(),
                    "bad request: no valid session id provided"
                        | "bad request: server not initialized"
                )
        }
        _ => false,
    }
}

/// 400-family rejection of the initialize POST, or the opaque -32603 (`errors.py:154`).
pub fn is_streamable_http_rejection(err: &McpError) -> bool {
    match err {
        McpError::Http { status, .. } => matches!(status, 400 | 405 | 406 | 411),
        McpError::Rpc { code, message, .. } => {
            *code == JSONRPC_INTERNAL_ERROR
                && message
                    .to_lowercase()
                    .contains("server returned an error response")
        }
        _ => false,
    }
}

/// Generic tool-error text naming the root cause (`errors.py::_mcp_call_failed_message`).
pub fn call_failed_message(err: &McpError) -> String {
    sanitize_error(&format!(
        "MCP call failed: {}: {}",
        err.type_name(),
        exc_str(err)
    ))
}

/// Actionable short connect-error message (`errors.py::_format_connect_error`).
pub fn format_connect_error(err: &McpError) -> String {
    match err {
        McpError::NodeAbi(m) => sanitize_error(m),
        McpError::NotFound { path, .. } => {
            let mut message = format!("missing executable '{path}'");
            let base = std::path::Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if matches!(base, "npx" | "npm" | "node") {
                message.push_str(
                    " (ensure Node.js is installed and PATH includes its bin directory, \
                     or set mcp_servers.<name>.command to an absolute path and include \
                     that directory in mcp_servers.<name>.env.PATH)",
                );
            }
            sanitize_error(&message)
        }
        other => sanitize_error(&exc_str(other)),
    }
}

/// Validate a remote `url` (`errors.py::_validate_remote_mcp_url`).
pub fn validate_remote_url(server: &str, url: Option<&Value>) -> Result<String, McpError> {
    let bad = |detail: String| {
        McpError::InvalidUrl(format!(
            "Invalid MCP URL for '{server}': {}",
            sanitize_error(&detail)
        ))
    };
    let url = match url {
        Some(Value::String(s)) => s,
        Some(other) => {
            return Err(bad(format!(
                "expected a string, got {}",
                py_type_name(other)
            )));
        }
        None => return Err(bad("expected a string, got NoneType".into())),
    };
    let stripped = url.trim();
    if stripped.is_empty() {
        return Err(bad("empty url".into()));
    }
    let (scheme, rest) = match stripped.split_once(':') {
        Some((s, r)) if s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) => {
            (s.to_lowercase(), r)
        }
        _ => (String::new(), stripped),
    };
    if scheme != "http" && scheme != "https" {
        return Err(bad(format!(
            "scheme must be http or https, got '{scheme}' ('{stripped}')"
        )));
    }
    let netloc = rest
        .strip_prefix("//")
        .map(|r| r.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    if netloc.is_empty() {
        return Err(bad(format!("missing host ('{stripped}')")));
    }
    let host_port = netloc.rsplit('@').next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(bad(format!("missing hostname ('{stripped}')")));
    }
    Ok(stripped.to_owned())
}

pub(crate) fn py_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Remedy-naming error when stderr shows a Node native-addon ABI mismatch (`errors.py::node_abi_error`).
// ponytail: no Hermes-managed Node (`pm`) in hermes-rs, so the remedy is always the generic
// `npm rebuild` hint; upgrade path: add the managed-node lookup when a package manager lands.
pub fn node_abi_error(server: &str, stderr: &str) -> Option<McpError> {
    if !(stderr.contains("NODE_MODULE_VERSION") || stderr.contains("ERR_DLOPEN_FAILED")) {
        return None;
    }
    static MODULE_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"'([^'\n]+?\.node)'|(\S+?\.node):").expect("regex")
    });
    static VERSIONS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?s)using\s+NODE_MODULE_VERSION (\d+)\..*?requires\s+NODE_MODULE_VERSION (\d+)",
        )
        .expect("regex")
    });
    let module = MODULE_PATH
        .captures(stderr)
        .and_then(|c| c.get(1).or_else(|| c.get(2)))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();
    let built = match VERSIONS.captures(stderr) {
        Some(c) => format!(
            "NODE_MODULE_VERSION {}; the running Node needs {}",
            &c[1], &c[2]
        ),
        None => "it does not load under the running Node".to_owned(),
    };
    let shown = if module.is_empty() {
        "see logs/mcp-stderr.log"
    } else {
        module.as_str()
    };
    Some(McpError::NodeAbi(format!(
        "native addon built for a different Node.js ({built}): {shown}. Rebuild the server under the Node \
         it runs on: in the server's package directory run npm rebuild, then run `hermes mcp test {server}`"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn url_validation() {
        assert_eq!(
            validate_remote_url("s", Some(&json!("https://api.example.com/mcp"))).unwrap(),
            "https://api.example.com/mcp"
        );
        assert_eq!(
            validate_remote_url("s", Some(&json!("http://127.0.0.1:8080/mcp"))).unwrap(),
            "http://127.0.0.1:8080/mcp"
        );
        for bad in [
            "ftp://example.com/mcp",
            "javascript:alert(1)",
            "http:///missing-host",
            "",
            "http://:8080",
        ] {
            assert!(
                matches!(
                    validate_remote_url("s", Some(&json!(bad))),
                    Err(McpError::InvalidUrl(_))
                ),
                "{bad}"
            );
        }
        assert!(
            validate_remote_url("s", Some(&json!(5)))
                .unwrap_err()
                .to_string()
                .contains("expected a string, got int")
        );
    }

    #[test]
    fn failure_classification() {
        assert!(is_permanent(&McpError::CredentialsRejected {
            status: 401,
            message: "401 Unauthorized".into()
        }));
        assert!(is_permanent(&McpError::Http {
            status: 401,
            method: "POST".into(),
            url: "u".into(),
            body: String::new()
        }));
        assert!(!is_permanent(&McpError::Timeout("timed out".into())));
        assert!(!is_permanent(&McpError::Other("connection refused".into())));
        assert!(is_streamable_http_rejection(&McpError::Http {
            status: 405,
            method: "POST".into(),
            url: "u".into(),
            body: String::new()
        }));
        assert!(!is_streamable_http_rejection(&McpError::Http {
            status: 500,
            method: "POST".into(),
            url: "u".into(),
            body: String::new()
        }));
        assert!(is_method_not_found(&McpError::Other(
            "Unknown method: ping".into()
        )));
        assert!(is_session_expired(&McpError::Other(
            "upstream said: Session terminated".into()
        )));
        assert!(!is_session_expired(&McpError::Other(
            "bad arguments".into()
        )));
    }

    #[test]
    fn node_abi_detection() {
        assert!(
            node_abi_error(
                "srv",
                "compiled against a different Node.js version using NODE_MODULE_VERSION 115"
            )
            .is_some()
        );
        assert!(node_abi_error("srv", "ordinary error").is_none());
        let abi = node_abi_error(
            "sqlite_mcp",
            "Error: The module '/tmp/better-sqlite3/build/Release/better_sqlite3.node' was compiled against \
             a different Node.js version using NODE_MODULE_VERSION 127. This version of Node.js requires NODE_MODULE_VERSION 131.",
        )
        .unwrap()
        .to_string();
        assert!(abi.contains("127") && abi.contains("131") && abi.contains("better_sqlite3.node"));
    }

    #[test]
    fn connect_error_for_missing_npx_names_the_fix() {
        let err = McpError::NotFound {
            path: "npx".into(),
            message: "No such file".into(),
        };
        assert!(
            format_connect_error(&err)
                .starts_with("missing executable 'npx' (ensure Node.js is installed")
        );
    }
}
