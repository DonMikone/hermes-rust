//! Secret redaction for tool output (`agent/redact.py::redact_sensitive_text`).
//!
//! ponytail: covers the credential shapes that dominate real leaks — vendor-prefixed tokens
//! (the full upstream prefix table), private-key blocks, ENV/JSON/YAML secret assignments,
//! `Authorization:` headers, DB connection-string and bare-token URL userinfo, JWTs and
//! Telegram bot tokens. Upstream's long tail (CLI flag values, labelled field dumps, Python
//! reprs, form bodies, phone numbers, control-char-split tokens) is not ported; extend here
//! when a leak shape shows up.

use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};

const PREFIX_PATTERNS: &[&str] = &[
    r"sk-[A-Za-z0-9_-](?:\.?[A-Za-z0-9_-]){9,}",
    r"ctx7sk-[A-Za-z0-9_-]{10,}",
    r"ghp_[A-Za-z0-9]{10,}",
    r"github_pat_[A-Za-z0-9_]{10,}",
    r"gho_[A-Za-z0-9]{10,}",
    r"ghu_[A-Za-z0-9]{10,}",
    r"ghs_[A-Za-z0-9]{10,}",
    r"ghr_[A-Za-z0-9]{10,}",
    r"xapp-\d+-[A-Za-z0-9-]{10,}",
    r"xox[baprs]-[A-Za-z0-9-]{10,}",
    r"AIza[A-Za-z0-9_-]{30,}",
    r"GOCSPX-[A-Za-z0-9_-]{8,}",
    r"ya29\.(?:[a-z]\.)?[A-Za-z0-9_-]{20,}",
    r"AQ\.[A-Za-z0-9_-]{40,}",
    r"1//0[A-Za-z0-9_-]{20,}",
    r"pplx-[A-Za-z0-9]{10,}",
    r"fal_[A-Za-z0-9_-]{10,}",
    r"fc-[A-Za-z0-9]{10,}",
    r"bb_live_[A-Za-z0-9_-]{10,}",
    r"gAAAA[A-Za-z0-9_=-]{20,}",
    r"AKIA[A-Z0-9]{16}",
    r"sk_live_[A-Za-z0-9]{10,}",
    r"sk_test_[A-Za-z0-9]{10,}",
    r"rk_live_[A-Za-z0-9]{10,}",
    r"SG\.[A-Za-z0-9_-]{22,}\.[A-Za-z0-9_-]{10,}",
    r"hf_[A-Za-z0-9]{10,}",
    r"r8_[A-Za-z0-9]{10,}",
    r"npm_[A-Za-z0-9]{10,}",
    r"pypi-[A-Za-z0-9_-]{10,}",
    r"dop_v1_[A-Za-z0-9]{10,}",
    r"doo_v1_[A-Za-z0-9]{10,}",
    r"am_(?:org_)?[A-Za-z0-9]{20,}",
    r"sk_[A-Za-z0-9_]{10,}",
    r"tvly-(?:[A-Za-z0-9]{1,8}-){0,3}[A-Za-z0-9]{10,}",
    r"exa_[A-Za-z0-9]{10,}",
    r"gsk_[A-Za-z0-9]{10,}",
    r"syt_[A-Za-z0-9]{10,}",
    r"retaindb_[A-Za-z0-9]{10,}",
    r"hsk-[A-Za-z0-9]{10,}",
    r"mem0_[A-Za-z0-9]{10,}",
    r"brv_[A-Za-z0-9]{10,}",
    r"xai-[A-Za-z0-9]{30,}",
    r"ntn_[A-Za-z0-9]{10,}",
    r"fw-[A-Za-z0-9]{30,}",
    r"fw_[A-Za-z0-9]{30,}",
    r"fpk_[A-Za-z0-9]{30,}",
    r"glpat-[A-Za-z0-9_\-]{10,}",
    r"gloas-[A-Za-z0-9_\-]{10,}",
    r"gldt-[A-Za-z0-9_\-]{10,}",
    r"glrt-[A-Za-z0-9_.\-]{10,}",
    r"glrtr-[A-Za-z0-9_.\-]{10,}",
    r"glcbt-[A-Za-z0-9_\-]{10,}",
    r"glptt-[A-Za-z0-9_\-]{10,}",
    r"glft-[A-Za-z0-9_\-]{10,}",
    r"glimt-[A-Za-z0-9_\-]{10,}",
    r"glagent-[A-Za-z0-9_\-]{10,}",
    r"glsoat-[A-Za-z0-9_\-]{10,}",
    r"glffct-[A-Za-z0-9_\-]{10,}",
    r"glwt-[A-Za-z0-9_\-]{10,}",
    r"GR1348941[A-Za-z0-9_\-]{10,}",
    r"glsa_[A-Za-z0-9]{10,}(?:_[A-Fa-f0-9]{8})?",
    r"glc_eyJ[A-Za-z0-9+/]{29,}={0,3}",
    r"pk-lf-[A-Za-z0-9\-]{8,}",
];

