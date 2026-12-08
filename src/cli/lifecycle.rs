//! Install, upgrade, rollback, uninstall and systemd helpers.
//!
//! Releases are plain archives on GitHub Releases. The updater deliberately
//! avoids the GitHub API: `releases/latest/download/...` redirects to the
//! current tag, so no token or API quota is involved.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::management::StatusResponse;

const SERVICE_NAME: &str = "universal-proxy";
const SYSTEM_UNIT_PATH: &str = "/etc/systemd/system/universal-proxy.service";
const DEFAULT_RELEASES_URL: &str = "https://github.com/tordorlex/uni-proxy/releases";
const DEFAULT_SYSTEM_INSTALL_DIR: &str = "/usr/local/bin";
const DEFAULT_SYSTEM_DATA_DIR: &str = "/var/lib/universal-proxy";
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TEXT_BYTES: u64 = 1024 * 1024;
const BACKUPS_TO_KEEP: usize = 3;

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Install a specific release tag instead of the latest one.
    #[arg(long, value_name = "TAG")]
    pub version: Option<String>,

    /// Only report whether a newer release exists.
    #[arg(long)]
    pub check: bool,

    /// Reinstall even when the target version is already running.
    #[arg(long)]
    pub force: bool,

    /// Override the release base URL, e.g. an internal mirror.
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// Override the binary directory (defaults to the running executable's).
    #[arg(long, value_name = "DIR", hide = true)]
    pub install_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RollbackArgs {
    /// List available backups without changing anything.
    #[arg(long)]
    pub list: bool,

    /// Do not ask for confirmation.
    #[arg(long)]
    pub yes: bool,

    /// Override the binary directory (defaults to the running executable's).
    #[arg(long, value_name = "DIR", hide = true)]
    pub install_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Also delete the configuration directory and persistent data.
    #[arg(long)]
    pub purge: bool,

    /// Do not ask for confirmation.
    #[arg(long)]
    pub yes: bool,

    /// Override the binary directory.
    #[arg(long, value_name = "DIR")]
    pub install_dir: Option<PathBuf>,

    /// Override the configuration directory.
    #[arg(long, value_name = "DIR")]
    pub config_dir: Option<PathBuf>,

    /// Override the data directory.
    #[arg(long, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// Start the systemd service.
    Start,
    /// Stop the systemd service.
    Stop,
    /// Restart the systemd service.
    Restart,
    /// Show `systemctl status` output.
    Status,
    /// Show service logs from journald.
    Logs {
        /// Number of journal lines to show.
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
        /// Follow new log lines.
        #[arg(short, long)]
        follow: bool,
    },
}

#[derive(Debug, Clone)]
struct Platform {
    os: &'static str,
    arch: &'static str,
}

