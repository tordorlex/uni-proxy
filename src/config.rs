use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

use crate::security::whitelist::Whitelist;

/// Embedded config template used by `upx init`.
pub const CONFIG_TEMPLATE: &str = include_str!("../config.example.toml");

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub management: ManagementConfig,
    pub proxy: ProxyConfig,
    pub security: SecurityConfig,
    pub timeouts: TimeoutConfig,
    pub connection_pool: ConnectionPoolConfig,
    pub traffic: TrafficConfig,
    pub plugins: PluginsConfig,
    pub logging: LoggingConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub workers: usize,
    /// Optional public origin, e.g. `https://proxy.example.com`. Used when
    /// rewriting absolute redirect `Location` headers. Never includes a path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
    /// Optional native TLS listener. When omitted the gateway expects a
    /// reverse proxy to terminate TLS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<ServerTlsConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerTlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 18080,
            workers: 2,
            public_base_url: None,
            tls: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagementConfig {
    pub socket: PathBuf,
}

impl Default for ManagementConfig {
    fn default() -> Self {
        Self {
            socket: PathBuf::from("/run/universal-proxy/admin.sock"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyConfig {
    pub http2: bool,
    pub websocket: bool,
    pub max_connections: usize,
    pub redirect_policy: RedirectPolicy,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            http2: true,
            websocket: true,
            max_connections: 10_000,
            redirect_policy: RedirectPolicy::Rewrite,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedirectPolicy {
    /// Rewrite Location headers so the client's next request stays on the
    /// gateway. Redirect targets are validated when they are requested.
    #[default]
    Rewrite,
    /// Pass the origin response through untouched.
    None,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub allow_private_network: bool,
    pub verify_upstream_tls: bool,
    pub allowed_ports: Vec<u16>,
    pub whitelist: WhitelistConfig,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            allow_private_network: false,
            verify_upstream_tls: true,
            allowed_ports: vec![80, 443],
            whitelist: WhitelistConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WhitelistConfig {
    pub enabled: bool,
    pub targets: Vec<String>,
}

impl Default for WhitelistConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            targets: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeoutConfig {
    pub connect_secs: u64,
    pub response_header_secs: u64,
    pub body_idle_secs: u64,
    pub sse_idle_secs: u64,
    pub websocket_idle_secs: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            connect_secs: 10,
            response_header_secs: 120,
            body_idle_secs: 120,
            sse_idle_secs: 300,
            websocket_idle_secs: 3600,
        }
    }
}

/// Setting `connection_pool.max_idle_per_host` to this value enables automatic
/// sizing based on machine memory and `proxy.max_connections`.
pub const AUTO_IDLE_PER_HOST: usize = 0;
const AUTO_IDLE_FLOOR: usize = 256;
const AUTO_IDLE_MEMORY_DIVISOR: u64 = 8;
const AUTO_IDLE_BYTES_PER_CONNECTION: u64 = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionPoolConfig {
    /// Maximum idle upstream connections per host. `0` selects automatic sizing.
    pub max_idle_per_host: usize,
    pub idle_timeout_secs: u64,
    pub max_upstream_hosts: usize,
}

impl Default for ConnectionPoolConfig {
    fn default() -> Self {
        Self {
            max_idle_per_host: AUTO_IDLE_PER_HOST,
            idle_timeout_secs: 90,
            max_upstream_hosts: 1024,
        }
    }
}

/// Compute the automatic per-host idle connection ceiling.
///
/// The budget is 1/8 of the machine's (or Linux cgroup's) memory, assuming a
/// conservative 64 KiB per retained connection. The result has a floor of 256
/// connections (or `proxy.max_connections` when that is lower) and is never
/// above `proxy.max_connections`. This is a ceiling, not a target: hyper-util
/// only opens connections on demand, so the live pool still follows the actual
/// concurrency, and idle connections are reclaimed by `idle_timeout_secs`.
pub fn auto_max_idle_per_host(memory_bytes: Option<u64>, max_connections: usize) -> usize {
    let memory_cap = memory_bytes
        .map(|bytes| bytes / AUTO_IDLE_MEMORY_DIVISOR / AUTO_IDLE_BYTES_PER_CONNECTION)
        .unwrap_or(AUTO_IDLE_FLOOR as u64);
    let cap = usize::try_from(memory_cap)
        .unwrap_or(usize::MAX)
        .max(AUTO_IDLE_FLOOR);
    cap.min(max_connections.max(1))
}

#[cfg(unix)]
fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: sysconf only reads process/system limits; no pointers are
    // involved. Negative results mean the value is unavailable.
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages <= 0 || page_size <= 0 {
        return None;
    }
    u64::try_from(pages)
        .ok()?
        .checked_mul(u64::try_from(page_size).ok()?)
}

#[cfg(not(unix))]
fn physical_memory_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn cgroup_memory_limit_bytes() -> Option<u64> {
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let value = raw.trim();
        if value == "max" {
            continue;
        }
        let Ok(bytes) = value.parse::<u64>() else {
            continue;
        };
        // cgroup v1 reports a sentinel value close to u64::MAX when unlimited.
        if bytes > 0 && bytes < (1u64 << 62) {
            return Some(bytes);
        }
    }
    None
}

fn machine_memory_limit_bytes() -> Option<u64> {
    let physical = physical_memory_bytes();
    #[cfg(target_os = "linux")]
    {
        match (physical, cgroup_memory_limit_bytes()) {
            (Some(physical), Some(cgroup)) => Some(physical.min(cgroup)),
            (Some(physical), None) => Some(physical),
            (None, Some(cgroup)) => Some(cgroup),
            (None, None) => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        physical
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TrafficConfig {
    pub enabled: bool,
    pub database: PathBuf,
    pub flush_interval_secs: u64,
    pub retention_days: u64,
}

impl Default for TrafficConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            database: PathBuf::from("./data/traffic.db"),
            flush_interval_secs: 5,
            retention_days: 90,
        }
    }
}

/// Plugin activation state. Plugin code ships inside the `upx` binary; the
/// config only records which plugins are installed and which ones are mounted.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsConfig {
    /// Plugin ids that have been installed. Installing does not mount routes.
    pub installed: Vec<String>,
    /// Installed plugin ids whose public routes are active.
    pub enabled: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    pub format: LogFormat,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: LogFormat::Text,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        let config: Config = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config file {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("invalid config file {}", path.display()))?;
        Ok(config)
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let config: Config = toml::from_str(raw).context("failed to parse TOML configuration")?;
        config.validate()?;
        Ok(config)
    }

