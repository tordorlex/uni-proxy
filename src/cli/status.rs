use anyhow::Result;

use crate::cli::client::AdminClient;
use crate::cli::{format_duration, human_bytes, human_count};
use crate::management::StatusResponse;

pub async fn show(client: &AdminClient) -> Result<()> {
    let status: StatusResponse = client.get("/status").await?;

    println!("● Gateway running");
    println!();
    println!("  Version           {}", status.version);
    println!("  PID               {}", status.pid);
    println!(
        "  Uptime            {}",
        format_duration(status.uptime_secs)
    );
    println!("  Listen            {}", status.listen);
    println!("  Config            {}", status.config_path);
    println!("  Management socket {}", status.management_socket);
    println!(
        "  TLS listener      {}",
        if status.tls_enabled {
            "enabled"
        } else {
            "disabled (expects a TLS-terminating reverse proxy)"
        }
    );
    println!(
        "  Whitelist         {} rule(s), {}",
        status.whitelist_rules,
        if status.whitelist_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  Traffic storage   {}",
        if status.traffic_persistence {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  Plugins           {} enabled / {} installed",
        status.plugins_enabled, status.plugins_installed
    );
    println!();
    println!(
        "  Active connections {} (HTTP {}, SSE {}, WebSocket {})",
        status.connections.total,
        status.connections.http,
        status.connections.sse,
        status.connections.websocket
    );
    println!(
        "  Requests           {}",
        human_count(status.requests_total)
    );
    println!(
        "  Session traffic    ↑ {}  ↓ {}",
        human_bytes(status.upload_bytes_total),
        human_bytes(status.download_bytes_total)
    );
    println!();
    println!("Management socket: {}", client.socket().display());
    Ok(())
}