#[derive(Debug, Clone)]
struct InstallInfo {
    install_dir: PathBuf,
    config_dir: PathBuf,
    data_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct InstallInfoFile {
    install_dir: Option<PathBuf>,
    config_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupMeta {
    version: String,
    installed_at: i64,
    source: String,
}

#[derive(Debug, Clone)]
struct Backup {
    dir: PathBuf,
    binary: PathBuf,
    meta: BackupMeta,
}

pub fn update(config_path: &Path, socket: Option<&Path>, args: UpdateArgs) -> Result<()> {
    let info = load_install_info(config_path)?;
    let platform = current_platform()?;
    let asset = asset_name(&platform);
    let install_dir = resolve_install_dir(args.install_dir.as_deref(), &info)?;
    ensure_install_dir(&install_dir)?;

    let current_exe = env::current_exe().context("failed to locate the running executable")?;
    if !args.check && args.install_dir.is_none() && looks_like_cargo_build(&current_exe) {
        bail!(
            "refusing to replace a development build at {}; pass --install-dir explicitly",
            current_exe.display()
        );
    }

    let base_url = args.base_url.clone().unwrap_or_else(default_releases_url);
    let requested = args.version.as_deref().map(normalize_tag).transpose()?;

    let checksums_url = release_asset_url(&base_url, requested.as_deref(), "checksums.txt");
    println!("Fetching {checksums_url}");
    let (checksums, final_url) = http_get_text(&checksums_url)?;
    let latest_tag = tag_from_final_url(&final_url).or_else(|| requested.clone());
    let expected = checksum_for(&checksums, &asset)?;

    if args.check {
        let current = crate::VERSION;
        match latest_tag.as_deref() {
            Some(tag) => {
                let available = tag.trim_start_matches('v');
                println!("Current version: v{current}");
                println!("Target version:  {tag}");
                if available == current {
                    println!("Already up to date.");
                } else {
                    println!("A different release is available; run `upx update`.");
                }
            }
            None => {
                println!("Current version: v{current}");
                println!("The latest tag could not be derived from the download URL.");
            }
        }
        return Ok(());
    }

    let asset_tag = requested.or(latest_tag);
    let asset_url = release_asset_url(&base_url, asset_tag.as_deref(), &asset);

    let temp = tempfile::Builder::new()
        .prefix(".upx-update-")
        .tempdir_in(&install_dir)
        .context("failed to create a staging directory next to the installed binary")?;
    let archive_path = temp.path().join(&asset);
    println!("Downloading {asset_url}");
    download_to(&asset_url, &archive_path)?;
    verify_sha256(&archive_path, &expected, &asset)?;
    println!("SHA256 verified: {expected}");

    let new_binary = temp.path().join("upx");
    extract_binary(&archive_path, &new_binary)?;
    let new_version = binary_version(&new_binary)?;
    if let Some(tag) = &asset_tag {
        let expected_version = tag.trim_start_matches('v');
        if expected_version != new_version {
            bail!("downloaded binary reports version {new_version}, but release tag is {tag}");
        }
    }

    let destination = install_dir.join(binary_file_name());
    if !destination.is_file() {
        bail!(
            "upx is not installed at {}; run install.sh instead",
            destination.display()
        );
    }
    let installed_version =
        binary_version(&destination).unwrap_or_else(|_| crate::VERSION.to_string());

    if new_version == installed_version && !args.force {
        println!("upx v{installed_version} is already installed (use --force to reinstall).");
        return Ok(());
    }

    let backup = backup_binary(&destination, &info.data_dir, &installed_version)?;
    println!(
        "Backed up v{} to {}",
        backup.meta.version,
        backup.binary.display()
    );

    let was_active = service_is_active();
    if was_active {
        println!("Stopping {SERVICE_NAME}.service");
        run_checked(systemctl_command(&["stop", SERVICE_NAME]), "systemctl stop")?;
    }

    if let Err(error) = atomic_install(&new_binary, &destination) {
        if was_active {
            let _ = run_checked(
                systemctl_command(&["start", SERVICE_NAME]),
                "systemctl start",
            );
        }
        return Err(error);
    }
    println!("Installed upx v{new_version} to {}", destination.display());

    if was_active {
        if let Err(error) = start_and_verify(config_path, socket, &new_version) {
            eprintln!("error: {error:#}");
            eprintln!("Restoring the previous release ...");
            let restore = atomic_install(&backup.binary, &destination);
            let restart = run_checked(
                systemctl_command(&["start", SERVICE_NAME]),
                "systemctl start",
            );
            match (restore, restart) {
                (Ok(()), Ok(())) => bail!(
                    "v{new_version} failed its health check; restored v{} and restarted the service",
                    backup.meta.version
                ),
                (restore, restart) => bail!(
                    "v{new_version} failed its health check; automatic rollback also failed \
                     (restore: {:?}, restart: {:?})",
                    restore.err().map(|error| error.to_string()),
                    restart.err().map(|error| error.to_string())
                ),
            }
        }
        println!("Service is running upx v{new_version}.");
    } else if service_unit_installed() {
        println!(
            "{SERVICE_NAME}.service is installed but was not running; start it with \
             `systemctl start {SERVICE_NAME}`."
        );
    } else {
        println!("Restart any running gateway process to use the new binary.");
    }

    prune_backups(&info.data_dir, BACKUPS_TO_KEEP);
    Ok(())
}

pub fn rollback(config_path: &Path, socket: Option<&Path>, args: RollbackArgs) -> Result<()> {
    let info = load_install_info(config_path)?;
    let install_dir = resolve_install_dir(args.install_dir.as_deref(), &info)?;
    let destination = install_dir.join(binary_file_name());
    if !destination.is_file() {
        bail!("upx is not installed at {}", destination.display());
    }

    let backups = list_backups(&info.data_dir)?;
    if args.list {
        if backups.is_empty() {
            println!("No backups in {}.", info.data_dir.join("backups").display());
            return Ok(());
        }
        println!("{:<16} {:<20} DIRECTORY", "VERSION", "INSTALLED AT");
        for backup in &backups {
            println!(
                "{:<16} {:<20} {}",
                backup.meta.version,
                format_timestamp(backup.meta.installed_at),
                backup.dir.display()
            );
        }
        return Ok(());
    }
    let mut selected = None;
    for backup in &backups {
        match binary_version(&backup.binary) {
            Ok(version) if version != crate::VERSION => {
                selected = Some((backup, version));
                break;
            }
            Ok(_) => {}
            Err(error) => eprintln!(
                "warning: skipping unreadable backup {}: {error:#}",
                backup.binary.display()
            ),
        }
    }
    let Some((backup, backup_version)) = selected else {
        bail!(
            "no previous version is available in {}",
            info.data_dir.join("backups").display()
        );
    };

    if !args.yes {
        confirm(&format!(
            "Roll back upx from v{} to v{backup_version}? [y/N] ",
            crate::VERSION
        ))?;
    }

    let safety_copy = install_dir.join(format!(".upx.rollback.{}", std::process::id()));
    copy_executable(&destination, &safety_copy)?;

    let was_active = service_is_active();
    if was_active {
        println!("Stopping {SERVICE_NAME}.service");
        if let Err(error) =
            run_checked(systemctl_command(&["stop", SERVICE_NAME]), "systemctl stop")
        {
            let _ = fs::remove_file(&safety_copy);
            return Err(error);
        }
    }

    if let Err(error) = atomic_install(&backup.binary, &destination) {
        if was_active {
            let _ = run_checked(
                systemctl_command(&["start", SERVICE_NAME]),
                "systemctl start",
            );
        }
        let _ = fs::remove_file(&safety_copy);
        return Err(error);
    }

    if was_active {
        if let Err(error) = start_and_verify(config_path, socket, &backup_version) {
            eprintln!("error: {error:#}");
            eprintln!("Restoring v{} ...", crate::VERSION);
            let restore = atomic_install(&safety_copy, &destination);
            let restart = run_checked(
                systemctl_command(&["start", SERVICE_NAME]),
                "systemctl start",
            );
            match (restore, restart) {
                (Ok(()), Ok(())) => bail!(
                    "rollback to v{backup_version} failed its health check; restored v{}",
                    crate::VERSION
                ),
                (restore, restart) => bail!(
                    "rollback to v{backup_version} failed; restoring v{} also failed \
                     (restore: {:?}, restart: {:?})",
                    crate::VERSION,
                    restore.err().map(|error| error.to_string()),
                    restart.err().map(|error| error.to_string())
                ),
            }
        }
    }

    let _ = fs::remove_file(&safety_copy);
    if let Err(error) = fs::remove_dir_all(&backup.dir) {
        eprintln!(
            "warning: failed to remove consumed backup {}: {error}",
            backup.dir.display()
        );
    }
    prune_backups(&info.data_dir, BACKUPS_TO_KEEP);

    println!("Rolled back to upx v{backup_version}.");
    if was_active {
        println!("Service is running upx v{backup_version}.");
    } else {
        println!("Restart any running gateway process to use the restored binary.");
    }
    Ok(())
}

pub fn uninstall(config_path: &Path, args: UninstallArgs) -> Result<()> {
    let info = load_install_info(config_path)?;
    let install_dir = resolve_install_dir(args.install_dir.as_deref(), &info)?;
    let config_dir = args.config_dir.clone().unwrap_or(info.config_dir);
    let data_dir = args.data_dir.clone().unwrap_or(info.data_dir);

    if args.purge {
        assert_purgeable(&config_dir)?;
        assert_purgeable(&data_dir)?;
    }

    if !args.yes {
        let action = if args.purge {
            "Uninstall upx and delete its configuration and data"
        } else {
            "Uninstall upx (configuration and data are kept)"
        };
        confirm(&format!("{action}? [y/N] "))?;
    }

    if service_unit_installed() {
        if systemd_available() {
            println!("Stopping and disabling {SERVICE_NAME}.service");
            run_checked(
                systemctl_command(&["disable", "--now", SERVICE_NAME]),
                "systemctl disable --now",
            )?;
        } else {
            eprintln!(
                "warning: {SYSTEM_UNIT_PATH} exists but systemd is not running; \
                 the service was not stopped"
            );
        }
        if let Err(error) = fs::remove_file(SYSTEM_UNIT_PATH) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error).with_context(|| format!("failed to remove {SYSTEM_UNIT_PATH}"));
            }
        }
        if systemd_available() {
            let _ = run_checked(
                systemctl_command(&["daemon-reload"]),
                "systemctl daemon-reload",
            );
        }
        println!("Removed {SYSTEM_UNIT_PATH}");
    }

    let binary = install_dir.join(binary_file_name());
    match fs::remove_file(&binary) {
        Ok(()) => println!("Removed {}", binary.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to remove {}; stop the running process and delete it manually",
                    binary.display()
                )
            })
        }
    }
    remove_leftovers(&install_dir);

    let metadata = config_dir.join("install.toml");
    let _ = fs::remove_file(&metadata);

    if args.purge {
        for path in [&config_dir, &data_dir] {
            match fs::remove_dir_all(path) {
                Ok(()) => println!("Removed {}", path.display()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to remove {}", path.display()))
                }
            }
        }
        let runtime_dir = Path::new("/run").join(SERVICE_NAME);
        if runtime_dir.exists() {
            let _ = fs::remove_dir_all(&runtime_dir);
        }
        if system_user_exists() {
            println!(
                "The `{SERVICE_NAME}` system user was left in place; remove it with \
                 `userdel {SERVICE_NAME}` if it is no longer needed."
            );
        }
    } else {
        println!("Configuration kept at {}", config_dir.display());
        println!("Data kept at {}", data_dir.display());
    }

    println!("upx uninstalled.");
    Ok(())
}

