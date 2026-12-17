//! RFC 822 → [`ParsedMail`] (upstream `_message_metadata`, `_extract_text_body`,
//! `_extract_attachments`, `_extract_email_address`, `_is_automated_sender`), and attachment
//! caching into the gateway media cache.

use mail_parser::{HeaderName, MessageParser, PartKind};
use std::path::Path;
use tracing::{debug, warn};

/// Automated senders (address substrings).
pub const NOREPLY_PATTERNS: &[&str] = &[
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "mailer-daemon",
    "postmaster",
    "bounce",
    "notifications@",
    "automated@",
    "auto-confirm",
    "auto-reply",
    "automailer",
];
/// Longest From: value we parse (RFC 5322 caps a line at 998 chars).
const MAX_FROM_LEN: usize = 2048;

/// One raw attachment before caching.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub filename: String,
    pub media_type: String,
    pub data: Vec<u8>,
}

/// One parsed inbound mail.
#[derive(Debug, Clone, Default)]
pub struct ParsedMail {
    pub sender_addr: String,
    pub sender_name: String,
    pub subject: String,
    pub message_id: String,
    pub in_reply_to: String,
    pub body: String,
    pub attachments: Vec<Attachment>,
    /// Bulk-mail headers (`Auto-Submitted`, `Precedence`, …) mark the mail automated.
    pub automated_headers: bool,
    /// Every `Authentication-Results` value, in header order.
    pub auth_results: Vec<String>,
}

/// True for a no-reply / bounce style address or bulk-mail headers.
pub fn is_automated(address: &str, automated_headers: bool) -> bool {
    let a = address.to_lowercase();
    automated_headers || NOREPLY_PATTERNS.iter().any(|p| a.contains(p))
}

/// Mail-system addresses that inbox mode still drops.
pub fn is_mail_system(address: &str) -> bool {
    let a = address.to_lowercase();
    a.contains("mailer-daemon") || a.contains("postmaster")
}

/// Bare ASCII-lowercased addr-spec from a From: value, `None` unless it holds exactly one
/// mailbox `local@domain` (a group or several mailboxes would turn into a multi-recipient reply).
pub fn sender_address(from: Option<mail_parser::AddressList<'_>>) -> Option<(String, String)> {
    let list = from?;
    if list.has_groups() || list.mailboxes().count() != 1 {
        return None;
    }
    let mb = list.first()?;
    let addr = mb.address()?.trim().to_ascii_lowercase();
    let (local, domain) = addr.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || addr
            .chars()
            .any(|c| c.is_whitespace() || ",;:<>\"".contains(c))
    {
        return None;
    }
    Some((addr, mb.name().unwrap_or("").trim().to_string()))
}

/// Parse one RFC 822 message; `None` when it has no single usable sender address.
pub fn parse(raw: &[u8]) -> Option<ParsedMail> {
    let msg = MessageParser::default().parse(raw)?;
    let headers = msg.headers();
    let from_raw = headers.get(HeaderName::From).map(|h| h.raw_value().len());
    if from_raw.is_some_and(|n| n > MAX_FROM_LEN) {
        debug!("[Email] Dropping message with oversized From header");
        return None;
    }
    let Some((sender_addr, sender_name)) = sender_address(msg.from()) else {
        debug!("[Email] Dropping message with no parseable From address");
        return None;
    };
    let hval = |name: &str| {
        headers
            .get(HeaderName::Other(name.into()))
            .map(|h| String::from_utf8_lossy(h.raw_value()).trim().to_lowercase())
            .unwrap_or_default()
    };
    let auto_submitted = hval("Auto-Submitted");
    let precedence = hval("Precedence");
    let automated_headers = (!auto_submitted.is_empty() && auto_submitted != "no")
        || matches!(precedence.as_str(), "bulk" | "list" | "junk")
        || !hval("X-Auto-Response-Suppress").is_empty()
        || headers.contains(HeaderName::ListUnsubscribe);
    let auth_results = headers
        .all(HeaderName::Other("Authentication-Results".into()))
        .map(|h| String::from_utf8_lossy(h.raw_value()).into_owned())
        .collect();
    let in_reply_to = msg
        .in_reply_to()
        .and_then(|l| l.first().map(|s| format!("<{s}>")))
        .unwrap_or_default();
    let mut attachments = Vec::new();
    for part in msg.attachments() {
        if matches!(part.kind(), PartKind::Message(_) | PartKind::Multipart) {
            continue;
        }
        let ct = part.content_type();
        let media_type = ct.as_ref().map_or_else(
            || "application/octet-stream".to_string(),
            |c| {
                format!(
                    "{}/{}",
                    c.ctype().to_lowercase(),
                    c.subtype().unwrap_or("octet-stream").to_lowercase()
                )
            },
        );
        let data = part.decoded().into_owned();
        if data.is_empty() {
            continue;
        }
        let filename = part.attachment_name().map_or_else(
            || {
                format!(
                    "attachment.{}",
                    ct.as_ref().and_then(|c| c.subtype()).unwrap_or("bin")
                )
            },
            str::to_string,
        );
        attachments.push(Attachment {
            filename,
            media_type,
            data,
        });
    }
    Some(ParsedMail {
        sender_addr,
        sender_name,
        subject: msg.subject().unwrap_or("(no subject)").trim().to_string(),
        message_id: msg
            .message_id()
            .map(|m| format!("<{m}>"))
            .unwrap_or_default(),
        in_reply_to,
        body: msg
            .body_text(0)
            .map(|b| b.trim().to_string())
            .unwrap_or_default(),
        attachments,
        automated_headers,
        auth_results,
    })
}

