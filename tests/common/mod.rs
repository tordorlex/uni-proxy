#![allow(dead_code)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use futures_util::stream;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::Service;

use universal_proxy::config::{save_atomic, Config, ServerTlsConfig};
use universal_proxy::gateway::server::{start, RunningGateway};

pub struct TestGateway {
    pub gateway: RunningGateway,
    pub dir: TempDir,
    pub gateway_port: u16,
    pub upstream_port: u16,
}

impl TestGateway {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.gateway_port)
    }

    pub fn target_prefix(&self) -> String {
        format!("/http://127.0.0.1:{}", self.upstream_port)
    }

    pub fn proxy_url(&self, path: &str) -> String {
        format!(
            "http://127.0.0.1:{}{}{}",
            self.gateway_port,
            self.target_prefix(),
            path
        )
    }

    pub fn socket(&self) -> PathBuf {
        self.gateway.socket_path.clone()
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    pub async fn shutdown(self) -> Result<()> {
        let TestGateway { gateway, .. } = self;
        gateway.shutdown().await
    }
}

pub async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

pub async fn start_test_gateway(
    upstream_port: u16,
    targets: Vec<String>,
    allowed_ports: Vec<u16>,
) -> Result<TestGateway> {
    start_test_gateway_with(upstream_port, targets, allowed_ports, true, true).await
}

pub async fn start_test_gateway_with(
    upstream_port: u16,
    targets: Vec<String>,
    allowed_ports: Vec<u16>,
    allow_private: bool,
    whitelist_enabled: bool,
) -> Result<TestGateway> {
    start_test_gateway_full(
        upstream_port,
        targets,
        allowed_ports,
        allow_private,
        whitelist_enabled,
        true,
    )
    .await
}

pub async fn start_test_gateway_full(
    upstream_port: u16,
    targets: Vec<String>,
    allowed_ports: Vec<u16>,
    allow_private: bool,
    whitelist_enabled: bool,
    verify_upstream_tls: bool,
) -> Result<TestGateway> {
    start_test_gateway_tls_config(
        upstream_port,
        targets,
        allowed_ports,
        allow_private,
        whitelist_enabled,
        verify_upstream_tls,
        None,
    )
    .await
}

pub async fn start_test_gateway_native_tls(
    upstream_port: u16,
    targets: Vec<String>,
    allowed_ports: Vec<u16>,
    cert: PathBuf,
    key: PathBuf,
) -> Result<TestGateway> {
    start_test_gateway_tls_config(
        upstream_port,
        targets,
        allowed_ports,
        true,
        true,
        true,
        Some(ServerTlsConfig { cert, key }),
    )
    .await
}

async fn start_test_gateway_tls_config(
    upstream_port: u16,
    targets: Vec<String>,
    allowed_ports: Vec<u16>,
    allow_private: bool,
    whitelist_enabled: bool,
    verify_upstream_tls: bool,
    native_tls: Option<ServerTlsConfig>,
) -> Result<TestGateway> {
    let dir = tempfile::tempdir().context("failed to create temp dir")?;
    let gateway_port = free_port().await;
    let config_path = dir.path().join("config.toml");

    let mut config = Config::default();
    config.server.host = "127.0.0.1".to_string();
    config.server.port = gateway_port;
    config.server.workers = 1;
    let scheme = if native_tls.is_some() {
        "https"
    } else {
        "http"
    };
    config.server.public_base_url = Some(format!("{scheme}://127.0.0.1:{gateway_port}"));
    config.server.tls = native_tls;
    config.management.socket = dir.path().join("admin.sock");
    config.proxy.max_connections = 128;
    config.security.allow_private_network = allow_private;
    config.security.verify_upstream_tls = verify_upstream_tls;
    config.security.allowed_ports = allowed_ports;
    config.security.whitelist.enabled = whitelist_enabled;
    config.security.whitelist.targets = targets;
    config.timeouts.connect_secs = 3;
    config.timeouts.response_header_secs = 5;
    config.timeouts.body_idle_secs = 10;
    config.timeouts.sse_idle_secs = 10;
    config.timeouts.websocket_idle_secs = 30;
    config.connection_pool.max_idle_per_host = 8;
    config.connection_pool.idle_timeout_secs = 30;
    config.connection_pool.max_upstream_hosts = 64;
    config.traffic.enabled = true;
    config.traffic.database = dir.path().join("traffic.db");
    config.traffic.flush_interval_secs = 1;
    config.traffic.retention_days = 7;
    config.logging.level = "warn".to_string();
    config.logging.format = universal_proxy::config::LogFormat::Text;

    save_atomic(&config_path, &config)?;
    let gateway = start(config_path, config).await?;

    Ok(TestGateway {
        gateway,
        dir,
        gateway_port,
        upstream_port,
    })
}

pub async fn spawn_upstream(router: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr.port()
}

pub async fn spawn_echo_upstream() -> u16 {
    let router = Router::new()
        .route("/sse", get(sse_handler))
        .route("/redirect", get(redirect_handler))
        .fallback(echo_handler);
    spawn_upstream(router).await
}

