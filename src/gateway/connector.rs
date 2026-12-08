use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hickory_resolver::TokioResolver;
use http::Uri;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tower::Service;

use crate::config::ConfigStore;
use crate::security::ssrf::ensure_ip_allowed;
use crate::security::SecurityStore;

/// A connected upstream transport. The concrete type is erased so the same
/// struct can hold a plain TCP or a rustls stream.
pub struct UpstreamIo {
    inner: Pin<Box<dyn AsyncStream>>,
    h2: bool,
}

trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}

impl fmt::Debug for UpstreamIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamIo").field("h2", &self.h2).finish()
    }
}

impl AsyncRead for UpstreamIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_read(cx, buf)
    }
}

impl AsyncWrite for UpstreamIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.inner.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner.as_mut().poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        self.inner.as_mut().poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

impl Connection for UpstreamIo {
    fn connected(&self) -> Connected {
        if self.h2 {
            Connected::new().negotiated_h2()
        } else {
            Connected::new()
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("unsupported upstream scheme in {0}")]
    UnsupportedScheme(String),
    #[error("upstream URI is missing a host")]
    MissingHost,
    #[error("invalid port in upstream URI: {0}")]
    InvalidPort(String),
    #[error("target is not authorized: {0}")]
    NotAuthorized(String),
    #[error("SSRF policy blocked {host}: {reason}")]
    BlockedAddress { host: String, reason: String },
    #[error("no permitted address found for {host}")]
    NoAddresses { host: String },
    #[error("DNS resolution failed for {host}: {reason}")]
    Dns { host: String, reason: String },
    #[error("failed to connect to upstream {host}: {reason}")]
    Connect { host: String, reason: String },
    #[error("upstream TLS handshake failed for {host}: {reason}")]
    Tls { host: String, reason: String },
    #[error("upstream connection timed out")]
    Timeout,
    #[error("upstream I/O error: {0}")]
    Io(#[from] std::io::Error),
}

struct TlsConfigs {
    verified_h1: Arc<ClientConfig>,
    verified_h2: Arc<ClientConfig>,
    insecure_h1: Arc<ClientConfig>,
    insecure_h2: Arc<ClientConfig>,
}

#[derive(Clone)]
pub struct UpstreamConnector {
    resolver: TokioResolver,
    config: Arc<ConfigStore>,
    security: Arc<SecurityStore>,
    tls: Arc<TlsConfigs>,
}

impl fmt::Debug for UpstreamConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamConnector").finish_non_exhaustive()
    }
}

impl UpstreamConnector {
    pub fn new(config: Arc<ConfigStore>, security: Arc<SecurityStore>) -> anyhow::Result<Self> {
        let resolver = TokioResolver::builder_tokio()
            .map_err(|error| anyhow::anyhow!("failed to read system DNS configuration: {error}"))?
            .build();
        let tls = Arc::new(TlsConfigs::new()?);
        Ok(Self {
            resolver,
            config,
            security,
            tls,
        })
    }

    /// Connect for a WebSocket tunnel. ALPN is forced to HTTP/1.1 because the
    /// raw upgrade tunnel requires an HTTP/1.1 upgrade.
    pub async fn connect_tunnel(&self, uri: &Uri) -> Result<UpstreamIo, ConnectError> {
        self.connect_inner(uri, true).await
    }

    fn connect_inner(
        &self,
        uri: &Uri,
        force_http1: bool,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamIo, ConnectError>> + Send + '_>> {
        let uri = uri.clone();
        Box::pin(async move {
            let scheme = uri.scheme_str().unwrap_or("http");
            let tls = match scheme {
                "http" => false,
                "https" => true,
                other => {
                    return Err(ConnectError::UnsupportedScheme(other.to_string()));
                }
            };
            let host = uri
                .host()
                .ok_or(ConnectError::MissingHost)?
                .trim_matches(['[', ']'])
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let default_port = if tls { 443 } else { 80 };
            let port = match uri.port_u16() {
                Some(port) => {
                    if port == 0 {
                        return Err(ConnectError::InvalidPort("0".to_string()));
                    }
                    port
                }
                None => default_port,
            };

            let policy = self.security.current();
            policy
                .authorize(&host, port)
                .map_err(|error| ConnectError::NotAuthorized(error.to_string()))?;

            let cfg = self.config.current();
            let connect_timeout = Duration::from_secs(cfg.timeouts.connect_secs);
            let deadline = Instant::now() + connect_timeout;

            let ips = if let Ok(ip) = host.parse::<IpAddr>() {
                vec![ip]
            } else {
                let lookup =
                    tokio::time::timeout_at(deadline, self.resolver.lookup_ip(host.to_string()))
                        .await
                        .map_err(|_| ConnectError::Timeout)?
                        .map_err(|error| ConnectError::Dns {
                            host: host.clone(),
                            reason: error.to_string(),
                        })?;
                lookup.iter().collect::<Vec<_>>()
            };

            if ips.is_empty() {
                return Err(ConnectError::NoAddresses { host });
            }

            let mut allowed = Vec::with_capacity(ips.len());
            let mut last_block = None;
            for ip in ips {
                match ensure_ip_allowed(ip, policy.allow_private_network) {
                    Ok(()) => allowed.push(ip),
                    Err(error) => {
                        tracing::debug!(
                            host = %host,
                            ip = %ip,
                            "skipping upstream address blocked by SSRF policy"
                        );
                        last_block = Some(error);
                    }
                }
            }
            if allowed.is_empty() {
                let reason = last_block
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no global addresses".to_string());
                return Err(ConnectError::BlockedAddress { host, reason });
            }

            let mut last_error = None;
            for ip in allowed {
                let addr = SocketAddr::new(ip, port);
                let attempt = self.connect_addr(
                    addr,
                    &host,
                    tls,
                    !force_http1 && cfg.proxy.http2,
                    cfg.security.verify_upstream_tls,
                );
                match tokio::time::timeout_at(deadline, attempt).await {
                    Ok(Ok(io)) => return Ok(io),
                    Ok(Err(error)) => {
                        tracing::debug!(host = %host, ip = %ip, %error, "upstream connect attempt failed");
                        last_error = Some(error);
                    }
                    Err(_) => return Err(ConnectError::Timeout),
                }
            }

            Err(last_error.unwrap_or(ConnectError::NoAddresses { host }))
        })
    }

