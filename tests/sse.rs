mod common;

use std::time::Duration;

use anyhow::Result;
use axum::http::{header, Request};
use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

#[tokio::test]
async fn streams_sse_events_without_buffering() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await?;

    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let uri = format!(
        "http://127.0.0.1:{}/http://127.0.0.1:{}/sse",
        gateway.gateway_port, upstream_port
    );
    let request = Request::builder()
        .uri(uri)
        .header(header::ACCEPT, "text/event-stream")
        .body(Full::new(Bytes::new()))?;
    let response = client.request(request).await?;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );

    let mut body = response.into_body();
    let first = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("first SSE frame should arrive before the upstream finishes")
        .expect("body ended early")
        .expect("body error");
    let first = first.into_data().expect("first frame should be data");
    assert_eq!(&first[..], b"data: event-0\n\n");

    let rest = tokio::time::timeout(Duration::from_secs(5), body.collect())
        .await
        .expect("remaining SSE frames timed out")?
        .to_bytes();
    let rest = String::from_utf8_lossy(&rest);
    assert!(rest.contains("data: event-1"));
    assert!(rest.contains("data: event-2"));

    gateway.shutdown().await?;
    Ok(())
}
