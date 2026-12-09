mod common;

use anyhow::{Context, Result};
use axum::http::{header, Method, StatusCode};
use common::*;
use serde_json::{json, Value};
use universal_proxy::cli::client::AdminClient;
use universal_proxy::config::{save_atomic, Config};
use universal_proxy::management::{ReloadResponse, StatusResponse};
use universal_proxy::plugins::PluginListResponse;

fn find_plugin<'a>(
    list: &'a PluginListResponse,
    id: &str,
) -> &'a universal_proxy::plugins::PluginInfo {
    list.plugins
        .iter()
        .find(|plugin| plugin.id == id)
        .with_context(|| format!("plugin {id} missing from list"))
        .unwrap()
}

#[tokio::test]
async fn status_page_plugin_lifecycle_is_hot_swappable() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await?;
    let client = AdminClient::new(gateway.socket());

    // The catalog is visible while nothing is mounted.
    let list: PluginListResponse = client.get("/plugins").await?;
    assert_eq!(list.installed, 0);
    assert_eq!(list.enabled, 0);
    let plugin = find_plugin(&list, "status-page");
    assert!(!plugin.installed);
    assert!(!plugin.enabled);
    assert_eq!(plugin.status, "available");
    assert_eq!(
        plugin.public_url,
        format!("{}/_upx/status", list.public_base_url)
    );

    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_ne!(status, StatusCode::OK);

    // Installing persists the id but does not mount routes.
    let list: PluginListResponse = client
        .post("/plugins/install", json!({ "id": "status-page" }))
        .await?;
    let plugin = find_plugin(&list, "status-page");
    assert!(plugin.installed);
    assert!(!plugin.enabled);
    assert_eq!(plugin.status, "disabled");
    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(String::from_utf8_lossy(&body).contains("not enabled"));

    // Enabling is applied without restarting the gateway.
    let list: PluginListResponse = client
        .post("/plugins/enable", json!({ "id": "status-page" }))
        .await?;
    assert!(find_plugin(&list, "status-page").enabled);

    let (status, headers, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    let page = String::from_utf8_lossy(&body);
    assert!(page.contains("Universal Proxy"));
    assert!(page.contains("访问状态"));

    // HEAD must keep headers but carry no body.
    let (status, headers, body) = http_request(
        gateway.gateway_port,
        Method::HEAD,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert!(headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > 0));

    // Generate real proxy traffic; plugin requests must not be counted.
    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::POST,
        &format!("{}/hello", gateway.target_prefix()),
        &[],
        b"plugin-test".to_vec(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status/api/live",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let live: Value = serde_json::from_slice(&body)?;
    assert_eq!(live["status"], "running");
    assert_eq!(live["requests_total"], 1);
    assert!(live["enabled_plugins"]
        .as_array()
        .context("enabled_plugins must be an array")?
        .iter()
        .any(|value| value == "status-page"));

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status/api/traffic?period=today&group_by=target",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let traffic: Value = serde_json::from_slice(&body)?;
    assert_eq!(traffic["persistence"], true);
    assert_eq!(traffic["report"]["totals"]["requests"], 1);
    assert_eq!(traffic["report"]["rows"][0]["key"], "127.0.0.1");
    assert!(
        traffic["report"]["totals"]["download_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );

    let status: StatusResponse = client.get("/status").await?;
    assert_eq!(status.plugins_installed, 1);
    assert_eq!(status.plugins_enabled, 1);

    // A manual `upx reload` also applies plugin selection changes.
    let mut config = Config::load(&gateway.config_path())?;
    config.plugins.enabled.clear();
    save_atomic(&gateway.config_path(), &config)?;
    let _: ReloadResponse = client.post_empty("/reload").await?;
    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let status: StatusResponse = client.get("/status").await?;
    assert_eq!(status.plugins_enabled, 0);
    assert_eq!(status.plugins_installed, 1);

    // Disabling is hot as well; uninstalling removes the persisted id.
    let _: PluginListResponse = client
        .post("/plugins/enable", json!({ "id": "status-page" }))
        .await?;
    let list: PluginListResponse = client
        .post("/plugins/disable", json!({ "id": "status-page" }))
        .await?;
    assert!(!find_plugin(&list, "status-page").enabled);
    assert!(find_plugin(&list, "status-page").installed);
    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Uninstalling while enabled also unmounts the plugin.
    let _: PluginListResponse = client
        .post("/plugins/enable", json!({ "id": "status-page" }))
        .await?;
    let list: PluginListResponse = client
        .post("/plugins/uninstall", json!({ "id": "status-page" }))
        .await?;
    assert!(!find_plugin(&list, "status-page").installed);
    assert!(!find_plugin(&list, "status-page").enabled);
    assert_eq!(list.installed, 0);
    assert_eq!(list.enabled, 0);
    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/status",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let config = Config::load(&gateway.config_path())?;
    assert!(config.plugins.installed.is_empty());
    assert!(config.plugins.enabled.is_empty());

    gateway.shutdown().await
}

#[tokio::test]
async fn traffic_api_plugin_serves_cors_json() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port],
    )
    .await?;
    let client = AdminClient::new(gateway.socket());

    let _: PluginListResponse = client
        .post("/plugins/install", json!({ "id": "traffic-api" }))
        .await?;
    let _: PluginListResponse = client
        .post("/plugins/enable", json!({ "id": "traffic-api" }))
        .await?;

    let (status, headers, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/traffic",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("*")
    );
    let index: Value = serde_json::from_slice(&body)?;
    assert_eq!(index["name"], "Public Traffic API");
    assert!(index["endpoints"]["report"]
        .as_str()
        .unwrap()
        .contains("/report"));

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/traffic/live",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let live: Value = serde_json::from_slice(&body)?;
    assert_eq!(live["status"], "running");

    let (status, headers, _) = http_request(
        gateway.gateway_port,
        Method::OPTIONS,
        "/_upx/traffic/live",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("*")
    );

    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/traffic/report?period=bogus",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        "/_upx/traffic/report?group_by=bogus",
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    gateway.shutdown().await
}

#[test]
fn config_validation_rejects_inconsistent_plugin_state() {
    let mut config = Config::default();
    config.plugins.enabled = vec!["status-page".into()];
    let error = format!("{:#}", config.validate().unwrap_err());
    assert!(error.contains("not installed"), "unexpected error: {error}");

    let mut config = Config::default();
    config.plugins.installed = vec!["unknown-plugin".into()];
    let error = format!("{:#}", config.validate().unwrap_err());
    assert!(
        error.contains("unknown plugin"),
        "unexpected error: {error}"
    );

    let mut config = Config::default();
    config.plugins.installed = vec!["status-page".into()];
    config.plugins.enabled = vec!["status-page".into()];
    assert!(config.validate().is_ok());
}
