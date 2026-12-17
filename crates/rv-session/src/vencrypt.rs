//! RFB security negotiation, VeNCrypt (security type 19) with TLS, and the
//! unified RFB transport stream.
//!
//! Two TLS stacks are involved on purpose. The `X509*` subtypes carry a
//! certificate and go through rustls with the WebPKI roots. The plain `TLS*`
//! subtypes (TigerVNC's default `TLSVnc`) mean *anonymous* Diffie-Hellman —
//! no certificate at all — which rustls refuses to implement, so those use
//! OpenSSL with anonymous cipher suites.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use openssl::ssl::{Ssl, SslContext, SslMethod, SslVerifyMode, SslVersion};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::SessionError;
use crate::rfb;

pub const SEC_NONE: u8 = 1;
pub const SEC_VNC_AUTH: u8 = 2;
pub const VENCRYPT_SECURITY_TYPE: u8 = 19;

const TLS_NONE: u32 = 257;
const TLS_VNC: u32 = 258;
const X509_NONE: u32 = 260;
const X509_VNC: u32 = 261;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VencryptAuth {
    None,
    Vnc,
}

/// Human-readable name of an RFB security type, for error messages.
pub fn security_type_name(t: u8) -> String {
    match t {
        SEC_NONE => "None".into(),
        SEC_VNC_AUTH => "VncAuth".into(),
        5 => "RA2".into(),
        6 => "RA2ne".into(),
        16 => "Tight".into(),
        18 => "TLS".into(),
        VENCRYPT_SECURITY_TYPE => "VeNCrypt".into(),
        30 => "ARD".into(),
        other => format!("type {other}"),
    }
}

/// Read the server's 12-byte RFB protocol greeting.
pub async fn read_banner(stream: &mut TcpStream) -> Result<[u8; 12], SessionError> {
    let mut version = [0u8; 12];
    stream
        .read_exact(&mut version)
        .await
        .map_err(SessionError::from_io)?;
    if !version.starts_with(b"RFB ") {
        return Err(SessionError::msg("not an RFB server"));
    }
    Ok(version)
}

/// Send the client's RFB version reply and read the server's security type list.
pub async fn exchange_version_and_read_types(
    stream: &mut TcpStream,
    client_version: &[u8; 12],
) -> Result<Vec<u8>, SessionError> {
    stream
        .write_all(client_version)
        .await
        .map_err(SessionError::from_io)?;
    stream.flush().await.map_err(SessionError::from_io)?;

    let count = stream.read_u8().await.map_err(SessionError::from_io)?;
    if count == 0 {
        let reason = rfb::read_reason(stream).await.unwrap_or_default();
        return Err(SessionError::msg(if reason.is_empty() {
            "server refused the connection".into()
        } else {
            reason
        }));
    }
    let mut types = vec![0u8; count as usize];
    stream
        .read_exact(&mut types)
        .await
        .map_err(SessionError::from_io)?;
    Ok(types)
}

