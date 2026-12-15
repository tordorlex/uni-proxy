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

use crate::config::{init_config, Config, InitPaths};
use client::{resolve_socket, AdminClient};

#[derive(Debug, Parser)]
#[command(
    name = "upx",
    version,
    about = "Universal Proxy gateway and management CLI"
)]
pub struct Cli {
    /// Path to config.toml. Defaults to ./config.toml, then the per-user config
    /// (~/.config/universal-proxy/config.toml), then /etc/universal-proxy/config.toml.
    /// `upx init` writes to the path this flag resolves to.
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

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
    /// Destination path; kept as an alias for the global --config.
    #[arg(long, hide = true)]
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
    let Cli { config, command } = cli;
    let config = resolve_config_path(config);
    match command {
        // `upx init` writes to the same path the other commands already
        // discover, so a second config file can never shadow the new one.
        Command::Init(args) => {
            let path = args.path.unwrap_or_else(|| config.clone());
            init(&path, args.force)
        }
        Command::Config(args) => match args.command {
            ConfigCommand::Validate => validate(&config),
        },
        Command::Serve => bail!("`upx serve` must be run by the main entry point"),
        Command::Start => {
            daemon::start(&config)?;
            Ok(())
        }
        Command::Stop => daemon::stop(&config),
        Command::Restart => {
            daemon::restart(&config)?;
            Ok(())
        }
        Command::Version => {
            println!("upx {}", crate::VERSION);
            Ok(())
        }
        Command::Status => {
            let client = client(&config)?;
            status::show(&client).await
        }
        Command::Reload => {
            let client = client(&config)?;
            let response: crate::management::ReloadResponse = client.post_empty("/reload").await?;
            println!(
                "Configuration reloaded: {} whitelist rules ({}).",
                response.whitelist_rules, response.config_path
            );
            Ok(())
        }
        Command::Whitelist(args) => {
            let client = client(&config)?;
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
            let client = client(&config)?;
            traffic::run(&client, args).await
        }
        Command::Plugin(args) => {
            let client = client(&config)?;
            plugin::run(&client, args).await
        }
        Command::Update(args) => lifecycle::update(&config, args),
        Command::Rollback(args) => lifecycle::rollback(&config, args),
        Command::Uninstall(args) => lifecycle::uninstall(&config, args),
    }
}

/// Config file used by `upx init` and as the last resort of config discovery.
pub fn default_config_path() -> PathBuf {
    if lifecycle::is_root() {
        return PathBuf::from("/etc/universal-proxy/config.toml");
    }
    user_config_path().unwrap_or_else(|| PathBuf::from("/etc/universal-proxy/config.toml"))
}

fn user_config_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|base| base.join("universal-proxy/config.toml"))
}

/// Resolve the config file used by a command.
///
/// An explicit `--config` always wins. Otherwise the checkout-local
/// `./config.toml` wins, then the per-user config, then the system-wide one.
/// Commands therefore never need `--config` after `upx init` or `install.sh`.
pub fn resolve_config_path(config: Option<PathBuf>) -> PathBuf {
    if let Some(config) = config {
        return config;
    }
    let local = PathBuf::from("config.toml");
    if local.is_file() {
        return local;
    }
    if let Some(user) = user_config_path() {
        if user.is_file() {
            return user;
        }
    }
    let system = PathBuf::from("/etc/universal-proxy/config.toml");
    if system.is_file() {
        return system;
    }
    default_config_path()
}

fn client(config_path: &Path) -> Result<AdminClient> {
    Ok(AdminClient::new(resolve_socket(config_path)?))
}

fn init(path: &Path, force: bool) -> Result<()> {
    let data_dir = lifecycle::default_data_dir();
    let socket = if lifecycle::is_root() {
        PathBuf::from("/run/universal-proxy/admin.sock")
    } else {
        data_dir.join("admin.sock")
    };
    let paths = InitPaths {
        socket,
        database: data_dir.join("traffic.db"),
    };

    init_config(path, force, &paths)?;
    println!("Created {}", path.display());
    println!("  management socket: {}", paths.socket.display());
    println!("  traffic database:  {}", paths.database.display());
    println!();
    println!("Next: upx start");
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
    println!(
        "  connection pool max idle per host: {} ({})",
        config.effective_max_idle_per_host(),
        if config.connection_pool.max_idle_per_host == crate::config::AUTO_IDLE_PER_HOST {
            "auto"
        } else {
            "fixed"
        }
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