/// Literal leading prefix of each pattern (the `«redacted:<prefix>…»` label).
fn prefix_label(token: &str) -> Option<&'static str> {
    static LABELS: LazyLock<Vec<String>> = LazyLock::new(|| {
        let mut v: Vec<String> = PREFIX_PATTERNS
            .iter()
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/'))
                    .collect::<String>()
                    .replace('\\', "")
            })
            .filter(|s: &String| !s.is_empty())
            .collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.len()));
        v
    });
    LABELS
        .iter()
        .find(|l| token.starts_with(l.as_str()))
        .map(String::as_str)
}

static PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?:{})", PREFIX_PATTERNS.join("|"))).unwrap());
static PRIVATE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN[A-Z ]*PRIVATE KEY-----[\s\S]*?-----END[A-Z ]*PRIVATE KEY-----").unwrap()
});
static PGP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN PGP PRIVATE KEY BLOCK-----[\s\S]*?-----END PGP PRIVATE KEY BLOCK-----")
        .unwrap()
});
static AGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AGE-SECRET-KEY-1[0-9A-Z]{20,}").unwrap());
static ENV_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)([A-Z0-9_]{0,50}(?:API_?KEY|KEY|TOKEN|SECRET|PASSWORD|PASSWD|PASS|PW|CREDENTIAL|AUTH)[A-Z0-9_]{0,50})\s*=\s*(['"]?)(\S+)"#).unwrap()
});
static JSON_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)("(?:api_?key|apikey|token|access_token|refresh_token|secret|client_secret|password|passwd|auth_token|bearer|private_key)")\s*:\s*"([^"]+)""#).unwrap()
});
static YAML_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r##"(?im)^(\s*[A-Za-z0-9_.-]*(?:api_?key|token|secret|password|passwd|credential)[A-Za-z0-9_.-]*\s*:\s*)(['"]?)([^\s'"#][^\s'"]*)(['"]?)\s*$"##).unwrap()
});
static AUTH_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(authorization\s*:\s*(?:bearer|basic|token)\s+)([A-Za-z0-9._~+/=-]{8,})")
        .unwrap()
});
static DB_CONNSTR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)((?:postgres(?:ql)?|mysql|mongodb(?:\+srv)?|rediss?|amqps?)://[^:\s]*:)([^@\s]+)(@)",
    )
    .unwrap()
});
static URL_BARE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"((?:https?|wss?|git|ssh|ftp|ftps|sftp)://)([^\s:@/"]{8,})(@)"#).unwrap()
});
static JWT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"eyJ[A-Za-z0-9_-]{10,}(?:\.[A-Za-z0-9_=-]{4,}){0,2}").unwrap());
static TELEGRAM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(bot)?(\d{8,}):([-A-Za-z0-9_]{30,})").unwrap());

/// `mask_secret(head, tail, floor)`.
pub fn mask_secret(value: &str, head: usize, tail: usize, floor: usize) -> String {
    let n = value.chars().count();
    if n == 0 {
        return String::new();
    }
    if n < floor {
        return "***".into();
    }
    let h: String = value.chars().take(head).collect();
    let t: String = value.chars().skip(n - tail).collect();
    format!("{h}...{t}")
}

/// `_mask_token`: 6 head / 4 tail, 18-char floor.
pub fn mask_token(token: &str) -> String {
    if token.is_empty() {
        "***".into()
    } else {
        mask_secret(token, 6, 4, 18)
    }
}

