mod common;

use anyhow::Result;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::Value;

#[tokio::test]
async fn forwards_https_to_a_tls_upstream_when_verification_is_disabled() -> Result<()> {
    let upstream_port = spawn_tls_echo_upstream().await;
    let gateway = start_test_gateway_full(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
        true,
        true,
        false,
    )
    .await?;

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("/https://127.0.0.1:{upstream_port}/echo?tls=1"),
        &[("Authorization", "Bearer tls-test")],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let echoed: Value = serde_json::from_slice(&body)?;
    assert_eq!(echoed["path"], "/echo?tls=1");
    assert_eq!(echoed["headers"]["authorization"], "Bearer tls-test");

    gateway.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn rejects_an_untrusted_upstream_certificate_by_default() -> Result<()> {
    let upstream_port = spawn_tls_echo_upstream().await;
    let gateway = start_test_gateway_full(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
        true,
        true,
        true,
    )
    .await?;

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("/https://127.0.0.1:{upstream_port}/echo"),
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(String::from_utf8_lossy(&body).contains("TLS"));

    gateway.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn negotiates_http2_with_the_upstream_over_tls() -> Result<()> {
    let upstream_port = spawn_tls_h2_echo_upstream().await;
    let gateway = start_test_gateway_full(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
        true,
        true,
        false,
    )
    .await?;

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("/https://127.0.0.1:{upstream_port}/echo?alpn=h2"),
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let echoed: Value = serde_json::from_slice(&body)?;
    assert_eq!(echoed["path"], "/echo?alpn=h2");
    assert_eq!(echoed["version"], "HTTP/2.0");

    gateway.shutdown().await?;
    Ok(())
}
