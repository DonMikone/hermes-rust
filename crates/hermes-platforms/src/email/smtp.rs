//! Outbound mail (upstream `_new_reply`, `_smtp_send`, `_attach_file`): threaded replies built
//! with `lettre`, sent through the [`SmtpSend`] seam so tests never open a socket.

use hermes_gateway::platform::BoxFut;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use std::time::Duration;

const SMTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Sends one finished message.
pub trait SmtpSend: Send + Sync + 'static {
    fn send(&self, msg: Message) -> BoxFut<'_, Result<(), String>>;
    /// Connect + login probe at adapter connect (upstream `_probe_smtp`).
    fn probe(&self) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// `tls` (implicit) | `starttls` | `plain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    Tls,
    StartTls,
    Plain,
}

impl Security {
    /// Upstream `_normalize_security`: unknown values fall back to `default` (a typo never
    /// downgrades to plaintext).
    pub fn parse(value: Option<&str>, default: Security) -> Security {
        match value.map(|v| v.trim().to_lowercase()).as_deref() {
            Some("tls" | "ssl" | "implicit") => Security::Tls,
            Some("starttls") => Security::StartTls,
            Some("plain" | "none") => Security::Plain,
            Some("") | None => default,
            Some(other) => {
                tracing::warn!("[Email] Unknown security mode {other:?}; using default");
                default
            }
        }
    }
}

/// Production sender: one login + send per message (upstream does the same).
pub struct LettreSmtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
}

impl LettreSmtp {
    pub fn new(
        host: &str,
        port: u16,
        security: Security,
        verify: bool,
        user: &str,
        password: &str,
    ) -> Result<Self, String> {
        let params = || {
            TlsParameters::builder(host.to_string())
                .dangerous_accept_invalid_certs(!verify)
                .build_rustls()
                .map_err(|e| e.to_string())
        };
        let tls = match security {
            Security::Tls => Tls::Wrapper(params()?),
            Security::StartTls => Tls::Required(params()?),
            Security::Plain => Tls::None,
        };
        let transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
            .port(port)
            .tls(tls)
            .timeout(Some(SMTP_TIMEOUT))
            .credentials(Credentials::new(user.to_string(), password.to_string()))
            .build();
        Ok(LettreSmtp { transport })
    }
}

impl SmtpSend for LettreSmtp {
    fn send(&self, msg: Message) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            self.transport
                .send(msg)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn probe(&self) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async move {
            match self.transport.test_connection().await {
                Ok(true) => Ok(()),
                Ok(false) => Err("SMTP connection test failed".into()),
                Err(e) => Err(e.to_string()),
            }
        })
    }
}

/// One file to attach.
pub struct OutFile {
    pub name: String,
    pub data: Vec<u8>,
}

/// Threaded reply (upstream `_new_reply`): `Re: <subject>`, `In-Reply-To`/`References` from
/// `reply_to_msg_id`, a fresh `Message-ID` on `from`'s domain. Returns `(message, message_id)`.
pub fn build_reply(
    from: &str,
    to: &str,
    subject: &str,
    reply_to_msg_id: Option<&str>,
    body: &str,
    files: Vec<OutFile>,
) -> Result<(Message, String), String> {
    let subject = if subject.starts_with("Re:") {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    };
    let domain = from
        .rsplit_once('@')
        .map(|(_, d)| d)
        .filter(|d| !d.is_empty())
        .unwrap_or("localhost");
    let id = uuid::Uuid::new_v4().simple().to_string();
    let msg_id = format!("<hermes-{}@{domain}>", &id[..12]);
    let parse = |a: &str| a.parse::<Mailbox>().map_err(|e| format!("{a}: {e}"));
    let mut b = Message::builder()
        .from(parse(from)?)
        .to(parse(to)?)
        .subject(subject)
        .date_now()
        .message_id(Some(msg_id.clone()));
    if let Some(orig) = reply_to_msg_id.filter(|s| !s.is_empty()) {
        b = b.in_reply_to(orig.to_string()).references(orig.to_string());
    }
    let msg = if files.is_empty() {
        b.singlepart(SinglePart::plain(body.to_string()))
    } else {
        let mut mp = MultiPart::mixed().build();
        if !body.is_empty() {
            mp = mp.singlepart(SinglePart::plain(body.to_string()));
        }
        let octet = ContentType::parse("application/octet-stream").map_err(|e| e.to_string())?;
        for f in files {
            mp = mp.singlepart(Attachment::new(f.name).body(f.data, octet.clone()));
        }
        b.multipart(mp)
    }
    .map_err(|e| e.to_string())?;
    Ok((msg, msg_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(m: &Message) -> String {
        String::from_utf8(m.formatted()).unwrap()
    }

    #[test]
    fn reply_carries_threading_headers_and_re_subject() {
        let (m, id) = build_reply(
            "agent@example.com",
            "alice@example.org",
            "Invoice March",
            Some("<m1@example.org>"),
            "Done.",
            vec![],
        )
        .unwrap();
        let t = text(&m);
        assert!(t.contains("Subject: Re: Invoice March\r\n"), "{t}");
        assert!(t.contains("In-Reply-To: <m1@example.org>\r\n"), "{t}");
        assert!(t.contains("References: <m1@example.org>\r\n"), "{t}");
        assert!(t.contains(&format!("Message-ID: {id}\r\n")), "{t}");
        assert!(id.starts_with("<hermes-") && id.ends_with("@example.com>"));
        assert!(t.contains("Done."));
    }

    #[test]
    fn existing_re_prefix_is_not_doubled_and_no_thread_without_id() {
        let (m, _) = build_reply("a@x.test", "b@y.test", "Re: hi", None, "x", vec![]).unwrap();
        let t = text(&m);
        assert!(t.contains("Subject: Re: hi\r\n"));
        assert!(!t.contains("In-Reply-To"));
    }

    #[test]
    fn attachment_is_included() {
        let (m, _) = build_reply(
            "a@x.test",
            "b@y.test",
            "s",
            None,
            "",
            vec![OutFile {
                name: "r.pdf".into(),
                data: b"%PDF".to_vec(),
            }],
        )
        .unwrap();
        let t = text(&m);
        assert!(t.contains("filename=\"r.pdf\""), "{t}");
    }

    #[test]
    fn invalid_recipient_is_an_error() {
        assert!(build_reply("a@x.test", "not an address", "s", None, "x", vec![]).is_err());
    }

    #[test]
    fn security_parsing_never_downgrades_on_typo() {
        assert_eq!(
            Security::parse(Some("SSL"), Security::StartTls),
            Security::Tls
        );
        assert_eq!(
            Security::parse(Some("none"), Security::Tls),
            Security::Plain
        );
        assert_eq!(Security::parse(Some("tsl"), Security::Tls), Security::Tls);
        assert_eq!(
            Security::parse(None, Security::StartTls),
            Security::StartTls
        );
    }
}
