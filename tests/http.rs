mod common;

use anyhow::Result;
use axum::http::{Method, StatusCode, Version};
use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::Value;
use tokio::net::TcpStream;

#[tokio::test]
async fn forwards_method_path_query_headers_and_body() {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port, 443],
    )
    .await
    .unwrap();

    let path = format!("{}/echo/foo?a=1%2F2&b=two", gateway.target_prefix());
    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &path,
        &[
            ("Authorization", "Bearer sk-test"),
            ("X-Test", "yes"),
            ("Connection", "keep-alive, x-remove"),
            ("X-Remove", "nope"),
            ("Proxy-Connection", "keep-alive"),
        ],
        Vec::new(),
    )
    .await
    .unwrap();

    assert_eq!(status, StatusCode::OK);
    let echoed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed["method"], "GET");
    assert_eq!(echoed["path"], "/echo/foo?a=1%2F2&b=two");
    assert_eq!(echoed["headers"]["authorization"], "Bearer sk-test");
    assert_eq!(echoed["headers"]["x-test"], "yes");
    assert_eq!(
        echoed["headers"]["host"],
        format!("127.0.0.1:{upstream_port}")
    );
    assert!(echoed["headers"].get("x-remove").is_none());
    assert!(echoed["headers"].get("proxy-connection").is_none());
    assert!(echoed["headers"].get("connection").is_none());

    let body_payload = "hello 世界".as_bytes().to_vec();
    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::POST,
        &format!("{}/upload", gateway.target_prefix()),
        &[("Content-Type", "application/octet-stream")],
        body_payload.clone(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let echoed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["body_len"], body_payload.len());
    assert_eq!(echoed["body"], "hello 世界");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rewrites_redirect_location_to_stay_behind_gateway() {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await
    .unwrap();

    let (status, headers, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("{}/redirect", gateway.target_prefix()),
        &[],
        Vec::new(),
    )
    .await
    .unwrap();

    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        headers.get("location").unwrap(),
        &format!(
            "http://127.0.0.1:{}/https://example.com/login?next=1",
            gateway.gateway_port
        )
    );

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_unknown_target_without_a_gateway_route() {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await
    .unwrap();

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/not-a-target",
        &[],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("missing target URL"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn supports_http2_cleartext_requests() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await?;

    let stream = TcpStream::connect(("127.0.0.1", gateway.gateway_port)).await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let uri = format!(
        "http://127.0.0.1:{}/http://127.0.0.1:{}/echo?h2=yes",
        gateway.gateway_port, upstream_port
    );
    let request = axum::http::Request::builder()
        .uri(uri)
        .body(Full::<Bytes>::new(Bytes::new()))?;
    let response = sender.send_request(request).await?;
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await?.to_bytes();
    let echoed: Value = serde_json::from_slice(&body)?;
    assert_eq!(echoed["path"], "/echo?h2=yes");

    gateway.shutdown().await?;
    Ok(())
}
