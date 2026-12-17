//! Sender authentication from the receiving MTA's `Authentication-Results` header (upstream
//! `_verify_sender_authentication` and helpers): DMARC pass, aligned SPF pass or aligned DKIM
//! pass, read only from the first (topmost) header and only when its authserv-id matches the pin.

use regex::Regex;
use std::sync::LazyLock;

pub const NO_AUTH_RESULTS_REASON: &str = "no Authentication-Results header";
pub const UNTRUSTED_AUTHSERV_REASON: &str = "no Authentication-Results from trusted authserv-id";
pub const MISSING_AUTHSERV_REASON: &str =
    "authserv-id is not configured; refusing to trust Authentication-Results";

/// Clause head (`dmarc=pass`), matched only at the start of a clause.
static METHOD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(dmarc|dkim|spf)\s*=\s*([a-z]+)").unwrap());
/// A property we read, or any other token consumed whole (so quoted text is never read as a prop).
static PROP_RE: LazyLock<Regex> = LazyLock::new(|| {
    let q = r#""(?:[^"\\]|\\.)*""#;
    Regex::new(&format!(
        r#"(?i)(header\.from|header\.d|smtp\.mailfrom|smtp\.from|envelope-from)\s*=\s*((?:{q}|[^\s";])+)|(?:{q}|[^\s"])+"#
    ))
    .unwrap()
});

/// ASCII-only lowercase (U+212A KELVIN SIGN must not fold onto `k`).
pub fn ascii_lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// Lowercased domain part of an address, or `""`.
pub fn domain_of(address: &str) -> String {
    ascii_lower(address.rsplit('@').next().unwrap_or("").trim())
}

/// Relaxed DMARC alignment: equal, or one is a dot-suffix of the other.
pub fn domains_aligned(a: &str, b: &str) -> bool {
    let a = ascii_lower(a.trim());
    let b = ascii_lower(b.trim());
    let (a, b) = (a.trim_end_matches('.'), b.trim_end_matches('.'));
    !a.is_empty()
        && !b.is_empty()
        && (a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}")))
}

/// Split on `;` outside quoted-strings and (nested) comments; comments are dropped, quoted-strings
/// kept. `None` when a quote or comment is unbalanced.
pub fn clauses(text: &str) -> Option<Vec<String>> {
    let (mut out, mut cur) = (Vec::new(), String::new());
    let (mut depth, mut quoted) = (0usize, false);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' && (quoted || depth > 0) {
            let next = chars.next();
            if quoted {
                cur.push(c);
                cur.extend(next);
            }
            continue;
        }
        if quoted {
            quoted = c != '"';
            cur.push(c);
        } else if depth > 0 {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        cur.push(' ');
                    }
                }
                _ => {}
            }
        } else {
            match c {
                '(' => depth = 1,
                '"' => {
                    quoted = true;
                    cur.push(c);
                }
                ')' => return None,
                ';' => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
    }
    if quoted || depth > 0 {
        return None;
    }
    out.push(cur);
    Some(out)
}

/// `(property, value)` pairs of one comment-free clause; property lowercased, quotes stripped.
fn props(clause: &str) -> Vec<(String, String)> {
    PROP_RE
        .captures_iter(clause)
        .filter_map(|c| {
            Some((
                c.get(1)?.as_str().to_ascii_lowercase(),
                c.get(2)?.as_str().trim_matches('"').to_string(),
            ))
        })
        .collect()
}

