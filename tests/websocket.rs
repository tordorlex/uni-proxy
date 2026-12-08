mod common;

use common::*;

#[tokio::test]
async fn tunnels_raw_websocket_bytes_bidirectionally() {
    let upstream_port = spawn_ws_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await
    .unwrap();

    // Deliberately not a valid WebSocket frame. The gateway must not parse or
    // re-encode frames; it is a raw bidirectional byte tunnel.
    let payload: Vec<u8> = (0..8192).map(|index| (index % 251) as u8).collect();
    let echoed = ws_echo(gateway.gateway_port, upstream_port, &payload)
        .await
        .unwrap();
    assert_eq!(echoed, payload);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn requires_websocket_upgrade_headers() {
    let upstream_port = spawn_ws_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await
    .unwrap();

    let (status, _, body) = http_request(
        gateway.gateway_port,
        axum::http::Method::GET,
        &format!("/ws://127.0.0.1:{upstream_port}/echo"),
        &[],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("Upgrade"));

    gateway.shutdown().await.unwrap();
}
