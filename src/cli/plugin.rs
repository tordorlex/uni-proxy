use anyhow::Result;
use clap::{Args, Subcommand};
use comfy_table::Table;
use serde_json::json;

use crate::cli::client::AdminClient;
use crate::cli::traffic::OutputFormat;
use crate::plugins::PluginListResponse;

#[derive(Debug, Args)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommand,
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// List compiled-in plugins and their activation state.
    List {
        /// Output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },
    /// Install a plugin without mounting it.
    Install {
        /// Plugin id, for example `status-page`.
        id: String,
    },
    /// Install (if needed) and mount a plugin's public routes, without a restart.
    Enable {
        /// Plugin id, for example `status-page`.
        id: String,
    },
    /// Unmount a plugin without uninstalling it.
    Disable {
        /// Plugin id, for example `status-page`.
        id: String,
    },
    /// Disable and remove a plugin from the installed set.
    Uninstall {
        /// Plugin id, for example `status-page`.
        id: String,
    },
}

pub async fn run(client: &AdminClient, args: PluginArgs) -> Result<()> {
    match args.command {
        PluginCommand::List { format } => {
            let list: PluginListResponse = client.get("/plugins").await?;
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&list)?);
                }
                OutputFormat::Table => print_list(&list),
            }
        }
        PluginCommand::Install { id } => {
            let list = change(client, "/plugins/install", &id).await?;
            print_action("Installed", &id, &list);
        }
        PluginCommand::Enable { id } => {
            let list = change(client, "/plugins/enable", &id).await?;
            print_action("Enabled", &id, &list);
        }
        PluginCommand::Disable { id } => {
            let list = change(client, "/plugins/disable", &id).await?;
            print_action("Disabled", &id, &list);
        }
        PluginCommand::Uninstall { id } => {
            let list = change(client, "/plugins/uninstall", &id).await?;
            print_action("Uninstalled", &id, &list);
        }
    }
    Ok(())
}

async fn change(client: &AdminClient, path: &str, id: &str) -> Result<PluginListResponse> {
    client.post(path, json!({ "id": id })).await
}

fn print_action(verb: &str, id: &str, list: &PluginListResponse) {
    println!("{verb} plugin {id}.");
    if let Some(plugin) = list.plugins.iter().find(|plugin| plugin.id == id) {
        if plugin.enabled {
            println!("Public URL: {}", plugin.public_url);
        } else if verb == "Installed" {
            println!("Run `upx plugin enable {id}` to mount it.");
        }
    }
    println!();
    print_list(list);
}

fn print_list(list: &PluginListResponse) {
    println!(
        "Plugins: {} installed, {} enabled",
        list.installed, list.enabled
    );
    println!();

    let mut table = Table::new();
    table
        .load_preset(comfy_table::presets::UTF8_FULL)
        .set_content_arrangement(comfy_table::ContentArrangement::Dynamic)
        .set_header(vec!["ID", "NAME", "VERSION", "STATUS", "PUBLIC URL"]);
    for plugin in &list.plugins {
        let status = match plugin.status.as_str() {
            "enabled" => "● enabled",
            "disabled" => "○ disabled",
            _ => "· available",
        };
        table.add_row(vec![
            plugin.id.as_str(),
            plugin.name.as_str(),
            plugin.version.as_str(),
            status,
            plugin.public_url.as_str(),
        ]);
    }
    println!("{table}");
    println!();

    for plugin in &list.plugins {
        println!("  {} — {}", plugin.id, plugin.description);
    }
    println!();
    println!("Enable: upx plugin enable <id>    Disable: upx plugin disable <id>");
    if list.enabled > 0 {
        println!("Public base URL: {}", list.public_base_url);
    }
}
