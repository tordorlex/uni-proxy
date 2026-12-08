use anyhow::Result;
use serde_json::json;

use crate::cli::client::AdminClient;
use crate::cli::print_whitelist;
use crate::management::{CheckResponse, WhitelistResponse};

pub async fn list(client: &AdminClient) -> Result<()> {
    let response: WhitelistResponse = client.get("/whitelist").await?;
    print_whitelist(&response);
    Ok(())
}

pub async fn add(client: &AdminClient, target: String) -> Result<()> {
    let response: WhitelistResponse = client
        .post("/whitelist", json!({ "target": target }))
        .await?;
    println!("Added {target}.");
    println!();
    print_whitelist(&response);
    Ok(())
}

pub async fn remove(client: &AdminClient, target: String) -> Result<()> {
    let response: WhitelistResponse = client
        .delete("/whitelist", json!({ "target": target }))
        .await?;
    println!("Removed {target}.");
    println!();
    print_whitelist(&response);
    Ok(())
}

pub async fn check(client: &AdminClient, target: String, port: Option<u16>) -> Result<()> {
    let response: CheckResponse = client
        .post(
            "/whitelist/check",
            json!({ "target": target, "port": port }),
        )
        .await?;
    if response.allowed {
        println!("✓ Allowed: {}:{}", response.target, response.port);
        if let Some(rule) = response.matched_rule {
            println!("  matched rule: {rule}");
        } else if !response.whitelist_enabled {
            println!("  whitelist is disabled");
        }
    } else {
        println!("✗ Denied: {}:{}", response.target, response.port);
        if let Some(reason) = response.reason {
            println!("  reason: {reason}");
        }
    }
    Ok(())
}