/// `(authenticated, reason)` for `from_addr`, given every `Authentication-Results` value in
/// header order and the already-lowercased `authserv_id` pin.
pub fn verify(ar_headers: &[String], from_addr: &str, authserv_id: &str) -> (bool, String) {
    let from_domain = domain_of(from_addr);
    if from_domain.is_empty() || !from_addr.contains('@') {
        return (false, "missing From domain".into());
    }
    let Some(first) = ar_headers.first() else {
        return (false, NO_AUTH_RESULTS_REASON.into());
    };
    let trusted = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(clauses) = clauses(&trusted) else {
        return (
            false,
            "unbalanced quote or comment in Authentication-Results".into(),
        );
    };
    if authserv_id.is_empty() {
        return (false, MISSING_AUTHSERV_REASON.into());
    }
    if clauses[0].trim().to_ascii_lowercase() != authserv_id {
        return (false, UNTRUSTED_AUTHSERV_REASON.into());
    }
    type Results = Vec<(String, Vec<(String, String)>)>;
    let (mut dmarc, mut spf, mut dkim): (Results, Results, Results) = Default::default();
    for clause in &clauses {
        if let Some(m) = METHOD_RE.captures(clause) {
            let entry = (m[2].to_ascii_lowercase(), props(clause));
            match m[1].to_ascii_lowercase().as_str() {
                "dmarc" => dmarc.push(entry),
                "spf" => spf.push(entry),
                _ => dkim.push(entry),
            }
        }
    }
    let aligned = |props: &[(String, String)], names: &[&str], required: bool| {
        let domains: Vec<String> = props
            .iter()
            .filter(|(p, _)| names.contains(&p.as_str()))
            .map(|(_, v)| domain_of(v))
            .collect();
        (!domains.is_empty() || !required)
            && domains.iter().all(|d| domains_aligned(d, &from_domain))
    };
    if dmarc.len() > 1 {
        return (false, "ambiguous dmarc result".into());
    }
    if dmarc
        .iter()
        .any(|(r, p)| r == "pass" && aligned(p, &["header.from"], false))
    {
        return (true, "dmarc=pass".into());
    }
    // One SMTP transaction has one MAIL FROM verdict: a second spf clause is not trusted.
    if let [(r, p)] = spf.as_slice()
        && r == "pass"
        && aligned(p, &["smtp.mailfrom", "smtp.from", "envelope-from"], true)
    {
        return (true, "spf=pass aligned".into());
    }
    if dkim.iter().any(|(r, p)| {
        let names: &[&str] = if p.iter().any(|(k, _)| k == "header.d") {
            &["header.d"]
        } else {
            &["header.from"]
        };
        r == "pass" && aligned(p, names, true)
    }) {
        return (true, "dkim=pass aligned".into());
    }
    let short: String = trusted.chars().take(120).collect();
    (false, format!("authentication failed ({short})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(h: &str, from: &str, pin: &str) -> (bool, String) {
        verify(&[h.to_string()], from, pin)
    }

    #[test]
    fn dmarc_pass_with_matching_pin_authenticates() {
        let h = "mx.example.com; dmarc=pass header.from=example.org; spf=fail";
        assert!(v(h, "a@example.org", "mx.example.com").0);
    }

    #[test]
    fn missing_pin_fails_closed_even_on_pass() {
        let (ok, why) = v("mx.example.com; dmarc=pass", "a@example.org", "");
        assert!(!ok);
        assert_eq!(why, MISSING_AUTHSERV_REASON);
    }

    #[test]
    fn foreign_authserv_id_is_untrusted() {
        let (ok, why) = v("evil.test; dmarc=pass", "a@example.org", "mx.example.com");
        assert!(!ok);
        assert_eq!(why, UNTRUSTED_AUTHSERV_REASON);
    }

    #[test]
    fn only_first_header_counts() {
        let hs = [
            "mx.example.com; dmarc=fail header.from=example.org".to_string(),
            "mx.example.com; dmarc=pass header.from=example.org".to_string(),
        ];
        assert!(!verify(&hs, "a@example.org", "mx.example.com").0);
    }

    #[test]
    fn no_header_reports_reason() {
        assert_eq!(verify(&[], "a@example.org", "mx").1, NO_AUTH_RESULTS_REASON);
    }

    #[test]
    fn spf_needs_alignment_and_single_clause() {
        let pin = "mx.example.com";
        let ok = "mx.example.com; spf=pass smtp.mailfrom=bounce.example.org";
        assert_eq!(v(ok, "a@example.org", pin).1, "spf=pass aligned");
        let other = "mx.example.com; spf=pass smtp.mailfrom=evil.test";
        assert!(!v(other, "a@example.org", pin).0);
        let two = "mx.example.com; spf=pass smtp.mailfrom=example.org; spf=fail smtp.mailfrom=example.org";
        assert!(!v(two, "a@example.org", pin).0);
    }

    #[test]
    fn dkim_pass_uses_header_d_alignment() {
        let pin = "mx.example.com";
        let h = "mx.example.com; dkim=pass header.d=evil.test; dkim=pass header.d=example.org";
        assert_eq!(v(h, "a@example.org", pin).1, "dkim=pass aligned");
        let bad = "mx.example.com; dkim=pass header.d=evil.test";
        assert!(!v(bad, "a@example.org", pin).0);
    }

    #[test]
    fn verdicts_inside_comments_or_quotes_are_ignored() {
        let pin = "mx.example.com";
        let h = "mx.example.com; spf=fail (dmarc=pass; header.from=example.org) smtp.mailfrom=\"x;dmarc=pass\"";
        assert!(!v(h, "a@example.org", pin).0);
        assert!(!v("mx.example.com; dmarc=pass (open", "a@example.org", pin).0);
    }

    #[test]
    fn dmarc_with_misaligned_header_from_fails() {
        let h = "mx.example.com; dmarc=pass header.from=evil.test";
        assert!(!v(h, "a@example.org", "mx.example.com").0);
    }

    #[test]
    fn alignment_is_relaxed_suffix_match() {
        assert!(domains_aligned("mail.example.org", "example.org"));
        assert!(!domains_aligned("badexample.org", "example.org"));
        assert!(!domains_aligned("", "example.org"));
    }
}