    async fn connect_addr(
        &self,
        addr: SocketAddr,
        host: &str,
        tls: bool,
        allow_h2: bool,
        verify_tls: bool,
    ) -> Result<UpstreamIo, ConnectError> {
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|error| ConnectError::Connect {
                host: host.to_string(),
                reason: error.to_string(),
            })?;
        let _ = tcp.set_nodelay(true);

        if !tls {
            return Ok(UpstreamIo {
                inner: Box::pin(tcp),
                h2: false,
            });
        }

        let config = match (verify_tls, allow_h2) {
            (true, true) => &self.tls.verified_h2,
            (true, false) => &self.tls.verified_h1,
            (false, true) => &self.tls.insecure_h2,
            (false, false) => &self.tls.insecure_h1,
        };
        let server_name = server_name_for(host)?;
        let connector = TlsConnector::from(Arc::clone(config));
        let stream =
            connector
                .connect(server_name, tcp)
                .await
                .map_err(|error| ConnectError::Tls {
                    host: host.to_string(),
                    reason: error.to_string(),
                })?;
        let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
        Ok(UpstreamIo {
            inner: Box::pin(stream),
            h2,
        })
    }
}

impl Service<Uri> for UpstreamConnector {
    type Response = TokioIoUpstream;
    type Error = ConnectError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let connector = self.clone();
        Box::pin(async move {
            connector
                .connect_inner(&uri, false)
                .await
                .map(|io| TokioIoUpstream(TokioIo::new(io)))
        })
    }
}

/// Wrapper around [`hyper_util::rt::TokioIo`] so it can be named in the
/// connector's associated type.
#[derive(Debug)]
pub struct TokioIoUpstream(hyper_util::rt::TokioIo<UpstreamIo>);

impl hyper::rt::Read for TokioIoUpstream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl hyper::rt::Write for TokioIoUpstream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
}

impl Connection for TokioIoUpstream {
    fn connected(&self) -> Connected {
        self.0.inner().connected()
    }
}

impl TlsConfigs {
    fn new() -> anyhow::Result<Self> {
        // rustls 0.23 needs a process-wide default crypto provider. Prefer
        // ring; ignore the error when another provider was already installed.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let provider = CryptoProvider::get_default()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no rustls crypto provider is available"))?;

        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for error in &native.errors {
            tracing::debug!(%error, "failed to load a native root certificate");
        }
        for cert in native.certs {
            if let Err(error) = roots.add(cert) {
                tracing::debug!(%error, "failed to add a native root certificate");
            }
        }
        if roots.is_empty() {
            tracing::warn!("no native CA certificates found; falling back to webpki-roots");
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        tracing::debug!(roots = roots.len(), "upstream TLS trust store loaded");

        let verified = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let insecure = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier {
                provider: provider.clone(),
            }))
            .with_no_client_auth();

        Ok(Self {
            verified_h1: Arc::new(with_alpn(verified.clone(), false)),
            verified_h2: Arc::new(with_alpn(verified, true)),
            insecure_h1: Arc::new(with_alpn(insecure.clone(), false)),
            insecure_h2: Arc::new(with_alpn(insecure, true)),
        })
    }
}

fn with_alpn(mut config: ClientConfig, h2: bool) -> ClientConfig {
    config.alpn_protocols = if h2 {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    config
}

fn server_name_for(host: &str) -> Result<ServerName<'static>, ConnectError> {
    // `TryFrom<String>` accepts both DNS names and IP literals.
    ServerName::try_from(host.to_string()).map_err(|_| ConnectError::Connect {
        host: host.to_string(),
        reason: "invalid TLS server name".to_string(),
    })
}

/// Certificate verifier used only when `verify_upstream_tls = false`.
#[derive(Debug)]
struct NoVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
