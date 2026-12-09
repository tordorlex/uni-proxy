pub mod client;
pub mod daemon;
pub mod lifecycle;
pub mod plugin;
pub mod status;
pub mod traffic;
pub mod whitelist;

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};

use crate::config::{init_config, Config};
use client::{resolve_socket, AdminClient};

#[derive(Debug, Parser)]
#[command(
    name = "upx",
    version,
    about = "Universal Proxy gateway and management CLI"
)]
pub struct Cli {
    /// Path to config.toml. Defaults to ./config.toml, the per-user config
    /// directory, then /etc/universal-proxy/config.toml.
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

    /// Override the management Unix socket path.
    #[arg(long, global = true)]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a default config.toml.
    Init(InitArgs),
    /// Run the gateway in the foreground.
    Serve,
    /// Start the gateway as a detached background process.
    Start,
    /// Stop the background gateway process.
    Stop,
    /// Restart the background gateway process.
    Restart,
    /// Show gateway status.
    Status,
    /// Reload config.toml.
    Reload,
    /// Print the installed version.
    Version,
    /// Configuration utilities.
    Config(ConfigArgs),
    /// Manage the target whitelist.
    Whitelist(WhitelistArgs),
    /// Query traffic usage.
    Traffic(traffic::TrafficArgs),
    /// Manage compiled-in plugins such as the public status page.
    Plugin(plugin::PluginArgs),
    /// Upgrade to the latest release, or to a specific version.
    Update(lifecycle::UpdateArgs),
    /// Restore the previous release from the local backup.
    Rollback(lifecycle::RollbackArgs),
    /// Stop and remove an installed release.
    Uninstall(lifecycle::UninstallArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Destination path (defaults to --config).
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// Overwrite an existing config file.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Validate the config file.
    Validate,
}

#[derive(Debug, Args)]
pub struct WhitelistArgs {
    #[command(subcommand)]
    pub command: WhitelistCommand,
}

#[derive(Debug, Subcommand)]
pub enum WhitelistCommand {
    /// List whitelist rules.
    List,
    /// Add one whitelist rule.
    Add { target: String },
    /// Remove one whitelist rule.
    Remove { target: String },
    /// Check whether a target would be allowed.
    Check {
        target: String,
        #[arg(long)]
        port: Option<u16>,
    },
}

pub async fn run(cli: Cli) -> Result<()> {
    let Cli {
        config,
        socket,
        command,
    } = cli;
    let config = resolve_config_path(config);
    match command {
        Command::Init(args) => init(&config, args),
        Command::Config(args) => match args.command {
            ConfigCommand::Validate => validate(&config),
        },
        Command::Serve => bail!("`upx serve` must be run by the main entry point"),
        Command::Start => {
            reject_socket(socket.as_deref(), "start")?;
            daemon::start(&config)?;
            Ok(())
        }
        Command::Stop => {
            reject_socket(socket.as_deref(), "stop")?;
            daemon::stop(&config)
        }
        Command::Restart => {
            reject_socket(socket.as_deref(), "restart")?;
            daemon::restart(&config)?;
            Ok(())
        }
        Command::Version => {
            println!("upx {}", crate::VERSION);
            Ok(())
        }
        Command::Status => {
            let client = client(&config, socket.as_deref())?;
            status::show(&client).await
        }
        Command::Reload => {
            let client = client(&config, socket.as_deref())?;
            let response: crate::management::ReloadResponse = client.post_empty("/reload").await?;
            println!(
                "Configuration reloaded: {} whitelist rules ({}).",
                response.whitelist_rules, response.config_path
            );
            Ok(())
        }
        Command::Whitelist(args) => {
            let client = client(&config, socket.as_deref())?;
            match args.command {
                WhitelistCommand::List => whitelist::list(&client).await,
                WhitelistCommand::Add { target } => whitelist::add(&client, target).await,
                WhitelistCommand::Remove { target } => whitelist::remove(&client, target).await,
                WhitelistCommand::Check { target, port } => {
                    whitelist::check(&client, target, port).await
                }
            }
        }
        Command::Traffic(args) => {
            let client = client(&config, socket.as_deref())?;
            traffic::run(&client, args).await
        }
        Command::Plugin(args) => {
            let client = client(&config, socket.as_deref())?;
            plugin::run(&client, args).await
        }
        Command::Update(args) => {
            reject_socket(socket.as_deref(), "update")?;
            lifecycle::update(&config, args)
        }
        Command::Rollback(args) => {
            reject_socket(socket.as_deref(), "rollback")?;
            lifecycle::rollback(&config, args)
        }
        Command::Uninstall(args) => lifecycle::uninstall(&config, args),
    }
}

/// Resolve the config path for an installed binary as well as a checkout.
pub fn resolve_config_path(config: Option<PathBuf>) -> PathBuf {
    if let Some(config) = config {
        return config;
    }
    let local = PathBuf::from("config.toml");
    if local.is_file() {
        return local;
    }
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|base| base.join("universal-proxy/config.toml"));
    if let Some(user) = user {
        if user.is_file() {
            return user;
        }
    }
    let system = PathBuf::from("/etc/universal-proxy/config.toml");
    if system.is_file() {
        return system;
    }
    local
}