    /// Effective per-host idle connection limit, resolving automatic sizing.
    pub fn effective_max_idle_per_host(&self) -> usize {
        if self.connection_pool.max_idle_per_host > AUTO_IDLE_PER_HOST {
            self.connection_pool.max_idle_per_host
        } else {
            auto_max_idle_per_host(machine_memory_limit_bytes(), self.proxy.max_connections)
        }
    }

    pub fn to_toml(&self) -> Result<String> {
        let mut text = toml::to_string_pretty(self).context("failed to serialize configuration")?;
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Ok(text)
    }

    pub fn validate(&self) -> Result<()> {
        if self.server.host.trim().is_empty() {
            bail!("server.host must not be empty");
        }
        if self.server.port == 0 {
            bail!("server.port must be between 1 and 65535");
        }
        if self.server.workers > 1024 {
            bail!("server.workers must be 1024 or less");
        }
        if let Some(base) = &self.server.public_base_url {
            validate_public_base_url(base)?;
        }
        if let Some(tls) = &self.server.tls {
            if tls.cert.as_os_str().is_empty() || tls.key.as_os_str().is_empty() {
                bail!("server.tls.cert and server.tls.key must not be empty");
            }
        }

        if self.management.socket.as_os_str().is_empty() {
            bail!("management.socket must not be empty");
        }

        if self.proxy.max_connections == 0 {
            bail!("proxy.max_connections must be greater than zero");
        }
        if self.security.allowed_ports.is_empty() {
            bail!("security.allowed_ports must contain at least one port");
        }
        if self.security.allowed_ports.contains(&0) {
            bail!("security.allowed_ports must not contain port 0");
        }
        Whitelist::new(
            self.security.whitelist.enabled,
            &self.security.whitelist.targets,
        )
        .context("security.whitelist.targets contains an invalid rule")?;

        if self.timeouts.connect_secs == 0 {
            bail!("timeouts.connect_secs must be greater than zero");
        }
        if self.timeouts.response_header_secs == 0 {
            bail!("timeouts.response_header_secs must be greater than zero");
        }
        if self.timeouts.body_idle_secs == 0 {
            bail!("timeouts.body_idle_secs must be greater than zero");
        }
        if self.timeouts.sse_idle_secs == 0 {
            bail!("timeouts.sse_idle_secs must be greater than zero");
        }
        if self.timeouts.websocket_idle_secs == 0 {
            bail!("timeouts.websocket_idle_secs must be greater than zero");
        }

        if self.connection_pool.idle_timeout_secs == 0 {
            bail!("connection_pool.idle_timeout_secs must be greater than zero");
        }
        if self.connection_pool.max_upstream_hosts == 0 {
            bail!("connection_pool.max_upstream_hosts must be greater than zero");
        }

        if self.traffic.database.as_os_str().is_empty() {
            bail!("traffic.database must not be empty");
        }
        if self.traffic.flush_interval_secs == 0 || self.traffic.flush_interval_secs > 86_400 {
            bail!("traffic.flush_interval_secs must be between 1 and 86400");
        }
        if self.traffic.retention_days == 0 {
            bail!("traffic.retention_days must be greater than zero");
        }

        crate::plugins::validate_config(&self.plugins).context("invalid plugin configuration")?;

        match self.logging.level.to_ascii_lowercase().as_str() {
            "trace" | "debug" | "info" | "warn" | "error" | "off" => {}
            other => {
                bail!("logging.level must be one of trace/debug/info/warn/error/off, got {other}")
            }
        }

        Ok(())
    }