pub fn service(args: ServiceArgs) -> Result<()> {
    if !systemd_available() {
        bail!(
            "systemd is not available on this host; the gateway can still be run manually \
             with `upx serve --config <path>`"
        );
    }
    match args.command {
        ServiceCommand::Start => {
            run_checked(
                systemctl_command(&["start", SERVICE_NAME]),
                "systemctl start",
            )?;
            println!("Started {SERVICE_NAME}.service.");
        }
        ServiceCommand::Stop => {
            run_checked(systemctl_command(&["stop", SERVICE_NAME]), "systemctl stop")?;
            println!("Stopped {SERVICE_NAME}.service.");
        }
        ServiceCommand::Restart => {
            run_checked(
                systemctl_command(&["restart", SERVICE_NAME]),
                "systemctl restart",
            )?;
            println!("Restarted {SERVICE_NAME}.service.");
        }
        ServiceCommand::Status => {
            let status = Command::new("systemctl")
                .args(["--no-pager", "--full", "status", SERVICE_NAME])
                .status()
                .context("failed to execute systemctl")?;
            if !status.success() && status.code() != Some(3) {
                bail!("systemctl status exited with {status}");
            }
        }
        ServiceCommand::Logs { lines, follow } => {
            let mut command = Command::new("journalctl");
            command
                .args(["--no-pager", "-u", SERVICE_NAME, "-n"])
                .arg(lines.to_string());
            if follow {
                command.arg("-f");
            }
            let status = command.status().context("failed to execute journalctl")?;
            if !status.success() {
                bail!("journalctl exited with {status}");
            }
        }
    }
    Ok(())
}

