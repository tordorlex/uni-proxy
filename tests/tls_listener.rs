mod common;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use axum::http::{header, Method, StatusCode, Version};
use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

struct TestCertificate {
    _dir: tempfile::TempDir,
    cert_path: PathBuf,
    key_path: PathBuf,
    der: rustls::pki_types::CertificateDer<'static>,
}

fn test_certificate() -> Result<TestCertificate> {
    let dir = tempfile::tempdir()?;
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])?;
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, certified.cert.pem())?;
    std::fs::write(&key_path, certified.signing_key.serialize_pem())?;
    Ok(TestCertificate {
        _dir: dir,
        cert_path,
        key_path,
        der: certified.cert.der().clone(),
    })
}

fn tls_client_config(cert: &TestCertificate, alpn: &[&[u8]]) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(cert.der.clone())?;
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|value| value.to_vec()).collect();
    Ok(config)
}

#[tokio::test]
async fn terminates_tls_for_https_clients() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let cert = test_certificate()?;
    let gateway = start_test_gateway_native_tls(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
        cert.cert_path.clone(),
        cert.key_path.clone(),
    )
    .await?;

    let tcp = TcpStream::connect(("127.0.0.1", gateway.gateway_port)).await?;
    let connector = TlsConnector::from(Arc::new(tls_client_config(&cert, &[b"http/1.1"])?));
    let tls = connector
        .connect(ServerName::try_from("127.0.0.1".to_string())?, tcp)
        .await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = axum::http::Request::builder()
        .uri(format!(
            "/http://127.0.0.1:{}/echo?native=tls",
            upstream_port
        ))
        .header(header::HOST, format!("127.0.0.1:{}", gateway.gateway_port))
        .method(Method::GET)
        .body(Full::<Bytes>::new(Bytes::new()))?;
    let response = sender.send_request(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_11);
    let body = response.into_body().collect().await?.to_bytes();
    let echoed: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(echoed["path"], "/echo?native=tls");

    gateway.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn negotiates_http2_with_https_clients() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let cert = test_certificate()?;
    let gateway = start_test_gateway_native_tls(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
        cert.cert_path.clone(),
        cert.key_path.clone(),
    )
    .await?;

    let tcp = TcpStream::connect(("127.0.0.1", gateway.gateway_port)).await?;
    let connector = TlsConnector::from(Arc::new(tls_client_config(&cert, &[b"h2"])?));
    let tls = connector
        .connect(ServerName::try_from("127.0.0.1".to_string())?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let uri = format!(
        "https://127.0.0.1:{}/http://127.0.0.1:{}/echo?native=h2",
        gateway.gateway_port, upstream_port
    );
    let request = axum::http::Request::builder()
        .uri(uri)
        .method(Method::GET)
        .body(Full::<Bytes>::new(Bytes::new()))?;
    let response = sender.send_request(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_2);
    let body = response.into_body().collect().await?.to_bytes();
    let echoed: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(echoed["path"], "/echo?native=h2");

    gateway.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn tunnels_wss_over_the_native_tls_listener() -> Result<()> {
    let upstream_port = spawn_ws_upstream().await;
    let cert = test_certificate()?;
    let gateway = start_test_gateway_native_tls(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
        cert.cert_path.clone(),
        cert.key_path.clone(),
    )
    .await?;

    let tcp = TcpStream::connect(("127.0.0.1", gateway.gateway_port)).await?;
    let connector = TlsConnector::from(Arc::new(tls_client_config(&cert, &[b"http/1.1"])?));
    let tls = connector
        .connect(ServerName::try_from("127.0.0.1".to_string())?, tcp)
        .await?;

    let payload = b"wss-raw-bytes".to_vec();
    let echoed = ws_echo_on(tls, gateway.gateway_port, upstream_port, &payload).await?;
    assert_eq!(echoed, payload);

    gateway.shutdown().await?;
    Ok(())
}
