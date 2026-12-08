mod common;

use anyhow::Result;
use axum::http::{Method, StatusCode};
use common::*;
use universal_proxy::cli::client::AdminClient;
use universal_proxy::management::{LiveResponse, StatusResponse};
use universal_proxy::traffic::storage::{GroupBy, TrafficStore};
use universal_proxy::traffic::TrafficReport;

#[tokio::test]
async fn counts_traffic_exposes_live_metrics_and_persists_on_shutdown() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await?;

    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("{}/echo", gateway.target_prefix()),
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let payload = b"traffic-body".to_vec();
    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::POST,
        &format!("{}/upload", gateway.target_prefix()),
        &[],
        payload.clone(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(gateway.socket())?.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "management socket must not be accessible by other users"
        );
    }

    let client = AdminClient::new(gateway.socket());
    let report: TrafficReport = client.get("/traffic?period=today&group_by=target").await?;
    assert_eq!(report.totals.requests, 2);
    assert_eq!(report.totals.upload_bytes, payload.len() as u64);
    assert!(report.totals.download_bytes > 0);
    assert_eq!(report.rows.len(), 1);
    assert_eq!(report.rows[0].key, "127.0.0.1");
    assert_eq!(report.rows[0].requests, 2);

    let live: LiveResponse = client.get("/traffic/live").await?;
    assert!(live.running);
    assert_eq!(live.snapshot.requests_total, 2);
    assert_eq!(live.snapshot.upload_bytes_total, payload.len() as u64);
    assert_eq!(live.snapshot.active_connections, 0);

    let status: StatusResponse = client.get("/status").await?;
    assert_eq!(status.status, "running");
    assert_eq!(status.requests_total, 2);
    assert_eq!(status.whitelist_rules, 1);

    let TestGateway { gateway, dir, .. } = gateway;
    let database = dir.path().join("traffic.db");
    gateway.shutdown().await?;

    let store = TrafficStore::open(&database).await?;
    let persisted = store
        .report("all", 0, i64::MAX, None, GroupBy::Target)
        .await?;
    assert_eq!(persisted.totals.requests, 2);
    assert_eq!(persisted.totals.upload_bytes, payload.len() as u64);
    assert!(persisted.totals.download_bytes > 0);
    Ok(())
}