/// `_mask_token_nonreusable`: a sentinel naming only the credential kind.
pub fn mask_token_nonreusable(token: &str) -> String {
    match prefix_label(token) {
        Some(l) => format!("«redacted:{l}…»"),
        None => "«redacted-secret»".into(),
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Redaction switch (`HERMES_REDACT_SECRETS`, default on).
fn enabled() -> bool {
    std::env::var("HERMES_REDACT_SECRETS")
        .map(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(true)
}

/// Options of `redact_sensitive_text`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Redact {
    pub force: bool,
    pub code_file: bool,
    pub file_read: bool,
    pub secret_file: bool,
}

/// `redact_sensitive_text(text, ...)`.
pub fn redact_sensitive_text(text: &str, opts: Redact) -> String {
    if text.is_empty() || !(opts.force || enabled()) {
        return text.to_owned();
    }
    let code_file = (opts.code_file || opts.file_read) && !opts.secret_file;
    let mask = |t: &str| {
        if opts.file_read {
            mask_token_nonreusable(t)
        } else {
            mask_token(t)
        }
    };
    let mut out = text.to_owned();
    if out.contains("-----BEGIN") && out.contains("-----END") {
        out = PRIVATE_KEY_RE
            .replace_all(&out, "[REDACTED PRIVATE KEY]")
            .into_owned();
    }
    if out.contains("END PGP PRIVATE KEY BLOCK") {
        out = PGP_RE
            .replace_all(&out, "[REDACTED PRIVATE KEY]")
            .into_owned();
    }
    if out.contains("AGE-SECRET-KEY-1") {
        out = AGE_RE
            .replace_all(&out, "[REDACTED PRIVATE KEY]")
            .into_owned();
    }
    // Vendor prefixes: a match glued to a preceding word char is an identifier, not a token.
    let mut res = String::with_capacity(out.len());
    let mut last = 0;
    for m in PREFIX_RE.find_iter(&out) {
        let glued = out[..m.start()]
            .chars()
            .next_back()
            .is_some_and(is_word_char);
        if glued {
            continue;
        }
        res.push_str(&out[last..m.start()]);
        res.push_str(&mask(m.as_str()));
        last = m.end();
    }
    res.push_str(&out[last..]);
    out = res;

    if !code_file {
        let nonreusable = opts.file_read;
        let m = |v: &str| {
            if nonreusable {
                mask_token_nonreusable(v)
            } else {
                mask_token(v)
            }
        };
        out = ENV_ASSIGN_RE
            .replace_all(&out, |c: &Captures| {
                let v = c[3].trim_end_matches(['\'', '"']);
                if is_marker(v) || v.starts_with('$') {
                    return c[0].to_owned();
                }
                let q = &c[2];
                format!("{}={q}{}{q}", &c[1], m(v))
            })
            .into_owned();
        out = JSON_FIELD_RE
            .replace_all(&out, |c: &Captures| {
                if is_marker(&c[2]) {
                    c[0].to_owned()
                } else {
                    format!("{}: \"{}\"", &c[1], m(&c[2]))
                }
            })
            .into_owned();
        out = YAML_ASSIGN_RE
            .replace_all(&out, |c: &Captures| {
                let v = &c[3];
                if is_marker(v)
                    || v.starts_with('$')
                    || matches!(
                        v.to_lowercase().as_str(),
                        "true" | "false" | "null" | "none" | "yes" | "no" | "on" | "off"
                    )
                {
                    return c[0].to_owned();
                }
                format!("{}{}{}{}", &c[1], &c[2], m(v), &c[4])
            })
            .into_owned();
    }
    if out.to_ascii_lowercase().contains("authorization") {
        out = AUTH_HEADER_RE
            .replace_all(&out, |c: &Captures| {
                format!("{}{}", &c[1], mask_token(&c[2]))
            })
            .into_owned();
    }
    if out.contains(':') {
        out = TELEGRAM_RE
            .replace_all(&out, |c: &Captures| {
                let start = c.get(0).map_or(0, |m| m.start());
                if text_before_is_word(&out, start) {
                    return c[0].to_owned();
                }
                format!("{}{}:***", c.get(1).map_or("", |m| m.as_str()), &c[2])
            })
            .into_owned();
    }
    if out.contains("://") {
        out = DB_CONNSTR_RE
            .replace_all(&out, |c: &Captures| {
                let pw = &c[2];
                if code_file && pw.starts_with('{') && pw.ends_with('}') {
                    return c[0].to_owned();
                }
                format!("{}***{}", &c[1], &c[3])
            })
            .into_owned();
        out = URL_BARE_TOKEN_RE
            .replace_all(&out, "${1}***${3}")
            .into_owned();
    }
    if out.contains("eyJ") {
        out = JWT_RE
            .replace_all(&out, |c: &Captures| mask_token(&c[0]))
            .into_owned();
    }
    out
}

fn text_before_is_word(s: &str, at: usize) -> bool {
    s[..at]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}
static STRICT_URL_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"([?#&;])([A-Za-z0-9_.~+%\-]+)=([^#&;\s"'<>]*(?:'[A-Za-z0-9_~+%\-][^#&;\s"'<>]*)*)"#,
    )
    .unwrap()
});
static STRICT_URL_USERINFO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"//[^/\s?#@"]+@"#).unwrap());
const SENSITIVE_QUERY_PARAMS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "token",
    "api_key",
    "apikey",
    "client_secret",
    "password",
    "auth",
    "jwt",
    "session",
    "secret",
    "key",
    "code",
    "signature",
    "x-amz-signature",
    "x-goog-signature",
    "sig",
    "usertoken",
];