    /// Resolve a path from the config file relative to the config's directory.
    pub fn resolve_from_config(&self, config_path: &Path, value: &Path) -> PathBuf {
        let joined = if value.is_absolute() {
            value.to_path_buf()
        } else {
            config_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(value)
        };
        normalize_path(&joined)
    }

    pub fn database_path(&self, config_path: &Path) -> PathBuf {
        self.resolve_from_config(config_path, &self.traffic.database)
    }

    pub fn socket_path(&self, config_path: &Path) -> PathBuf {
        self.resolve_from_config(config_path, &self.management.socket)
    }

    pub fn tls_paths(&self, config_path: &Path) -> Option<(PathBuf, PathBuf)> {
        self.server.tls.as_ref().map(|tls| {
            (
                self.resolve_from_config(config_path, &tls.cert),
                self.resolve_from_config(config_path, &tls.key),
            )
        })
    }

    /// Public base URL configured by the operator, without a trailing slash.
    pub fn public_base_url(&self) -> Option<&str> {
        self.server
            .public_base_url
            .as_deref()
            .map(|value| value.trim_end_matches('/'))
    }

    pub fn logging_level(&self) -> &str {
        &self.logging.level
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        if component != std::path::Component::CurDir {
            out.push(component.as_os_str());
        }
    }
    out
}

fn validate_public_base_url(value: &str) -> Result<()> {
    let uri: http::Uri = value
        .parse()
        .with_context(|| format!("server.public_base_url is not a valid URL: {value}"))?;
    match uri.scheme_str() {
        Some("http") | Some("https") => {}
        _ => bail!("server.public_base_url must use http or https"),
    }
    if uri.authority().is_none() {
        bail!("server.public_base_url must include a host");
    }
    if !matches!(uri.path(), "" | "/") {
        bail!("server.public_base_url must not include a path");
    }
    Ok(())
}

/// Hot-swappable configuration holder. Request handlers read a snapshot with
/// a single atomic load; reloads replace the whole snapshot.
#[derive(Debug)]
pub struct ConfigStore {
    path: PathBuf,
    current: ArcSwap<Config>,
}

impl ConfigStore {
    pub fn new(path: PathBuf, config: Config) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            path,
            current: ArcSwap::from_pointee(config),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> std::sync::Arc<Config> {
        self.current.load_full()
    }

    pub fn replace(&self, config: Config) -> std::sync::Arc<Config> {
        self.current.swap(std::sync::Arc::new(config))
    }
}

/// Machine-specific paths written into a new config file by `upx init`.
///
/// The template ships with system-wide defaults (`/run` for the management
/// socket and a `./data` database). `upx init` replaces both values so the
/// generated file points at directories the current user can write, which is
/// what makes `upx start` work without `sudo`.
#[derive(Clone, Debug)]
pub struct InitPaths {
    pub socket: PathBuf,
    pub database: PathBuf,
}

/// Atomically replace a config file in the same directory.
///
/// A temporary file is written and fsynced, then renamed over the target. This
/// avoids a truncated config if the process dies mid-write.
pub fn save_atomic(path: &Path, config: &Config) -> Result<()> {
    write_atomic(path, &config.to_toml()?)
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
    }

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{pid}.{nanos}"));

    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to fsync {}", tmp_path.display()))?;

        // Keep the original file mode when replacing an existing config.
        if let Ok(metadata) = fs::metadata(path) {
            let _ = fs::set_permissions(&tmp_path, metadata.permissions());
        }

        fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to replace {} with {}",
                path.display(),
                tmp_path.display()
            )
        })?;

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(dir) = fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
            }
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Initialize a config file and the directories it references.
///
/// The template's comments are preserved, so the generated file stays
/// self-documenting.
pub fn init_config(path: &Path, force: bool, init: &InitPaths) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite it",
            path.display()
        );
    }

    let text = render_config_template(init)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    if force && path.exists() {
        write_atomic(path, &text)?;
    } else {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("failed to create {}", path.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("failed to write {}", path.display()))?;
        file.sync_all()?;
    }

    for directory in [init.database.parent(), init.socket.parent()]
        .into_iter()
        .flatten()
        .filter(|directory| !directory.as_os_str().is_empty())
    {
        fs::create_dir_all(directory)
            .with_context(|| format!("failed to create {}", directory.display()))?;
    }
    Ok(())
}