async fn echo_handler(req: Request) -> Response {
    let method = req.method().clone();
    let path = req
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let headers = headers_to_json(req.headers());
    let version = format!("{:?}", req.version());
    let body = req.into_body().collect().await.unwrap().to_bytes();
    let payload = json!({
        "method": method.as_str(),
        "version": version,
        "path": path,
        "headers": headers,
        "body": String::from_utf8_lossy(&body),
        "body_len": body.len(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap()
}

async fn redirect_handler() -> Response {
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, "https://example.com/login?next=1")
        .body(Body::from("redirecting"))
        .unwrap()
}

async fn sse_handler() -> Response {
    let events = stream::unfold(0u8, |index| async move {
        if index >= 3 {
            return None;
        }
        if index > 0 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let payload = format!("data: event-{index}\n\n");
        Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), index + 1))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(events))
        .unwrap()
}

fn headers_to_json(headers: &HeaderMap) -> Value {
    let mut map = serde_json::Map::new();
    for (name, value) in headers {
        map.insert(
            name.as_str().to_string(),
            Value::String(String::from_utf8_lossy(value.as_bytes()).to_string()),
        );
    }
    Value::Object(map)
}

pub async fn http_request(
    gateway_port: u16,
    method: Method,
    path_and_query: &str,
    headers: &[(&str, &str)],
    body: impl Into<Bytes>,
) -> Result<(StatusCode, HeaderMap, Bytes)> {
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let uri: Uri = format!("http://127.0.0.1:{gateway_port}{path_and_query}")
        .parse()
        .context("invalid proxy test URI")?;
    let mut builder = axum::http::Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(Full::new(body.into()))
        .context("failed to build test request")?;
    let response = tokio::time::timeout(Duration::from_secs(10), client.request(request))
        .await
        .context("gateway request timed out")?
        .context("gateway request failed")?;
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = tokio::time::timeout(Duration::from_secs(10), response.into_body().collect())
        .await
        .context("response body timed out")?
        .context("failed to read response body")?
        .to_bytes();
    Ok((status, headers, bytes))
}

pub async fn spawn_ws_upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let service = service_fn(ws_handler);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    addr.port()
}

async fn ws_handler(
    mut req: axum::http::Request<hyper::body::Incoming>,
) -> Result<Response<Empty<Bytes>>, Infallible> {
    let accept = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("dGVzdA==")
        .to_string();
    let upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        if let Ok(upgraded) = upgrade.await {
            let io = TokioIo::new(upgraded);
            let (mut reader, mut writer) = tokio::io::split(io);
            let mut buffer = [0u8; 4096];
            loop {
                match reader.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if writer.write_all(&buffer[..read]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    Ok(Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("Sec-WebSocket-Accept", accept)
        .body(Empty::new())
        .unwrap())
}

pub async fn ws_echo(gateway_port: u16, upstream_port: u16, payload: &[u8]) -> Result<Vec<u8>> {
    let stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], gateway_port))).await?;
    ws_echo_on(stream, gateway_port, upstream_port, payload).await
}

pub async fn ws_echo_on<S>(
    stream: S,
    gateway_port: u16,
    upstream_port: u16,
    payload: &[u8],
) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .context("client handshake failed")?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });

    let request = axum::http::Request::builder()
        .method(Method::GET)
        .uri(format!("/ws://127.0.0.1:{upstream_port}/echo"))
        .header(header::HOST, format!("127.0.0.1:{gateway_port}"))
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Version", "13")
        .body(Empty::<Bytes>::new())?;
    let mut response = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
        .await
        .context("upgrade request timed out")?
        .context("upgrade request failed")?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        bail!(
            "expected 101, got {}: {}",
            response.status(),
            String::from_utf8_lossy(&response.into_body().collect().await?.to_bytes())
        );
    }

    let upgraded = tokio::time::timeout(Duration::from_secs(5), hyper::upgrade::on(&mut response))
        .await
        .context("downstream upgrade timed out")?
        .context("downstream upgrade failed")?;
    let mut io = TokioIo::new(upgraded);
    io.write_all(payload).await?;
    let mut echoed = vec![0u8; payload.len()];
    tokio::time::timeout(Duration::from_secs(5), io.read_exact(&mut echoed))
        .await
        .context("websocket echo timed out")??;
    Ok(echoed)
}

pub async fn spawn_tls_echo_upstream() -> u16 {
    spawn_tls_echo_upstream_with_alpn(false).await
}

pub async fn spawn_tls_h2_echo_upstream() -> u16 {
    spawn_tls_echo_upstream_with_alpn(true).await
}

async fn spawn_tls_echo_upstream_with_alpn(h2: bool) -> u16 {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let certificate = certified.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    let mut tls_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    if h2 {
        tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    }
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let router = Router::new().fallback(echo_handler);
                let service = service_fn(move |req: Request<Incoming>| {
                    let mut app = router.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let req = axum::http::Request::from_parts(parts, Body::new(body));
                        let result: std::result::Result<_, Infallible> =
                            Service::call(&mut app, req).await;
                        result
                    }
                });
                let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                let _ = builder.serve_connection(TokioIo::new(tls), service).await;
            });
        }
    });
    addr.port()
}