/// Commands that manage the gateway process take the socket from the config
/// file, so a `--socket` override would silently point at the wrong gateway.
fn reject_socket(socket: Option<&Path>, command: &str) -> Result<()> {
    if socket.is_some() {
        bail!(
            "`upx {command}` uses the management socket from the config file; \
             drop --socket and pass --config instead"
        );
    }
    Ok(())
}

fn client(config_path: &Path, socket: Option<&Path>) -> Result<AdminClient> {
    Ok(AdminClient::new(resolve_socket(config_path, socket)?))
}

fn init(config_path: &Path, args: InitArgs) -> Result<()> {
    let path = args.path.as_deref().unwrap_or(config_path);
    init_config(path, args.force)?;
    println!("Created {}", path.display());
    println!();
    println!("Next steps:");
    println!("  1. Review security.whitelist.targets and management.socket.");
    println!(
        "  2. Run `upx config validate --config {}`.",
        path.display()
    );
    println!(
        "  3. Start the gateway in the background with `upx start --config {}`,",
        path.display()
    );
    println!(
        "     or in the foreground with `upx serve --config {}`.",
        path.display()
    );
    Ok(())
}

fn validate(config_path: &Path) -> Result<()> {
    let config = Config::load(config_path)?;
    println!("Configuration is valid: {}", config_path.display());
    println!(
        "  whitelist: {} rule(s), {}",
        config.security.whitelist.targets.len(),
        if config.security.whitelist.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  traffic database: {}",
        config.database_path(config_path).display()
    );
    println!(
        "  management socket: {}",
        config.socket_path(config_path).display()
    );
    Ok(())
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 1 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn human_rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes_per_sec;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} B/s")
    } else {
        format!("{value:.2} {}/s", UNITS[unit])
    }
}

pub fn human_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_duration(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {secs}s")
    } else if minutes > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

pub fn print_whitelist(response: &crate::management::WhitelistResponse) {
    if response.enabled {
        println!("● Whitelist enabled");
    } else {
        println!("○ Whitelist disabled (all targets allowed)");
    }
    println!();

    if response.targets.is_empty() {
        println!("No whitelist rules.");
        return;
    }

    let mut table = comfy_table::Table::new();
    table
        .load_preset(comfy_table::presets::UTF8_FULL)
        .set_content_arrangement(comfy_table::ContentArrangement::Dynamic)
        .set_header(vec!["TARGET", "TYPE", "STATUS"]);
    for entry in &response.targets {
        table.add_row(vec![&entry.target, &entry.kind, &entry.status]);
    }
    println!("{table}");
    println!();
    if response.count == 1 {
        println!("1 rule loaded.");
    } else {
        println!("{} rules loaded.", response.count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_counts() {
        assert_eq!(human_count(12846), "12,846");
        assert_eq!(human_count(0), "0");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(format_duration(3661), "1h 1m 1s");
    }
}
