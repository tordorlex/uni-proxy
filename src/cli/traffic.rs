use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Args, ValueEnum};

use crate::cli::client::{encode_query, AdminClient};
use crate::cli::{human_bytes, human_count, human_rate};
use crate::management::LiveResponse;
use crate::traffic::storage::GroupBy;
use crate::traffic::TrafficReport;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
}

#[derive(Debug, Args)]
pub struct TrafficArgs {
    /// Time period: today, month, all, 1h, 24h, 7d, 30d.
    #[arg(long, default_value = "today")]
    pub period: String,

    /// Group rows by target, protocol or none.
    #[arg(long, value_name = "target|protocol|none")]
    pub group_by: Option<String>,

    /// Only show one target domain.
    #[arg(long)]
    pub target: Option<String>,

    /// Output format.
    #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,

    /// Refresh once per second until Ctrl+C.
    #[arg(long)]
    pub watch: bool,
}

pub async fn run(client: &AdminClient, args: TrafficArgs) -> Result<()> {
    if args.watch {
        if args.format == OutputFormat::Json {
            bail!("--watch only supports table output");
        }
        return watch(client).await;
    }

    let group_by = args.group_by.as_deref().unwrap_or("target");
    let report = fetch(client, &args.period, group_by, args.target.as_deref()).await?;
    match args.format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Table => print_report(&report),
    }
    Ok(())
}

async fn fetch(
    client: &AdminClient,
    period: &str,
    group_by: &str,
    target: Option<&str>,
) -> Result<TrafficReport> {
    let mut path = format!(
        "/traffic?period={}&group_by={}",
        encode_query(period),
        encode_query(group_by)
    );
    if let Some(target) = target {
        path.push_str("&target=");
        path.push_str(&encode_query(target));
    }
    client.get(&path).await
}

async fn fetch_total(client: &AdminClient, period: &str) -> Result<u64> {
    let report = fetch(client, period, "none", None).await?;
    Ok(report.totals.total_bytes)
}

fn print_report(report: &TrafficReport) {
    println!("TOTAL TRAFFIC   {}", human_bytes(report.totals.total_bytes));
    println!("REQUESTS        {}", human_count(report.totals.requests));
    println!(
        "UPLOAD          {}",
        human_bytes(report.totals.upload_bytes)
    );
    println!(
        "DOWNLOAD        {}",
        human_bytes(report.totals.download_bytes)
    );
    println!();

    if report.group_by != GroupBy::None {
        if report.rows.is_empty() {
            println!("No traffic recorded for this period.");
        } else {
            let mut table = comfy_table::Table::new();
            table
                .load_preset(comfy_table::presets::UTF8_FULL)
                .set_content_arrangement(comfy_table::ContentArrangement::Dynamic)
                .set_header(vec![
                    if report.group_by == GroupBy::Protocol {
                        "PROTOCOL"
                    } else {
                        "TARGET"
                    },
                    "UP",
                    "DOWN",
                    "REQ",
                ]);
            for row in &report.rows {
                let key = if report.group_by == GroupBy::Protocol {
                    match row.key.as_str() {
                        "http" => "HTTP".to_string(),
                        "sse" => "SSE".to_string(),
                        "websocket" => "WebSocket".to_string(),
                        other => other.to_string(),
                    }
                } else {
                    row.key.clone()
                };
                table.add_row(vec![
                    key,
                    human_bytes(row.upload_bytes),
                    human_bytes(row.download_bytes),
                    human_count(row.requests),
                ]);
            }
            println!("{table}");
        }
        println!();
    }

    println!("Period: {}", report.period);
}

async fn watch(client: &AdminClient) -> Result<()> {
    let mut today = fetch_total(client, "today").await.ok();
    let mut last: Option<(Instant, u64, u64)> = None;
    let mut ticks: u64 = 0;
    let mut stdout = std::io::stdout();

    loop {
        if ticks > 0 && ticks % 5 == 0 {
            if let Ok(total) = fetch_total(client, "today").await {
                today = Some(total);
            }
        }

        let live: LiveResponse = client.get("/traffic/live").await?;
        let now = Instant::now();
        let (up_rate, down_rate) = match last {
            Some((last_at, last_up, last_down)) => {
                let elapsed = now.duration_since(last_at).as_secs_f64();
                if elapsed > 0.0 {
                    (
                        live.snapshot.upload_bytes_total.saturating_sub(last_up) as f64 / elapsed,
                        live.snapshot.download_bytes_total.saturating_sub(last_down) as f64
                            / elapsed,
                    )
                } else {
                    (0.0, 0.0)
                }
            }
            None => (0.0, 0.0),
        };
        last = Some((
            now,
            live.snapshot.upload_bytes_total,
            live.snapshot.download_bytes_total,
        ));

        print!("\x1b[2J\x1b[H");
        println!("● Gateway running          Refresh: 1s");
        println!();
        println!("  {:<20} {}", "↑ Upload", human_rate(up_rate));
        println!("  {:<20} {}", "↓ Download", human_rate(down_rate));
        println!();
        println!(
            "  {:<20} {}",
            "Active connections", live.snapshot.active_connections
        );
        println!("  {:<20} {}", "  HTTP", live.snapshot.active_http);
        println!("  {:<20} {}", "  SSE", live.snapshot.active_sse);
        println!("  {:<20} {}", "  WebSocket", live.snapshot.active_websocket);
        println!();
        println!(
            "  {:<20} {:.1}",
            "Requests/sec", live.snapshot.requests_per_sec
        );
        println!(
            "  {:<20} {}",
            "Today traffic",
            today.map(human_bytes).unwrap_or_else(|| "n/a".to_string())
        );
        println!();
        println!("Press Ctrl+C to exit");
        stdout.flush()?;

        ticks += 1;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = tokio::signal::ctrl_c() => {
                println!();
                break;
            }
        }
    }
    Ok(())
}