fn start_and_verify(config_path: &Path, socket: Option<&Path>, expected: &str) -> Result<()> {
    run_checked(
        systemctl_command(&["start", SERVICE_NAME]),
        "systemctl start",
    )?;
    let Some(socket) = health_socket(config_path, socket) else {
        eprintln!(
            "warning: cannot read {}; skipping the gateway health check",
            config_path.display()
        );
        return Ok(());
    };
    wait_for_version(&socket, expected)
}

fn health_socket(config_path: &Path, socket: Option<&Path>) -> Option<PathBuf> {
    if let Some(socket) = socket {
        return Some(socket.to_path_buf());
    }
    Config::load(config_path)
        .ok()
        .map(|config| config.socket_path(config_path))
}

fn wait_for_version(socket: &Path, expected: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_error = None;
    while Instant::now() < deadline {
        match fetch_status(socket) {
            Ok(status) if status.version == expected => return Ok(()),
            Ok(status) => {
                last_error = Some(format!(
                    "gateway reports v{}, expected v{expected}",
                    status.version
                ));
            }
            Err(error) => last_error = Some(format!("{error:#}")),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    bail!(
        "gateway did not become healthy within 30s (socket {}): {}",
        socket.display(),
        last_error.unwrap_or_else(|| "no response".to_string())
    )
}

#[cfg(unix)]
fn fetch_status(socket: &Path) -> Result<StatusResponse> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("cannot connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream
        .write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .context("failed to send management request")?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .context("failed to read management response")?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .context("malformed management response")?;
    let status_line = headers.lines().next().unwrap_or_default();
    if !status_line.contains(" 200 ") {
        bail!("management API returned {status_line}");
    }
    serde_json::from_str(body.trim()).context("invalid management status JSON")
}

#[cfg(not(unix))]
fn fetch_status(_socket: &Path) -> Result<StatusResponse> {
    bail!("gateway health checks require Unix domain sockets")
}

fn current_platform() -> Result<Platform> {
    let os = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        bail!(
            "self-update is not supported on {}; install release archives manually",
            env::consts::OS
        );
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => bail!("self-update is not supported on architecture {other}"),
    };
    Ok(Platform { os, arch })
}

fn asset_name(platform: &Platform) -> String {
    format!("upx-{}-{}.tar.gz", platform.os, platform.arch)
}

fn binary_file_name() -> &'static str {
    "upx"
}

fn default_releases_url() -> String {
    env::var("UPX_RELEASES_URL").unwrap_or_else(|_| DEFAULT_RELEASES_URL.to_string())
}