/// `_is_sensitive_url_param`.
// ponytail: closed name list + secret-word affix check; upstream also applies the full JSON
// affixed-key policy (`_JSON_KEY_NAMES_FULL_RE`). Port it if a derived-text leak shows up.
fn is_sensitive_url_param(name: &str) -> bool {
    let folded = name.replace("%5F", "_").replace("%5f", "_").to_lowercase();
    let canon = if SENSITIVE_QUERY_PARAMS.contains(&folded.as_str()) {
        folded.clone()
    } else {
        folded.replace('-', "_")
    };
    if SENSITIVE_QUERY_PARAMS.contains(&canon.as_str()) {
        return true;
    }
    let words = canon.trim_end_matches("_value");
    [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "access_key",
        "private_key",
        "credential",
    ]
    .iter()
    .any(|w| words.ends_with(w) || words.starts_with(w))
}

/// `redact_derived_text` (agent/redact.py:1651): strict scrub of model-visible text derived from
/// stored conversation data (`force=True, redact_url_credentials=True`).
pub fn redact_derived_text(text: &str) -> String {
    let out = redact_sensitive_text(
        text,
        Redact {
            force: true,
            ..Default::default()
        },
    );
    let out = STRICT_URL_PARAM_RE.replace_all(&out, |c: &Captures| {
        if is_sensitive_url_param(&c[2]) {
            format!("{}{}=***", &c[1], &c[2])
        } else {
            c[0].to_owned()
        }
    });
    STRICT_URL_USERINFO_RE
        .replace_all(&out, "//***:***@")
        .into_owned()
}

fn is_marker(v: &str) -> bool {
    v == "***" || v.starts_with("«redacted") || v.starts_with("[REDACTED")
}

const ENV_FILE_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.development",
    ".env.production",
    ".env.test",
    ".env.staging",
    ".envrc",
    ".op.env",
];
const SHELL_RC_BASENAMES: &[&str] = &[
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".zlogin",
    ".zshenv",
];
const HOME_CREDENTIAL_FILES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
];

/// `_is_secret_file_arg`: the source of a read is secret-bearing.
pub fn is_secret_file_arg(arg: &str, home: &Path) -> bool {
    let mut path = arg.trim_matches(['"', '\'']).replace('\\', "/");
    let mut hermes_home = false;
    for p in ["$HERMES_HOME/", "${HERMES_HOME}/"] {
        if let Some(rest) = path.strip_prefix(p) {
            path = rest.to_owned();
            hermes_home = true;
            break;
        }
    }
    for p in ["$HOME/", "${HOME}/"] {
        if let Some(rest) = path.strip_prefix(p) {
            path = rest.to_owned();
            break;
        }
    }
    if path.contains('$') {
        return false;
    }
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase)
        .collect();
    let Some(last) = parts.last() else {
        return false;
    };
    if ENV_FILE_BASENAMES.contains(&last.as_str()) || SHELL_RC_BASENAMES.contains(&last.as_str()) {
        return true;
    }
    let n = parts.len();
    if HOME_CREDENTIAL_FILES.contains(&last.as_str())
        || (n >= 2 && parts[n - 2] == ".aws" && (last == "credentials" || last == "config"))
    {
        return true;
    }
    if last != "config.yaml"
        && !last.starts_with("config.yaml.good.")
        && !last.starts_with("config.yaml.corrupt.")
    {
        return false;
    }
    hermes_home
        || parts[..n - 1].iter().any(|p| p == ".hermes")
        || Path::new(&path).starts_with(home)
}