/// Cache attachments into the gateway media cache; oversized or uncacheable files are skipped.
/// Returns `(media_urls, media_types)`.
pub fn cache_attachments(
    home: &Path,
    attachments: &[Attachment],
    max_bytes: u64,
) -> (Vec<String>, Vec<String>) {
    let (mut urls, mut types) = (Vec::new(), Vec::new());
    for a in attachments {
        if max_bytes > 0 && a.data.len() as u64 > max_bytes {
            warn!(
                "[Email] Skipping attachment {} ({} bytes > {max_bytes})",
                a.filename,
                a.data.len()
            );
            continue;
        }
        match hermes_gateway::media::cache_media_bytes(
            home,
            &a.data,
            &a.filename,
            &a.media_type,
            None,
        ) {
            Ok(Some(c)) => {
                urls.push(c.path.to_string_lossy().into_owned());
                types.push(c.media_type);
            }
            Ok(None) => debug!("[Email] Attachment {} not cacheable", a.filename),
            Err(e) => warn!("[Email] Failed to cache attachment {}: {e}", a.filename),
        }
    }
    (urls, types)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const PDF: &[u8] = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n";

    pub(crate) fn mail_with_pdf() -> Vec<u8> {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(PDF);
        format!(
            "From: \"Alice Doe\" <Alice@Example.org>\r\n\
             To: agent@example.com\r\n\
             Subject: Invoice March\r\n\
             Message-ID: <m1@example.org>\r\n\
             In-Reply-To: <prev@example.com>\r\n\
             Authentication-Results: mx.example.com; dmarc=pass header.from=example.org\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
             --b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPlease book this.\r\n\
             --b\r\nContent-Type: application/pdf; name=\"inv.pdf\"\r\n\
             Content-Disposition: attachment; filename=\"inv.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{b64}\r\n--b--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn parses_headers_body_and_pdf_attachment() {
        let p = parse(&mail_with_pdf()).unwrap();
        assert_eq!(p.sender_addr, "alice@example.org");
        assert_eq!(p.sender_name, "Alice Doe");
        assert_eq!(p.subject, "Invoice March");
        assert_eq!(p.message_id, "<m1@example.org>");
        assert_eq!(p.in_reply_to, "<prev@example.com>");
        assert_eq!(p.body, "Please book this.");
        assert!(!p.automated_headers);
        assert_eq!(p.auth_results.len(), 1);
        assert_eq!(p.attachments.len(), 1);
        assert_eq!(p.attachments[0].filename, "inv.pdf");
        assert_eq!(p.attachments[0].media_type, "application/pdf");
        assert_eq!(p.attachments[0].data, PDF);
    }

    #[test]
    fn pdf_attachment_is_cached_with_media_type() {
        let home = tempfile::tempdir().unwrap();
        let p = parse(&mail_with_pdf()).unwrap();
        let (urls, types) = cache_attachments(home.path(), &p.attachments, 0);
        assert_eq!(types, vec!["application/pdf".to_string()]);
        let cached = std::fs::read(&urls[0]).unwrap();
        assert_eq!(cached, PDF);
        assert!(urls[0].starts_with(home.path().to_str().unwrap()));
    }

    #[test]
    fn oversized_attachment_is_skipped() {
        let home = tempfile::tempdir().unwrap();
        let p = parse(&mail_with_pdf()).unwrap();
        let (urls, _) = cache_attachments(home.path(), &p.attachments, 4);
        assert!(urls.is_empty());
    }

    #[test]
    fn html_only_body_becomes_text() {
        let raw = b"From: a@example.org\r\nSubject: x\r\nContent-Type: text/html\r\n\r\n<p>Hello <b>you</b></p>";
        let p = parse(raw).unwrap();
        assert!(p.body.contains("Hello"));
        assert!(!p.body.contains('<'));
    }

    #[test]
    fn rejects_groups_multiple_or_missing_senders() {
        for from in [
            "From: a@example.org, b@evil.test",
            "From: friends: a@example.org;",
            "From: John",
            "Subject: no from",
        ] {
            let raw = format!("{from}\r\nSubject: s\r\n\r\nbody");
            assert!(parse(raw.as_bytes()).is_none(), "{from}");
        }
    }

    #[test]
    fn bulk_headers_and_noreply_addresses_are_automated() {
        let raw = b"From: news@example.org\r\nPrecedence: bulk\r\n\r\nx";
        assert!(parse(raw).unwrap().automated_headers);
        let raw = b"From: news@example.org\r\nAuto-Submitted: no\r\n\r\nx";
        assert!(!parse(raw).unwrap().automated_headers);
        assert!(is_automated("no-reply@shop.test", false));
        assert!(is_automated("MAILER-DAEMON@mx.test", false));
        assert!(!is_automated("alice@example.org", false));
        assert!(is_mail_system("postmaster@x.test"));
        assert!(!is_mail_system("noreply@x.test"));
    }
}
