//! IMAP receive side (upstream `_connect_imap`, `_inbox`, `_fetch_new_messages`,
//! `_trim_seen_uids`) on `async-imap` over tokio + rustls.
//!
//! ponytail: no header preflight (upstream fetches bounded headers and authorizes before RFC822),
//! no RFC 2971 `ID` (163/NetEase need it), no IPv4-only retry. Ceiling: rejected senders' bodies
//! are downloaded once; providers that demand `ID` fail at SELECT. Upgrade = port those pieces.

use super::smtp::Security;
use futures::TryStreamExt;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;

pub const IMAP_TIMEOUT: Duration = Duration::from_secs(30);
/// Upstream `_seen_uids_max`.
pub const SEEN_UIDS_MAX: usize = 2000;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Io for T {}

pub type Session = async_imap::Session<Box<dyn Io>>;

/// Connection settings.
#[derive(Clone, Debug)]
pub struct ImapCfg {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub verify: bool,
    pub user: String,
    pub password: String,
}

/// Seen UIDs capped at [`SEEN_UIDS_MAX`]; over the cap only the highest half is kept (UIDs are
/// monotonic and UNSEEN prevents re-delivery).
#[derive(Clone, Debug, Default)]
pub struct SeenUids(BTreeSet<u32>);

impl SeenUids {
    pub fn contains(&self, uid: u32) -> bool {
        self.0.contains(&uid)
    }
    pub fn insert(&mut self, uid: u32) {
        self.0.insert(uid);
        if self.0.len() > SEEN_UIDS_MAX {
            let keep = SEEN_UIDS_MAX / 2;
            let cut = *self.0.iter().nth(self.0.len() - keep).expect("len > keep");
            self.0 = self.0.split_off(&cut);
        }
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Verified webpki-roots context by default; unverified only on explicit opt-out.
fn connector(verify: bool) -> Result<TlsConnector, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let cfg = if verify {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
            .with_no_client_auth()
    };
    Ok(TlsConnector::from(Arc::new(cfg)))
}

async fn tls_wrap(stream: Box<dyn Io>, host: &str, verify: bool) -> Result<Box<dyn Io>, String> {
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| format!("invalid IMAP host {host:?}: {e}"))?;
    let tls = connector(verify)?
        .connect(name, stream)
        .await
        .map_err(|e| format!("TLS handshake failed: {e}"))?;
    Ok(Box::new(tls))
}

async fn greeting(client: &mut async_imap::Client<Box<dyn Io>>) -> Result<(), String> {
    match client.read_response().await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err("IMAP server closed the connection before greeting".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Logged-in session with INBOX selected.
pub async fn open(cfg: &ImapCfg) -> Result<Session, String> {
    let fut = async {
        let tcp = tokio::net::TcpStream::connect((cfg.host.as_str(), cfg.port))
            .await
            .map_err(|e| e.to_string())?;
        let client = match cfg.security {
            Security::Tls => {
                let mut c =
                    async_imap::Client::new(tls_wrap(Box::new(tcp), &cfg.host, cfg.verify).await?);
                greeting(&mut c).await?;
                c
            }
            Security::StartTls => {
                let mut c = async_imap::Client::new(Box::new(tcp) as Box<dyn Io>);
                greeting(&mut c).await?;
                c.run_command_and_check_ok("STARTTLS", None)
                    .await
                    .map_err(|e| format!("STARTTLS failed: {e}"))?;
                async_imap::Client::new(tls_wrap(c.into_inner(), &cfg.host, cfg.verify).await?)
            }
            Security::Plain => {
                let mut c = async_imap::Client::new(Box::new(tcp) as Box<dyn Io>);
                greeting(&mut c).await?;
                c
            }
        };
        let mut s = client
            .login(&cfg.user, &cfg.password)
            .await
            .map_err(|(e, _)| format!("IMAP login failed: {e}"))?;
        s.select("INBOX").await.map_err(|e| e.to_string())?;
        Ok::<_, String>(s)
    };
    tokio::time::timeout(IMAP_TIMEOUT, fut)
        .await
        .map_err(|_| format!("IMAP connection to {}:{} timed out", cfg.host, cfg.port))?
}

/// UIDs matching `query` (`ALL` | `UNSEEN`), ascending.
pub async fn search(s: &mut Session, query: &str) -> Result<Vec<u32>, String> {
    let mut uids: Vec<u32> = s
        .uid_search(query)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    uids.sort_unstable();
    Ok(uids)
}

/// `RFC822.SIZE` of `uid` (no body download, does not set `\Seen`).
pub async fn fetch_size(s: &mut Session, uid: u32) -> Result<Option<u32>, String> {
    let fetches: Vec<_> = s
        .uid_fetch(uid.to_string(), "RFC822.SIZE")
        .await
        .map_err(|e| e.to_string())?
        .try_collect()
        .await
        .map_err(|e| e.to_string())?;
    Ok(fetches.iter().find_map(|f| f.size))
}

/// Flag `uid` `\Seen` without downloading it.
pub async fn mark_seen(s: &mut Session, uid: u32) -> Result<(), String> {
    let _: Vec<_> = s
        .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Seen)")
        .await
        .map_err(|e| e.to_string())?
        .try_collect()
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Full RFC 822 bytes of `uid` (marks it `\Seen` server-side); `None` when the server sent no body.
pub async fn fetch(s: &mut Session, uid: u32) -> Result<Option<Vec<u8>>, String> {
    let fetches: Vec<_> = s
        .uid_fetch(uid.to_string(), "RFC822")
        .await
        .map_err(|e| e.to_string())?
        .try_collect()
        .await
        .map_err(|e| e.to_string())?;
    Ok(fetches.iter().find_map(|f| f.body().map(<[u8]>::to_vec)))
}

/// Best-effort logout; the socket closes on drop either way.
pub async fn close(mut s: Session) {
    let _ = tokio::time::timeout(Duration::from_secs(5), s.logout()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_uids_trim_keeps_highest_half() {
        let mut s = SeenUids::default();
        for uid in 1..=SEEN_UIDS_MAX as u32 {
            s.insert(uid);
        }
        assert_eq!(s.len(), SEEN_UIDS_MAX);
        s.insert(SEEN_UIDS_MAX as u32 + 1);
        assert_eq!(s.len(), SEEN_UIDS_MAX / 2);
        assert!(s.contains(SEEN_UIDS_MAX as u32 + 1));
        assert!(!s.contains(1));
        assert!(!s.contains(SEEN_UIDS_MAX as u32 / 2 + 1));
        assert!(s.contains(SEEN_UIDS_MAX as u32 / 2 + 2));
    }

    #[test]
    fn tls_connectors_build_in_both_modes() {
        assert!(connector(true).is_ok());
        assert!(connector(false).is_ok());
    }
}