/// Underlying RFB transport after security negotiation.
pub enum RfbTransport {
    Plain(TcpStream),
    Verified(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    Anonymous(Box<tokio_openssl::SslStream<TcpStream>>),
}

impl AsyncRead for RfbTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Verified(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::Anonymous(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RfbTransport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Verified(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Self::Anonymous(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Verified(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Self::Anonymous(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Verified(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::Anonymous(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Run the VeNCrypt sub-handshake on a socket whose security list offered
/// type 19, bring up TLS, and return the encrypted transport plus the inner
/// auth method (`None` or `Vnc`).
pub async fn handshake(
    mut stream: TcpStream,
    host: &str,
) -> Result<(RfbTransport, VencryptAuth), SessionError> {
    stream
        .write_u8(VENCRYPT_SECURITY_TYPE)
        .await
        .map_err(SessionError::from_io)?;
    stream.flush().await.map_err(SessionError::from_io)?;

    let major = stream.read_u8().await.map_err(SessionError::from_io)?;
    let minor = stream.read_u8().await.map_err(SessionError::from_io)?;
    if major != 0 || minor < 2 {
        return Err(SessionError::msg(format!(
            "unsupported VeNCrypt version {major}.{minor}"
        )));
    }
    stream
        .write_all(&[0, 2])
        .await
        .map_err(SessionError::from_io)?;
    stream.flush().await.map_err(SessionError::from_io)?;

    let version_ok = stream.read_u8().await.map_err(SessionError::from_io)?;
    if version_ok != 0 {
        return Err(SessionError::msg("server rejected VeNCrypt 0.2"));
    }

    let n = stream.read_u8().await.map_err(SessionError::from_io)?;
    if n == 0 {
        return Err(SessionError::msg("server offered no VeNCrypt subtypes"));
    }
    let mut subtypes = Vec::with_capacity(n as usize);
    for _ in 0..n {
        subtypes.push(stream.read_u32().await.map_err(SessionError::from_io)?);
    }

    let (chosen, auth, x509) = pick_subtype(&subtypes).ok_or_else(|| {
        SessionError::msg(format!(
            "no supported VeNCrypt subtype in {subtypes:?} (want TLSVnc / TLSNone / X509Vnc / X509None)"
        ))
    })?;

    stream
        .write_u32(chosen)
        .await
        .map_err(SessionError::from_io)?;
    stream.flush().await.map_err(SessionError::from_io)?;
    let accept = stream.read_u8().await.map_err(SessionError::from_io)?;
    if accept != 1 {
        return Err(SessionError::msg(
            "server rejected the chosen VeNCrypt subtype",
        ));
    }

    let transport = if x509 {
        RfbTransport::Verified(Box::new(verified_tls(stream, host).await?))
    } else {
        RfbTransport::Anonymous(Box::new(anonymous_tls(stream).await?))
    };
    Ok((transport, auth))
}

/// Choose the VeNCrypt subtype: keep VncAuth over None, and prefer a
/// certificate when the server has one.
fn pick_subtype(available: &[u32]) -> Option<(u32, VencryptAuth, bool)> {
    const PREF: [(u32, VencryptAuth, bool); 4] = [
        (X509_VNC, VencryptAuth::Vnc, true),
        (TLS_VNC, VencryptAuth::Vnc, false),
        (X509_NONE, VencryptAuth::None, true),
        (TLS_NONE, VencryptAuth::None, false),
    ];
    for (id, auth, x509) in PREF {
        if available.contains(&id) {
            return Some((id, auth, x509));
        }
    }
    None
}

/// `X509*`: rustls, server certificate checked against the WebPKI roots.
async fn verified_tls(
    stream: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, SessionError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from(host.to_string())
        .unwrap_or_else(|_| ServerName::try_from("vnc.local").expect("static name"));
    TlsConnector::from(Arc::new(config))
        .connect(server_name, stream)
        .await
        .map_err(|e| SessionError::Tls(e.to_string()))
}

/// `TLS*`: anonymous Diffie-Hellman through OpenSSL.
///
/// There is no certificate to verify, so this is encryption without
/// authentication — the same guarantee every other VNC viewer gives for
/// these subtypes. Anonymous suites only exist up to TLS 1.2 and OpenSSL
/// hides them above security level 0.
async fn anonymous_tls(
    stream: TcpStream,
) -> Result<tokio_openssl::SslStream<TcpStream>, SessionError> {
    let mut builder = SslContext::builder(SslMethod::tls_client())?;
    builder.set_security_level(0);
    builder.set_cipher_list("aNULL:!eNULL")?;
    builder.set_max_proto_version(Some(SslVersion::TLS1_2))?;
    builder.set_verify(SslVerifyMode::NONE);
    let ssl = Ssl::new(&builder.build())?;
    let mut tls = tokio_openssl::SslStream::new(ssl, stream)?;
    Pin::new(&mut tls)
        .connect()
        .await
        .map_err(|e| SessionError::Tls(format!("anonymous TLS handshake failed: {e}")))?;
    Ok(tls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_x509_over_anonymous_tls() {
        let (id, auth, x509) = pick_subtype(&[TLS_VNC, X509_VNC]).unwrap();
        assert_eq!((id, auth, x509), (X509_VNC, VencryptAuth::Vnc, true));
        let (id, auth, x509) = pick_subtype(&[TLS_NONE, TLS_VNC]).unwrap();
        assert_eq!((id, auth, x509), (TLS_VNC, VencryptAuth::Vnc, false));
        assert!(pick_subtype(&[999]).is_none());
    }

    #[test]
    fn anonymous_context_builds() {
        // The cipher string and protocol cap must be accepted by the linked
        // OpenSSL, or every TLSVnc connection would fail at runtime.
        let mut b = SslContext::builder(SslMethod::tls_client()).unwrap();
        b.set_security_level(0);
        b.set_cipher_list("aNULL:!eNULL").unwrap();
        b.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        let ctx = b.build();
        assert!(Ssl::new(&ctx).is_ok());
    }
}
