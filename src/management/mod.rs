pub mod server;

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::gateway::target::Target;
use crate::gateway::AppState;
use crate::plugins::PluginListResponse;
use crate::security::whitelist::TargetPattern;
use crate::security::SecurityPolicy;
use crate::traffic::storage::GroupBy;
use crate::traffic::{resolve_period, LiveSnapshot};

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/reload", post(reload))
        .route(
            "/whitelist",
            get(list_whitelist)
                .post(add_whitelist)
                .delete(remove_whitelist),
        )
        .route("/whitelist/check", post(check_whitelist))
        .route("/traffic", get(traffic_query))
        .route("/traffic/live", get(traffic_live))
        .route("/plugins", get(list_plugins))
        .route("/plugins/install", post(install_plugin))
        .route("/plugins/enable", post(enable_plugin))
        .route("/plugins/disable", post(disable_plugin))
        .route("/plugins/uninstall", post(uninstall_plugin))
        .with_state(state)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusResponse {
    pub status: String,
    pub version: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub started_at: i64,
    pub listen: String,
    pub config_path: String,
    pub management_socket: String,
    pub whitelist_enabled: bool,
    pub whitelist_rules: usize,
    pub traffic_persistence: bool,
    pub tls_enabled: bool,
    #[serde(default)]
    pub plugins_installed: usize,
    #[serde(default)]
    pub plugins_enabled: usize,
    pub connections: ConnectionStatus,
    pub requests_total: u64,
    pub upload_bytes_total: u64,
    pub download_bytes_total: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ConnectionStatus {
    pub total: u64,
    pub http: u64,
    pub sse: u64,
    pub websocket: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WhitelistEntry {
    pub target: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WhitelistResponse {
    pub enabled: bool,
    pub count: usize,
    pub targets: Vec<WhitelistEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReloadResponse {
    pub status: String,
    pub whitelist_rules: usize,
    pub config_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckResponse {
    pub allowed: bool,
    pub target: String,
    pub port: u16,
    pub whitelist_enabled: bool,
    pub matched_rule: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveResponse {
    pub running: bool,
    #[serde(flatten)]
    pub snapshot: LiveSnapshot,
}

#[derive(Debug, Deserialize)]
pub struct WhitelistChange {
    pub target: String,
}

#[derive(Debug, Deserialize)]
pub struct CheckRequest {
    pub target: String,
    #[serde(default)]
    pub port: Option<u16>,
}

#[derive(Debug, Deserialize)]
pub struct PluginChange {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct TrafficParams {
    pub period: Option<String>,
    pub group_by: Option<String>,
    pub target: Option<String>,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}

async fn status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let cfg = state.current_config();
    let security = state.current_security();
    let gauges = state.traffic.gauges();
    let (upload, download, requests) = state.traffic.collector.totals();
    let (plugins_installed, plugins_enabled) = state.plugins.counts();
    Json(StatusResponse {
        status: "running".to_string(),
        version: crate::VERSION.to_string(),
        pid: std::process::id(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        started_at: state.started_wall.timestamp(),
        listen: format!("{}:{}", cfg.server.host, cfg.server.port),
        config_path: state.config_path.display().to_string(),
        management_socket: cfg.socket_path(&state.config_path).display().to_string(),
        whitelist_enabled: security.whitelist.enabled,
        whitelist_rules: security.whitelist.patterns().len(),
        traffic_persistence: state.traffic.persistence_enabled(),
        tls_enabled: cfg.server.tls.is_some(),
        plugins_installed,
        plugins_enabled,
        connections: ConnectionStatus {
            total: gauges.total,
            http: gauges.http,
            sse: gauges.sse,
            websocket: gauges.websocket,
        },
        requests_total: requests,
        upload_bytes_total: upload,
        download_bytes_total: download,
    })
}

async fn reload(State(state): State<Arc<AppState>>) -> Result<Json<ReloadResponse>, ApiError> {
    let _guard = state.config_write_lock.lock().await;
    let config = load_config(&state).await?;
    let security = SecurityPolicy::from_config(&config)
        .map_err(|error| ApiError::bad_request(format!("invalid security policy: {error}")))?;
    let rules = security.whitelist.patterns().len();
    state.plugins.apply(&config.plugins).map_err(|error| {
        ApiError::bad_request(format!("invalid plugin configuration: {error:#}"))
    })?;
    state.config.replace(config);
    state.security.replace(security);
    tracing::info!(whitelist_rules = rules, "configuration reloaded");
    Ok(Json(ReloadResponse {
        status: "reloaded".to_string(),
        whitelist_rules: rules,
        config_path: state.config_path.display().to_string(),
    }))
}

async fn list_whitelist(State(state): State<Arc<AppState>>) -> Json<WhitelistResponse> {
    Json(whitelist_response(&state.current_security()))
}

async fn add_whitelist(
    State(state): State<Arc<AppState>>,
    Json(change): Json<WhitelistChange>,
) -> Result<Json<WhitelistResponse>, ApiError> {
    let target = change.target.trim().to_string();
    if target.is_empty() {
        return Err(ApiError::bad_request("target must not be empty"));
    }
    let pattern =
        TargetPattern::parse(&target).map_err(|error| ApiError::bad_request(error.to_string()))?;

    let _guard = state.config_write_lock.lock().await;
    let mut config = load_config(&state).await?;

    let duplicate = config
        .security
        .whitelist
        .targets
        .iter()
        .any(|existing| existing.trim().eq_ignore_ascii_case(&target));
    if duplicate {
        return Err(ApiError::conflict(format!(
            "target {target} already exists in the whitelist"
        )));
    }

    config
        .security
        .whitelist
        .targets
        .push(pattern.source().to_string());
    config
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let security = SecurityPolicy::from_config(&config)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;

    save_config(&state, &config).await?;
    state.config.replace(config);
    state.security.replace(security);
    tracing::info!(target = %target, "whitelist target added");

    Ok(Json(whitelist_response(&state.current_security())))
}

async fn remove_whitelist(
    State(state): State<Arc<AppState>>,
    Json(change): Json<WhitelistChange>,
) -> Result<Json<WhitelistResponse>, ApiError> {
    let target = change.target.trim().to_string();
    if target.is_empty() {
        return Err(ApiError::bad_request("target must not be empty"));
    }

    let _guard = state.config_write_lock.lock().await;
    let mut config = load_config(&state).await?;
    let before = config.security.whitelist.targets.len();
    config
        .security
        .whitelist
        .targets
        .retain(|existing| !existing.trim().eq_ignore_ascii_case(&target));
    if config.security.whitelist.targets.len() == before {
        return Err(ApiError::not_found(format!(
            "target {target} is not present in the whitelist"
        )));
    }

    config
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let security = SecurityPolicy::from_config(&config)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;

    save_config(&state, &config).await?;
    state.config.replace(config);
    state.security.replace(security);
    tracing::info!(target = %target, "whitelist target removed");

    Ok(Json(whitelist_response(&state.current_security())))
}

async fn check_whitelist(
    State(state): State<Arc<AppState>>,
    Json(request): Json<CheckRequest>,
) -> Result<Json<CheckResponse>, ApiError> {
    let raw = request.target.trim();
    if raw.is_empty() {
        return Err(ApiError::bad_request("target must not be empty"));
    }
    let target = parse_check_target(raw)?;
    let port = request.port.unwrap_or(target.port);
    if port == 0 {
        return Err(ApiError::bad_request("port must be between 1 and 65535"));
    }
    let security = state.current_security();
    let result = security.authorize(&target.host, port);
    let (allowed, reason) = match result {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error.to_string())),
    };
    let matched_rule = security
        .whitelist
        .matched_rule(&target.host, port)
        .map(|rule| rule.source().to_string());

    Ok(Json(CheckResponse {
        allowed,
        target: target.host,
        port,
        whitelist_enabled: security.whitelist.enabled,
        matched_rule,
        reason,
    }))
}

async fn traffic_query(
    State(state): State<Arc<AppState>>,
    Query(params): Query<TrafficParams>,
) -> Result<Json<crate::traffic::TrafficReport>, ApiError> {
    let period = resolve_period(params.period.as_deref().unwrap_or("today"))
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let group_by = match params.group_by.as_deref() {
        None => GroupBy::Target,
        Some(raw) => GroupBy::parse(raw)
            .ok_or_else(|| ApiError::bad_request("group_by must be target, protocol or none"))?,
    };
    let report = state
        .traffic
        .report(&period, params.target.as_deref(), group_by)
        .await
        .map_err(|error| {
            if state.traffic.persistence_enabled() {
                ApiError::internal(error.to_string())
            } else {
                ApiError::unavailable(error.to_string())
            }
        })?;
    Ok(Json(report))
}

async fn traffic_live(State(state): State<Arc<AppState>>) -> Json<LiveResponse> {
    Json(LiveResponse {
        running: true,
        snapshot: state.traffic.live_snapshot(),
    })
}

async fn list_plugins(State(state): State<Arc<AppState>>) -> Json<PluginListResponse> {
    let config = state.current_config();
    Json(state.plugins.list_response(&config))
}

async fn install_plugin(
    State(state): State<Arc<AppState>>,
    Json(change): Json<PluginChange>,
) -> Result<Json<PluginListResponse>, ApiError> {
    let id = plugin_id(change)?;
    ensure_known_plugin(&state, &id)?;
    let response = mutate_plugins(&state, |config| {
        if config
            .plugins
            .installed
            .iter()
            .any(|existing| existing == &id)
        {
            return Err(ApiError::conflict(format!(
                "plugin {id} is already installed"
            )));
        }
        config.plugins.installed.push(id.clone());
        Ok(())
    })
    .await?;
    tracing::info!(plugin = %id, "plugin installed");
    Ok(response)
}

async fn enable_plugin(
    State(state): State<Arc<AppState>>,
    Json(change): Json<PluginChange>,
) -> Result<Json<PluginListResponse>, ApiError> {
    let id = plugin_id(change)?;
    ensure_known_plugin(&state, &id)?;
    let response = mutate_plugins(&state, |config| {
        if !config
            .plugins
            .installed
            .iter()
            .any(|existing| existing == &id)
        {
            return Err(ApiError::conflict(format!(
                "plugin {id} is not installed; run `upx plugin install {id}` first"
            )));
        }
        if config
            .plugins
            .enabled
            .iter()
            .any(|existing| existing == &id)
        {
            return Err(ApiError::conflict(format!(
                "plugin {id} is already enabled"
            )));
        }
        config.plugins.enabled.push(id.clone());
        Ok(())
    })
    .await?;
    tracing::info!(plugin = %id, "plugin enabled");
    Ok(response)
}

async fn disable_plugin(
    State(state): State<Arc<AppState>>,
    Json(change): Json<PluginChange>,
) -> Result<Json<PluginListResponse>, ApiError> {
    let id = plugin_id(change)?;
    ensure_known_plugin(&state, &id)?;
    let response = mutate_plugins(&state, |config| {
        if !config
            .plugins
            .enabled
            .iter()
            .any(|existing| existing == &id)
        {
            return Err(ApiError::conflict(format!("plugin {id} is not enabled")));
        }
        config.plugins.enabled.retain(|existing| existing != &id);
        Ok(())
    })
    .await?;
    tracing::info!(plugin = %id, "plugin disabled");
    Ok(response)
}

async fn uninstall_plugin(
    State(state): State<Arc<AppState>>,
    Json(change): Json<PluginChange>,
) -> Result<Json<PluginListResponse>, ApiError> {
    let id = plugin_id(change)?;
    ensure_known_plugin(&state, &id)?;
    let response = mutate_plugins(&state, |config| {
        if !config
            .plugins
            .installed
            .iter()
            .any(|existing| existing == &id)
        {
            return Err(ApiError::conflict(format!("plugin {id} is not installed")));
        }
        config.plugins.enabled.retain(|existing| existing != &id);
        config.plugins.installed.retain(|existing| existing != &id);
        Ok(())
    })
    .await?;
    tracing::info!(plugin = %id, "plugin uninstalled");
    Ok(response)
}

fn plugin_id(change: PluginChange) -> Result<String, ApiError> {
    let id = change.id.trim().to_string();
    if id.is_empty() {
        return Err(ApiError::bad_request("plugin id must not be empty"));
    }
    Ok(id)
}

fn ensure_known_plugin(state: &AppState, id: &str) -> Result<(), ApiError> {
    if state.plugins.has(id) {
        Ok(())
    } else {
        Err(ApiError::not_found(format!(
            "unknown plugin {id:?}; run `upx plugin list` to see available plugins"
        )))
    }
}

async fn mutate_plugins<F>(
    state: &Arc<AppState>,
    mutate: F,
) -> Result<Json<PluginListResponse>, ApiError>
where
    F: FnOnce(&mut Config) -> Result<(), ApiError>,
{
    let _guard = state.config_write_lock.lock().await;
    let mut config = load_config(state).await?;
    mutate(&mut config)?;
    config
        .validate()
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;

    // Persist first; applying afterwards cannot fail for a config that just
    // passed validation, and a persisted state survives a gateway restart.
    save_config(state, &config).await?;
    state
        .plugins
        .apply(&config.plugins)
        .map_err(|error| ApiError::internal(format!("failed to apply plugin state: {error}")))?;
    state.config.replace(config);

    let current = state.current_config();
    Ok(Json(state.plugins.list_response(&current)))
}

fn whitelist_response(security: &SecurityPolicy) -> WhitelistResponse {
    let targets = security
        .whitelist
        .patterns()
        .iter()
        .map(|pattern| WhitelistEntry {
            target: pattern.source().to_string(),
            kind: pattern.kind().to_string(),
            status: "Allowed".to_string(),
        })
        .collect::<Vec<_>>();
    WhitelistResponse {
        enabled: security.whitelist.enabled,
        count: targets.len(),
        targets,
    }
}

fn parse_check_target(raw: &str) -> Result<Target, ApiError> {
    let path = if raw.contains("://") {
        format!("/{raw}")
    } else {
        format!("/https://{raw}/")
    };
    Target::from_path_and_query(&path).map_err(|error| ApiError::bad_request(error.to_string()))
}

async fn load_config(state: &AppState) -> Result<Config, ApiError> {
    let path = state.config_path.clone();
    tokio::task::spawn_blocking(move || Config::load(&path))
        .await
        .map_err(|error| ApiError::internal(format!("config load task failed: {error}")))?
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))
}

async fn save_config(state: &AppState, config: &Config) -> Result<(), ApiError> {
    let path = state.config_path.clone();
    let config = config.clone();
    tokio::task::spawn_blocking(move || crate::config::save_atomic(&path, &config))
        .await
        .map_err(|error| ApiError::internal(format!("config save task failed: {error}")))?
        .map_err(|error| ApiError::internal(format!("failed to persist config: {error}")))
}