fn normalize_tag(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("version must not be empty");
    }
    let tag = if value.starts_with('v') {
        value.to_string()
    } else {
        format!("v{value}")
    };
    let rest = &tag[1..];
    if !rest.starts_with(|ch: char| ch.is_ascii_digit()) {
        bail!("invalid version tag {value:?}; expected a SemVer such as v1.2.3");
    }
    if !rest
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
    {
        bail!("invalid version tag {value:?}; only [A-Za-z0-9.+-] are allowed");
    }
    Ok(tag)
}

fn tag_from_final_url(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    if path.contains("/latest/download/") {
        return None;
    }
    let segments: Vec<&str> = path.split('/').collect();
    let index = segments.iter().position(|segment| *segment == "download")?;
    let tag = segments.get(index + 1)?;
    if tag.is_empty() {
        None
    } else {
        Some((*tag).to_string())
    }
}

fn release_asset_url(base_url: &str, tag: Option<&str>, asset: &str) -> String {
    let base = base_url.trim_end_matches('/');
    match tag {
        Some(tag) => format!("{base}/download/{tag}/{asset}"),
        None => format!("{base}/latest/download/{asset}"),
    }
}

fn checksum_for(checksums: &str, asset: &str) -> Result<String> {
    for line in checksums.lines() {
        let mut fields = line.split_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if name.trim_start_matches('*') != asset {
            continue;
        }
        if hash.len() != 64 || !hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            bail!("invalid SHA256 entry for {asset}");
        }
        return Ok(hash.to_ascii_lowercase());
    }
    bail!("checksums.txt does not contain an entry for {asset}")
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(concat!("upx/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120))
        .redirects(10)
        .build()
}

fn http_get_text(url: &str) -> Result<(String, String)> {
    let response = http_agent()
        .get(url)
        .call()
        .map_err(|error| http_error(url, error))?;
    let final_url = response.get_url().to_string();
    let mut reader = response.into_reader().take(MAX_TEXT_BYTES + 1);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {url}"))?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        bail!("response from {url} is unexpectedly large");
    }
    let text = String::from_utf8(bytes).with_context(|| format!("{url} is not valid UTF-8"))?;
    Ok((text, final_url))
}

fn download_to(url: &str, destination: &Path) -> Result<()> {
    let response = http_agent()
        .get(url)
        .call()
        .map_err(|error| http_error(url, error))?;
    if let Some(length) = response.header("Content-Length") {
        if let Ok(length) = length.parse::<u64>() {
            if length > MAX_ARCHIVE_BYTES {
                bail!("refusing to download {url}: {length} bytes exceeds the size limit");
            }
        }
    }
    let mut reader = response.into_reader().take(MAX_ARCHIVE_BYTES + 1);
    let mut file = File::create(destination)
        .with_context(|| format!("failed to create {}", destination.display()))?;
    let written =
        io::copy(&mut reader, &mut file).with_context(|| format!("failed to download {url}"))?;
    file.sync_all()
        .with_context(|| format!("failed to flush {}", destination.display()))?;
    if written > MAX_ARCHIVE_BYTES {
        let _ = fs::remove_file(destination);
        bail!("download from {url} exceeded the size limit");
    }
    Ok(())
}

fn http_error(url: &str, error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::Status(404, _) => {
            anyhow::anyhow!("release asset not found: {url} (check that the version tag exists)")
        }
        ureq::Error::Status(status, _) => {
            anyhow::anyhow!("HTTP {status} while fetching {url}")
        }
        ureq::Error::Transport(transport) => {
            anyhow::anyhow!("network error while fetching {url}: {transport}")
        }
    }
}