/// Percent-decode (`%XX`) leniently.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && s.is_char_boundary(i + 3)
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `url_carries_secret` (agent/redaction/url.py): a vendor-prefix token in the URL (raw or
/// percent-decoded). A generic `sk-` match in the path that reads as a word slug
/// (`/sk-hynix-earnings-2026`) is excused.
// ponytail: the held-secret cross-check of excused slugs (a user's custom word-shaped key) is
// not ported; such keys are refused only when they match a vendor prefix.
pub fn url_carries_secret(url: &str) -> bool {
    fn reads_as_words(token: &str) -> bool {
        let body = &token[3..];
        let chunks: Vec<&str> = body
            .split(['-', '_', '.'])
            .filter(|c| !c.is_empty())
            .collect();
        chunks.len() >= 2
            && chunks
                .iter()
                .any(|c| c.len() >= 3 && c.chars().all(|x| x.is_ascii_alphabetic()))
            && chunks.iter().all(|c| {
                (c.len() >= 2 && c.len() <= 20 && c.chars().all(|x| x.is_ascii_lowercase()))
                    || (c.len() >= 2 && c.len() <= 4 && c.chars().all(|x| x.is_ascii_digit()))
            })
    }
    let form = |u: &str| {
        let path_range = u.find("://").map(|p| {
            let auth_end = u[p + 3..]
                .find(['/', '?', '#'])
                .map_or(u.len(), |e| p + 3 + e);
            let path_end = u[auth_end..]
                .find(['?', '#'])
                .map_or(u.len(), |e| auth_end + e);
            (auth_end, path_end)
        });
        PREFIX_RE.find_iter(u).any(|m| {
            let t = m.as_str();
            let excused = t.starts_with("sk-")
                && path_range.is_some_and(|(lo, hi)| m.start() >= lo && m.end() <= hi)
                && {
                    let (base, ext) = t.rsplit_once('.').map_or((t, None), |(b, e)| (b, Some(e)));
                    match ext {
                        None => reads_as_words(t),
                        Some(e) => {
                            !base.contains('.')
                                && e.len() <= 5
                                && e.chars()
                                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                                && reads_as_words(base)
                        }
                    }
                };
            !excused
        })
    };
    form(url) || form(&percent_decode(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_prefixed_tokens_and_keys() {
        let t = "key ghp_abcdefghijklmnopqrstuvwxyz0123 end";
        assert_eq!(
            redact_sensitive_text(t, Redact::default()),
            "key ghp_ab...0123 end"
        );
        assert_eq!(
            redact_sensitive_text(
                t,
                Redact {
                    file_read: true,
                    ..Default::default()
                }
            ),
            "key «redacted:ghp_…» end"
        );
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            redact_sensitive_text(pem, Redact::default()),
            "[REDACTED PRIVATE KEY]"
        );
        // An identifier containing the prefix is left alone.
        assert_eq!(
            redact_sensitive_text("mytask-abcdefghijklmnop", Redact::default()),
            "mytask-abcdefghijklmnop"
        );
    }

    #[test]
    fn env_assignments_only_outside_code() {
        let t = "OPENAI_API_KEY=abcdefghijklmnopqrstuvwxyz";
        assert_eq!(
            redact_sensitive_text(t, Redact::default()),
            "OPENAI_API_KEY=abcdef...wxyz"
        );
        assert_eq!(
            redact_sensitive_text(
                t,
                Redact {
                    code_file: true,
                    ..Default::default()
                }
            ),
            t
        );
        assert_eq!(
            redact_sensitive_text(
                t,
                Redact {
                    file_read: true,
                    secret_file: true,
                    ..Default::default()
                }
            ),
            "OPENAI_API_KEY=«redacted-secret»"
        );
    }

    #[test]
    fn secret_file_classification() {
        let home = Path::new("/h/.hermes");
        assert!(is_secret_file_arg("/x/.env", home));
        assert!(is_secret_file_arg("~/.aws/credentials", home));
        assert!(is_secret_file_arg("/h/.hermes/config.yaml", home));
        assert!(!is_secret_file_arg("/proj/config.yaml", home));
    }
}