fn render_config_template(init: &InitPaths) -> Result<String> {
    let mut document: DocumentMut = CONFIG_TEMPLATE
        .parse()
        .context("embedded config template is invalid")?;
    document["management"]["socket"] = toml_edit::value(path_text(&init.socket)?);
    document["traffic"]["database"] = toml_edit::value(path_text(&init.database)?);
    let text = document.to_string();
    Config::parse(&text).context("generated configuration is invalid")?;
    Ok(text)
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path {} is not valid UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_and_validates() {
        let config = Config::parse(CONFIG_TEMPLATE).unwrap();
        assert_eq!(config.server.port, 18080);
        assert_eq!(config.security.whitelist.targets.len(), 4);
        assert_eq!(config.traffic.database, PathBuf::from("./data/traffic.db"));
        assert_eq!(config.connection_pool.max_idle_per_host, AUTO_IDLE_PER_HOST);
    }

    #[test]
    fn auto_idle_limit_scales_with_memory_and_connection_cap() {
        // 1 GiB budget: (1 GiB / 8) / 64 KiB = 2048 idle connections.
        assert_eq!(
            auto_max_idle_per_host(Some(1024 * 1024 * 1024), 10_000),
            2048
        );
        assert_eq!(auto_max_idle_per_host(Some(1024 * 1024 * 1024), 100), 100);
        assert_eq!(auto_max_idle_per_host(None, 10_000), AUTO_IDLE_FLOOR);
        assert_eq!(
            auto_max_idle_per_host(Some(128 * 1024 * 1024), 10_000),
            AUTO_IDLE_FLOOR
        );
        assert_eq!(
            auto_max_idle_per_host(Some(32 * 1024 * 1024 * 1024), 10_000),
            10_000
        );
    }

    #[test]
    fn default_connection_pool_uses_auto_idle_limit() {
        assert_eq!(
            ConnectionPoolConfig::default().max_idle_per_host,
            AUTO_IDLE_PER_HOST
        );
        assert_eq!(
            Config::default().connection_pool.max_idle_per_host,
            AUTO_IDLE_PER_HOST
        );
        let mut config = Config::default();
        config.connection_pool.max_idle_per_host = 32;
        assert_eq!(config.effective_max_idle_per_host(), 32);
    }

    #[test]
    fn round_trip() {
        let config = Config::parse(CONFIG_TEMPLATE).unwrap();
        let text = config.to_toml().unwrap();
        let parsed = Config::parse(&text).unwrap();
        assert_eq!(parsed.to_toml().unwrap(), text);
    }

    #[test]
    fn init_rewrites_machine_paths_and_keeps_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let init = InitPaths {
            socket: dir.path().join("data/admin.sock"),
            database: dir.path().join("data/traffic.db"),
        };

        init_config(&path, false, &init).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.management.socket, init.socket);
        assert_eq!(config.traffic.database, init.database);
        assert!(dir.path().join("data").is_dir());

        let raw = fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("# Universal Proxy configuration."),
            "generated config must keep the template comments"
        );
        assert!(init_config(&path, false, &init).is_err());
        init_config(&path, true, &init).unwrap();
    }

    #[test]
    fn rejects_bad_values() {
        let mut config = Config::default();
        config.security.allowed_ports.clear();
        assert!(config.validate().is_err());

        let mut config = Config::default();
        config.security.whitelist.targets = vec!["https://example.com".into()];
        assert!(config.validate().is_err());
    }

    #[test]
    fn tls_paths_are_relative_to_config() {
        let mut config = Config::default();
        config.server.tls = Some(ServerTlsConfig {
            cert: PathBuf::from("./certs/cert.pem"),
            key: PathBuf::from("./certs/key.pem"),
        });
        let (cert, key) = config
            .tls_paths(Path::new("/etc/universal-proxy/config.toml"))
            .unwrap();
        assert_eq!(cert, PathBuf::from("/etc/universal-proxy/certs/cert.pem"));
        assert_eq!(key, PathBuf::from("/etc/universal-proxy/certs/key.pem"));
    }

    #[test]
    fn atomic_save_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.security.whitelist.targets = vec!["api.example.com".into()];
        save_atomic(&path, &config).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.security.whitelist.targets, vec!["api.example.com"]);
    }
}