fn verify_sha256(path: &Path, expected: &str, asset: &str) -> Result<()> {
    let actual = sha256_file(path)?;
    if actual != expected {
        bail!("SHA256 mismatch for {asset}: expected {expected}, got {actual}");
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn extract_binary(archive_path: &Path, destination: &Path) -> Result<()> {
    let file = File::open(archive_path)
        .with_context(|| format!("failed to open {}", archive_path.display()))?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut found = false;
    for entry in archive
        .entries()
        .with_context(|| format!("failed to read {}", archive_path.display()))?
    {
        let mut entry = entry.context("failed to read archive entry")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .context("invalid archive entry path")?
            .into_owned();
        if !is_release_binary_path(&path) {
            continue;
        }
        if found {
            bail!("archive contains more than one upx binary");
        }
        if entry.size() > MAX_BINARY_BYTES {
            bail!("binary in archive exceeds the size limit");
        }
        let mut output = File::create(destination)
            .with_context(|| format!("failed to create {}", destination.display()))?;
        let written = io::copy(&mut (&mut entry).take(MAX_BINARY_BYTES + 1), &mut output)
            .context("failed to extract upx binary")?;
        output
            .sync_all()
            .context("failed to flush the extracted binary")?;
        if written > MAX_BINARY_BYTES {
            let _ = fs::remove_file(destination);
            bail!("binary in archive exceeds the size limit");
        }
        set_executable(destination)?;
        found = true;
    }
    if !found {
        bail!(
            "archive {} does not contain upx/upx",
            archive_path.display()
        );
    }
    Ok(())
}

fn is_release_binary_path(path: &Path) -> bool {
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return false;
    }
    let mut normal = path.components().filter_map(|component| match component {
        Component::Normal(value) => Some(value),
        _ => None,
    });
    match (normal.next(), normal.next(), normal.next()) {
        (Some(directory), Some(file), None) => {
            directory == OsStr::new("upx") && file == OsStr::new("upx")
        }
        _ => false,
    }
}

fn binary_version(path: &Path) -> Result<String> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .with_context(|| format!("failed to execute {}", path.display()))?;
    if !output.status.success() {
        bail!(
            "{} --version exited with {}: {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or_default();
    let mut fields = line.split_whitespace();
    if fields.next() != Some("upx") {
        bail!(
            "{} printed an unexpected version line: {line:?}",
            path.display()
        );
    }
    let Some(version) = fields.next() else {
        bail!("{} did not print a version", path.display());
    };
    Ok(version.to_string())
}

fn atomic_install(source: &Path, destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .with_context(|| format!("{} has no parent directory", destination.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let file_name = destination
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("upx");
    let temporary = parent.join(format!(".{file_name}.new.{}", std::process::id()));
    let result = (|| -> Result<()> {
        fs::copy(source, &temporary).with_context(|| {
            format!(
                "failed to copy {} to {}",
                source.display(),
                temporary.display()
            )
        })?;
        set_executable(&temporary)?;
        File::open(&temporary)
            .context("failed to reopen the staged binary")?
            .sync_all()
            .context("failed to flush the staged binary")?;
        fs::rename(&temporary, destination).with_context(|| {
            format!(
                "failed to replace {} (is the install directory writable?)",
                destination.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn copy_executable(source: &Path, destination: &Path) -> Result<()> {
    fs::copy(source, destination).with_context(|| {
        format!(
            "failed to copy {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    set_executable(destination)
}

fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn backup_binary(current_exe: &Path, data_dir: &Path, version: &str) -> Result<Backup> {
    let timestamp = unix_timestamp();
    let version = sanitize_component(version);
    let backups_root = data_dir.join("backups");
    fs::create_dir_all(&backups_root)
        .with_context(|| format!("failed to create {}", backups_root.display()))?;
    let mut dir = backups_root.join(format!("{version}-{timestamp}"));
    let mut suffix = 0u32;
    while dir.exists() {
        suffix += 1;
        dir = backups_root.join(format!("{version}-{timestamp}-{suffix}"));
    }
    fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let binary = dir.join(binary_file_name());
    let result = (|| -> Result<()> {
        copy_executable(current_exe, &binary)?;
        let meta = BackupMeta {
            version: version.to_string(),
            installed_at: timestamp,
            source: current_exe.display().to_string(),
        };
        fs::write(dir.join("meta.toml"), toml::to_string_pretty(&meta)?)
            .context("failed to write backup metadata")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result?;
    Ok(Backup {
        dir,
        binary,
        meta: BackupMeta {
            version: version.to_string(),
            installed_at: timestamp,
            source: current_exe.display().to_string(),
        },
    })
}

fn list_backups(data_dir: &Path) -> Result<Vec<Backup>> {
    let backups_root = data_dir.join("backups");
    if !backups_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut backups = Vec::new();
    for entry in fs::read_dir(&backups_root)
        .with_context(|| format!("failed to read {}", backups_root.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let binary = dir.join(binary_file_name());
        if !binary.is_file() {
            continue;
        }
        let meta = fs::read_to_string(dir.join("meta.toml"))
            .ok()
            .and_then(|text| toml::from_str::<BackupMeta>(&text).ok())
            .unwrap_or_else(|| BackupMeta {
                version: "unknown".to_string(),
                installed_at: 0,
                source: String::new(),
            });
        backups.push(Backup { dir, binary, meta });
    }
    backups.sort_by(|left, right| {
        right
            .meta
            .installed_at
            .cmp(&left.meta.installed_at)
            .then_with(|| right.dir.cmp(&left.dir))
    });
    Ok(backups)
}

fn prune_backups(data_dir: &Path, keep: usize) {
    match list_backups(data_dir) {
        Ok(backups) => {
            for backup in backups.into_iter().skip(keep) {
                if let Err(error) = fs::remove_dir_all(&backup.dir) {
                    eprintln!(
                        "warning: failed to remove old backup {}: {error}",
                        backup.dir.display()
                    );
                }
            }
        }
        Err(error) => eprintln!("warning: failed to list old backups: {error:#}"),
    }
}

fn load_install_info(config_path: &Path) -> Result<InstallInfo> {
    let config_dir = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut info = InstallInfo {
        install_dir: default_install_dir(),
        config_dir: config_dir.clone(),
        data_dir: default_data_dir(),
    };
    if let Ok(current_exe) = env::current_exe() {
        if let Some(parent) = current_exe.parent() {
            info.install_dir = parent.to_path_buf();
        }
    }

    let metadata_path = config_dir.join("install.toml");
    if metadata_path.is_file() {
        match fs::read_to_string(&metadata_path)
            .context("failed to read install metadata")
            .and_then(|text| {
                toml::from_str::<InstallInfoFile>(&text).context("failed to parse install metadata")
            }) {
            Ok(metadata) => {
                if let Some(install_dir) = metadata.install_dir {
                    info.install_dir = install_dir;
                }
                if let Some(config_dir) = metadata.config_dir {
                    info.config_dir = config_dir;
                }
                if let Some(data_dir) = metadata.data_dir {
                    info.data_dir = data_dir;
                }
            }
            Err(error) => eprintln!(
                "warning: ignoring invalid {}: {error:#}",
                metadata_path.display()
            ),
        }
    }
    Ok(info)
}

fn resolve_install_dir(override_dir: Option<&Path>, info: &InstallInfo) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if let Ok(current_exe) = env::current_exe() {
        if let Some(parent) = current_exe.parent() {
            return Ok(parent.to_path_buf());
        }
    }
    if !info.install_dir.as_os_str().is_empty() {
        return Ok(info.install_dir.clone());
    }
    bail!("cannot determine the installation directory; pass --install-dir")
}

fn ensure_install_dir(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        bail!(
            "install directory {} does not exist; run install.sh first",
            dir.display()
        );
    }
    let probe = dir.join(format!(".upx-write-test.{}", std::process::id()));
    match File::create(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
        }
        Err(error) => bail!(
            "install directory {} is not writable ({error}); run with sudo or pass --install-dir",
            dir.display()
        ),
    }
    Ok(())
}

fn default_install_dir() -> PathBuf {
    if is_root() {
        PathBuf::from(DEFAULT_SYSTEM_INSTALL_DIR)
    } else {
        home_dir()
            .map(|home| home.join(".local/bin"))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SYSTEM_INSTALL_DIR))
    }
}

fn default_data_dir() -> PathBuf {
    if is_root() {
        PathBuf::from(DEFAULT_SYSTEM_DATA_DIR)
    } else {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".local/share")))
            .map(|base| base.join(SERVICE_NAME))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SYSTEM_DATA_DIR))
    }
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim() == "0")
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn service_unit_installed() -> bool {
    Path::new(SYSTEM_UNIT_PATH).is_file()
}

#[cfg(unix)]
fn system_user_exists() -> bool {
    Command::new("id")
        .args(["-u", SERVICE_NAME])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn system_user_exists() -> bool {
    false
}

fn systemd_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/run/systemd/system").is_dir()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn service_is_active() -> bool {
    if !systemd_available() {
        return false;
    }
    Command::new("systemctl")
        .args(["is-active", "--quiet", SERVICE_NAME])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn systemctl_command(args: &[&str]) -> Command {
    let mut command = Command::new("systemctl");
    command.args(args);
    command
}

fn run_checked(mut command: Command, description: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("failed to execute {description}"))?;
    if !status.success() {
        bail!("{description} exited with {status}");
    }
    Ok(())
}

fn remove_leftovers(install_dir: &Path) {
    let Ok(entries) = fs::read_dir(install_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".upx.rollback.") || name.starts_with(".upx.new.") {
            let _ = fs::remove_file(entry.path());
        } else if name.starts_with(".upx-update-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn assert_purgeable(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("refusing to delete relative path {}", path.display());
    }
    let normalized = path.components().collect::<Vec<_>>();
    if normalized.len() < 3 {
        bail!("refusing to delete {}", path.display());
    }
    let text = path.to_string_lossy();
    let home_prefix = home_dir().map(|home| home.to_string_lossy().into_owned());
    let allowed = text.starts_with("/etc/")
        || text.starts_with("/var/")
        || text.starts_with("/usr/local/")
        || text.starts_with("/opt/")
        || text.starts_with("/srv/")
        || text.starts_with("/tmp/")
        || home_prefix
            .as_deref()
            .is_some_and(|home| text.starts_with(home));
    if !allowed {
        bail!(
            "refusing to delete {}; remove it manually if this is intentional",
            path.display()
        );
    }
    Ok(())
}

fn confirm(prompt: &str) -> Result<()> {
    if !io::stdin().is_terminal() {
        bail!("confirmation required but stdin is not a terminal; pass --yes");
    }
    print!("{prompt}");
    io::stdout().flush().context("failed to flush stdout")?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("failed to read confirmation")?;
    let answer = answer.trim().to_ascii_lowercase();
    if answer != "y" && answer != "yes" {
        bail!("aborted");
    }
    Ok(())
}

fn looks_like_cargo_build(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains("/target/debug/")
        || text.contains("/target/release/")
        || text.contains("\\target\\debug\\")
        || text.contains("\\target\\release\\")
}

fn sanitize_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn format_timestamp(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|datetime| datetime.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_normalized() {
        assert_eq!(normalize_tag("1.2.3").unwrap(), "v1.2.3");
        assert_eq!(normalize_tag("v1.2.3").unwrap(), "v1.2.3");
        assert_eq!(normalize_tag("v2.0.0-beta.1").unwrap(), "v2.0.0-beta.1");
        assert!(normalize_tag("").is_err());
        assert!(normalize_tag("v").is_err());
        assert!(normalize_tag("v1.2.3/../../etc").is_err());
        assert!(normalize_tag("../v1.2.3").is_err());
    }

    #[test]
    fn tag_is_read_from_redirect_url() {
        assert_eq!(
            tag_from_final_url("https://github.com/o/r/releases/download/v1.4.0/checksums.txt"),
            Some("v1.4.0".to_string())
        );
        assert_eq!(
            tag_from_final_url("https://example.test/releases/latest/download/checksums.txt"),
            None
        );
        assert_eq!(tag_from_final_url("not a url"), None);
    }

    #[test]
    fn release_urls_are_stable() {
        assert_eq!(
            release_asset_url("https://example.test/releases/", None, "checksums.txt"),
            "https://example.test/releases/latest/download/checksums.txt"
        );
        assert_eq!(
            release_asset_url("https://example.test/releases", Some("v1.0.0"), "a.tar.gz"),
            "https://example.test/releases/download/v1.0.0/a.tar.gz"
        );
    }

    #[test]
    fn checksums_are_parsed() {
        let checksums = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  upx-linux-amd64.tar.gz
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  other.tar.gz
";
        assert_eq!(
            checksum_for(checksums, "upx-linux-amd64.tar.gz").unwrap(),
            "a".repeat(64)
        );
        assert!(checksum_for(checksums, "missing.tar.gz").is_err());
        assert!(checksum_for(
            "not-a-hash  upx-linux-amd64.tar.gz",
            "upx-linux-amd64.tar.gz"
        )
        .is_err());
    }

    #[test]
    fn asset_names_match_the_release_layout() {
        let linux = Platform {
            os: "linux",
            arch: "amd64",
        };
        assert_eq!(asset_name(&linux), "upx-linux-amd64.tar.gz");
        let darwin = Platform {
            os: "darwin",
            arch: "arm64",
        };
        assert_eq!(asset_name(&darwin), "upx-darwin-arm64.tar.gz");
    }

    #[test]
    fn binary_paths_are_restricted() {
        assert!(is_release_binary_path(Path::new("upx/upx")));
        assert!(is_release_binary_path(Path::new("./upx/upx")));
        assert!(!is_release_binary_path(Path::new("upx")));
        assert!(!is_release_binary_path(Path::new("other/upx")));
        assert!(!is_release_binary_path(Path::new("upx/other")));
        assert!(!is_release_binary_path(Path::new("../upx/upx")));
    }

    #[test]
    fn purge_targets_must_be_specific() {
        assert!(assert_purgeable(Path::new("/")).is_err());
        assert!(assert_purgeable(Path::new("etc/universal-proxy")).is_err());
        let root_owned = Path::new("/etc/universal-proxy");
        if is_root() {
            assert!(assert_purgeable(root_owned).is_ok());
        }
    }
    #[test]
    fn atomic_install_replaces_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("new");
        let destination = dir.path().join("upx");
        fs::write(&source, b"new binary").unwrap();
        fs::write(&destination, b"old binary").unwrap();

        atomic_install(&source, &destination).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), b"new binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&destination).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn release_archives_are_extracted_safely() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("asset.tar.gz");
        let destination = dir.path().join("upx");
        {
            let file = File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(6);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "upx/upx", &b"binary"[..])
                .unwrap();
            let mut other = tar::Header::new_gnu();
            other.set_size(5);
            other.set_mode(0o644);
            other.set_cksum();
            builder
                .append_data(&mut other, "upx/README.md", &b"hello"[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }

        extract_binary(&archive_path, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"binary");
    }

    #[test]
    fn archives_without_upx_upx_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("asset.tar.gz");
        let destination = dir.path().join("upx");
        {
            let file = File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(6);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "other/upx", &b"binary"[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }

        assert!(extract_binary(&archive_path, &destination).is_err());
        assert!(!destination.exists());
    }
}
