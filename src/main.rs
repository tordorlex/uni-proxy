use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;

use universal_proxy::cli::{self, Cli, Command};
use universal_proxy::config::Config;
use universal_proxy::gateway::server::start;

fn main() -> ExitCode {
    let cli = Cli::parse();

    if matches!(&cli.command, Command::Serve) {
        return match run_serve(cli::resolve_config_path(cli.config)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error:#}");
                ExitCode::FAILURE
            }
        };
    }

    init_cli_logging();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: failed to start async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(cli::run(cli));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_serve(config_path: PathBuf) -> Result<()> {
    if !config_path.exists() {
        bail!(
            "config file {} does not exist; run `upx init --config {}` first",
            config_path.display(),
            config_path.display()
        );
    }
    let config = Config::load(&config_path)?;
    init_logging(&config)?;

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if config.server.workers > 0 {
        builder.worker_threads(config.server.workers);
    }
    let runtime = builder.build().context("failed to start Tokio runtime")?;

    let result = runtime.block_on(async move {
        let gateway = start(config_path, config).await?;
        let addr = gateway.addr;
        let socket = gateway.socket_path.clone();
        tracing::info!(%addr, socket = %socket.display(), "gateway is ready");
        gateway
            .wait_until(async {
                wait_for_signal().await;
                tracing::info!("shutdown signal received");
            })
            .await
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
    result
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn init_logging(config: &Config) -> Result<()> {
    let level = config.logging.level.to_ascii_lowercase();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    match config.logging.format {
        universal_proxy::config::LogFormat::Text => {
            let _ = builder.try_init();
        }
        universal_proxy::config::LogFormat::Json => {
            let _ = builder.json().try_init();
        }
    }
    Ok(())
}

fn init_cli_logging() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::stderr)
        .try_init();
}
