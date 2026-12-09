pub mod connector;
pub mod headers;
pub mod http;
pub mod server;
pub mod target;
pub mod websocket;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

use crate::config::{Config, ConfigStore};
use crate::plugins::PluginHost;
use crate::security::{SecurityPolicy, SecurityStore};
use crate::traffic::{stream::ProxyBody, Traffic};

pub use connector::{ConnectError, UpstreamConnector};
pub use target::Target;

/// Shared, long-lived state for both the public gateway and the local
/// management API.
pub struct AppState {
    pub config_path: PathBuf,
    pub config: Arc<ConfigStore>,
    pub security: Arc<SecurityStore>,
    pub traffic: Arc<Traffic>,
    pub plugins: Arc<PluginHost>,
    pub connector: UpstreamConnector,
    pub http_client: HttpClient,
    pub started_at: Instant,
    pub started_wall: chrono::DateTime<chrono::Utc>,
    pub config_write_lock: tokio::sync::Mutex<()>,
}

pub type HttpClient = Client<UpstreamConnector, ProxyBody>;

impl AppState {
    pub fn current_config(&self) -> Arc<Config> {
        self.config.current()
    }

    pub fn current_security(&self) -> Arc<SecurityPolicy> {
        self.security.current()
    }
}

pub fn build_http_client(connector: UpstreamConnector, config: &Config) -> HttpClient {
    let mut builder = Client::builder(TokioExecutor::new());
    builder
        .pool_idle_timeout(std::time::Duration::from_secs(
            config.connection_pool.idle_timeout_secs,
        ))
        .pool_max_idle_per_host(config.connection_pool.max_idle_per_host)
        .retry_canceled_requests(false)
        .set_host(false);
    // hyper-util's legacy pool has no global host cap; max_upstream_hosts is
    // accepted in the config for forward compatibility and documented as a
    // soft limit.
    builder.build(connector)
}
