mod common;

use anyhow::Result;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;
use universal_proxy::cli::client::AdminClient;
use universal_proxy::config::{save_atomic, Config};
use universal_proxy::management::{CheckResponse, ReloadResponse, WhitelistResponse};

#[tokio::test]
async fn denies_target_not_in_whitelist() {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec!["allowed.example".to_string()],
        vec![upstream_port],
    )
    .await
    .unwrap();

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("{}/echo", gateway.target_prefix()),
        &[],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("whitelist"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn blocks_private_targets_when_disabled() {
    let upstream_port = spawn_echo_upstream().await;
    let gateway =
        start_test_gateway_with(upstream_port, Vec::new(), vec![upstream_port], false, false)
            .await
            .unwrap();

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("{}/echo", gateway.target_prefix()),
        &[],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("SSRF"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn blocks_ports_outside_allowed_ports() {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![443],
    )
    .await
    .unwrap();

    let (status, _, body) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("{}/echo", gateway.target_prefix()),
        &[],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("allowed_ports"));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn whitelist_add_remove_is_persisted_and_hot_reloaded() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port, 443],
    )
    .await?;
    let client = AdminClient::new(gateway.socket());

    let added: WhitelistResponse = client
        .post("/whitelist", json!({ "target": "api.example.com" }))
        .await?;
    assert_eq!(added.count, 2);
    assert!(added
        .targets
        .iter()
        .any(|entry| entry.target == "api.example.com"));

    let on_disk = Config::load(&gateway.config_path())?;
    assert!(on_disk
        .security
        .whitelist
        .targets
        .iter()
        .any(|target| target == "api.example.com"));

    let check: CheckResponse = client
        .post("/whitelist/check", json!({ "target": "api.example.com" }))
        .await?;
    assert!(check.allowed, "expected allowed, got {check:?}");
    assert_eq!(check.matched_rule.as_deref(), Some("api.example.com"));

    // Existing connections and the original target keep working after a
    // whitelist mutation.
    let (status, _, _) = http_request(
        gateway.gateway_port,
        Method::GET,
        &format!("{}/echo", gateway.target_prefix()),
        &[],
        Vec::new(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let removed: WhitelistResponse = client
        .delete("/whitelist", json!({ "target": "api.example.com" }))
        .await?;
    assert_eq!(removed.count, 1);
    let check: CheckResponse = client
        .post("/whitelist/check", json!({ "target": "api.example.com" }))
        .await?;
    assert!(!check.allowed);

    gateway.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn manual_config_reload_applies_new_whitelist() -> Result<()> {
    let upstream_port = spawn_echo_upstream().await;
    let gateway = start_test_gateway(
        upstream_port,
        vec![format!("127.0.0.1:{upstream_port}")],
        vec![upstream_port, 443],
    )
    .await?;
    let client = AdminClient::new(gateway.socket());

    let mut config = Config::load(&gateway.config_path())?;
    config
        .security
        .whitelist
        .targets
        .push("reloaded.example".to_string());
    save_atomic(&gateway.config_path(), &config)?;

    let response: ReloadResponse = client.post_empty("/reload").await?;
    assert_eq!(response.whitelist_rules, 2);
    let check: CheckResponse = client
        .post("/whitelist/check", json!({ "target": "reloaded.example" }))
        .await?;
    assert!(check.allowed);

    gateway.shutdown().await?;
    Ok(())
}
