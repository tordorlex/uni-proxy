//! Compiled-in plugin system with hot-swappable activation.
//!
//! Plugins ship inside the `upx` binary; their source and assets live under
//! `plugins/` in the repository. A plugin is *installed* when its id is
//! persisted in `[plugins].installed` and *enabled* when it is listed in
//! `[plugins].enabled`. The gateway keeps the mounted plugin set behind an
//! [`ArcSwap`], so enabling or disabling a plugin takes effect on the next
//! request without restarting the process.

pub mod public;
pub mod status_page;
pub mod traffic_api;

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};

use crate::config::{Config, PluginsConfig};
use crate::gateway::AppState;

/// Public path prefix reserved for plugin routes.
pub const RESERVED_PREFIX: &str = "/_upx/";

pub type PluginFuture = Pin<Box<dyn Future<Output = Response> + Send + 'static>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// Public path prefix mounted on the gateway, for example `/_upx/status`.
    pub mount: String,
}

impl PluginManifest {
    fn validate(&self) -> Result<()> {
        if self.id.is_empty()
            || !self
                .id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
        {
            bail!(
                "plugin id {:?} must contain only lowercase letters, digits, '-' or '_'",
                self.id
            );
        }
        if self.name.trim().is_empty() {
            bail!("plugin {} has an empty name", self.id);
        }
        if self.version.trim().is_empty() {
            bail!("plugin {} has an empty version", self.id);
        }
        if self.description.trim().is_empty() {
            bail!("plugin {} has an empty description", self.id);
        }
        if self.mount == "/" || !self.mount.starts_with('/') {
            bail!(
                "plugin {} mount {:?} must start with '/' and must not be '/'",
                self.id,
                self.mount
            );
        }
        if !self.mount.starts_with(RESERVED_PREFIX) {
            bail!(
                "plugin {} mount {:?} must start with {RESERVED_PREFIX:?}",
                self.id,
                self.mount
            );
        }
        if self.mount.len() > 1 && self.mount.ends_with('/') {
            bail!(
                "plugin {} mount {:?} must not end with '/'",
                self.id,
                self.mount
            );
        }
        if self
            .mount
            .chars()
            .any(|ch| matches!(ch, '?' | '#' | ' ' | '\t' | '\n' | '\r'))
        {
            bail!(
                "plugin {} mount {:?} contains invalid characters",
                self.id,
                self.mount
            );
        }
        if self.mount.split('/').any(|segment| segment == "..") {
            bail!(
                "plugin {} mount {:?} must not contain '..'",
                self.id,
                self.mount
            );
        }
        if !path_matches(&self.mount, &self.mount) {
            bail!("plugin {} mount {:?} is invalid", self.id, self.mount);
        }
        Ok(())
    }
}

pub trait Plugin: Send + Sync + 'static {
    fn manifest(&self) -> &PluginManifest;
    fn handle(&self, ctx: PluginContext, req: Request<Body>) -> PluginFuture;
}

#[derive(Clone)]
pub struct PluginContext {
    pub state: Arc<AppState>,
}

fn load_manifest(raw: &'static str, source: &str) -> Result<PluginManifest> {
    let manifest: PluginManifest =
        toml::from_str(raw).with_context(|| format!("failed to parse plugin manifest {source}"))?;
    manifest
        .validate()
        .with_context(|| format!("invalid plugin manifest {source}"))?;
    Ok(manifest)
}

fn build_catalog() -> Result<Vec<Arc<dyn Plugin>>> {
    let plugins: Vec<Arc<dyn Plugin>> = vec![
        Arc::new(status_page::StatusPagePlugin::load()?),
        Arc::new(traffic_api::TrafficApiPlugin::load()?),
    ];

    let mut ids = BTreeSet::new();
    let mut mounts = BTreeSet::new();
    for plugin in &plugins {
        let manifest = plugin.manifest();
        if !ids.insert(manifest.id.clone()) {
            bail!(
                "duplicate plugin id {:?} in the compiled-in catalog",
                manifest.id
            );
        }
        if !mounts.insert(manifest.mount.clone()) {
            bail!(
                "plugin mount {:?} is used by more than one plugin",
                manifest.mount
            );
        }
    }
    for (index, left) in plugins.iter().enumerate() {
        for right in &plugins[index + 1..] {
            let left_mount = &left.manifest().mount;
            let right_mount = &right.manifest().mount;
            if path_matches(left_mount, right_mount) || path_matches(right_mount, left_mount) {
                bail!(
                    "plugin mounts {left_mount:?} and {right_mount:?} overlap; \
                     a plugin mount must not be a prefix of another"
                );
            }
        }
    }
    Ok(plugins)
}

/// The compiled-in plugin catalog. Building it is cheap: manifests and assets
/// are embedded at compile time.
pub fn catalog() -> Result<Vec<Arc<dyn Plugin>>> {
    static CATALOG: OnceLock<Result<Vec<Arc<dyn Plugin>>, String>> = OnceLock::new();
    match CATALOG.get_or_init(|| build_catalog().map_err(|error| format!("{error:#}"))) {
        Ok(plugins) => Ok(plugins.clone()),
        Err(message) => bail!("{message}"),
    }
}

pub fn validate_config(config: &PluginsConfig) -> Result<()> {
    let catalog = catalog()?;
    validate_with_catalog(config, &catalog)
}

fn validate_with_catalog(config: &PluginsConfig, catalog: &[Arc<dyn Plugin>]) -> Result<()> {
    let known: BTreeSet<&str> = catalog.iter().map(|p| p.manifest().id.as_str()).collect();
    let available = known.iter().copied().collect::<Vec<_>>().join(", ");

    let mut installed = BTreeSet::new();
    for id in &config.installed {
        if !known.contains(id.as_str()) {
            bail!(
                "plugins.installed contains unknown plugin id {id:?}; available plugins: {available}"
            );
        }
        if !installed.insert(id.as_str()) {
            bail!("plugins.installed lists {id:?} more than once");
        }
    }

    let mut enabled = BTreeSet::new();
    for id in &config.enabled {
        if !known.contains(id.as_str()) {
            bail!(
                "plugins.enabled contains unknown plugin id {id:?}; available plugins: {available}"
            );
        }
        if !installed.contains(id.as_str()) {
            bail!(
                "plugin {id:?} is enabled but not installed; run `upx plugin install {id}` first"
            );
        }
        if !enabled.insert(id.as_str()) {
            bail!("plugins.enabled lists {id:?} more than once");
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub mount: String,
    pub installed: bool,
    pub enabled: bool,
    /// `enabled`, `disabled` (installed but not mounted) or `available`.
    pub status: String,
    pub public_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginListResponse {
    pub public_base_url: String,
    pub installed: usize,
    pub enabled: usize,
    pub plugins: Vec<PluginInfo>,
}

#[derive(Default)]
struct Registry {
    plugins: Vec<Arc<dyn Plugin>>,
    installed: BTreeSet<String>,
    enabled: BTreeSet<String>,
}

pub struct PluginHost {
    catalog: Vec<Arc<dyn Plugin>>,
    registry: ArcSwap<Registry>,
}

impl fmt::Debug for PluginHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let registry = self.registry.load();
        formatter
            .debug_struct("PluginHost")
            .field("installed", &registry.installed)
            .field("enabled", &registry.enabled)
            .finish()
    }
}

impl PluginHost {
    pub fn new(config: &PluginsConfig) -> Result<Arc<Self>> {
        let catalog = catalog()?;
        validate_with_catalog(config, &catalog)?;
        let host = Arc::new(Self {
            catalog,
            registry: ArcSwap::from_pointee(Registry::default()),
        });
        host.apply(config)?;
        Ok(host)
    }

    /// Replace the active plugin set. Already-open connections keep their
    /// response; the next request observes the new registry.
    pub fn apply(&self, config: &PluginsConfig) -> Result<()> {
        validate_with_catalog(config, &self.catalog)?;
        let installed: BTreeSet<String> = config.installed.iter().cloned().collect();
        let enabled: BTreeSet<String> = config.enabled.iter().cloned().collect();
        let plugins = self
            .catalog
            .iter()
            .filter(|plugin| enabled.contains(&plugin.manifest().id))
            .cloned()
            .collect();
        self.registry.store(Arc::new(Registry {
            plugins,
            installed,
            enabled,
        }));
        Ok(())
    }

    pub fn has(&self, id: &str) -> bool {
        self.catalog.iter().any(|plugin| plugin.manifest().id == id)
    }

    /// Ids in catalog order rather than config order, for stable output.
    pub fn active_ids(&self) -> Vec<String> {
        self.registry
            .load()
            .plugins
            .iter()
            .map(|plugin| plugin.manifest().id.clone())
            .collect()
    }

    pub fn counts(&self) -> (usize, usize) {
        let registry = self.registry.load();
        (registry.installed.len(), registry.enabled.len())
    }

    pub fn list_response(&self, config: &Config) -> PluginListResponse {
        let registry = self.registry.load_full();
        let public_base_url = public::public_base_url(config);
        let plugins = self
            .catalog
            .iter()
            .map(|plugin| {
                let manifest = plugin.manifest();
                let installed = registry.installed.contains(&manifest.id);
                let enabled = registry.enabled.contains(&manifest.id);
                PluginInfo {
                    id: manifest.id.clone(),
                    name: manifest.name.clone(),
                    version: manifest.version.clone(),
                    description: manifest.description.clone(),
                    mount: manifest.mount.clone(),
                    installed,
                    enabled,
                    status: if enabled {
                        "enabled".to_string()
                    } else if installed {
                        "disabled".to_string()
                    } else {
                        "available".to_string()
                    },
                    public_url: format!("{public_base_url}{}", manifest.mount),
                }
            })
            .collect();
        PluginListResponse {
            public_base_url,
            installed: registry.installed.len(),
            enabled: registry.enabled.len(),
            plugins,
        }
    }

    /// Dispatch a request to an enabled plugin. Requests that do not belong to
    /// a plugin are handed back untouched so the proxy fallback can handle them.
    pub async fn dispatch(&self, state: Arc<AppState>, req: Request<Body>) -> DispatchOutcome {
        let registry = self.registry.load_full();
        let path = req.uri().path().to_string();
        let method = req.method().clone();

        if let Some(plugin) = registry
            .plugins
            .iter()
            .find(|plugin| path_matches(&plugin.manifest().mount, &path))
            .cloned()
        {
            let plugin_id = plugin.manifest().id.clone();
            let ctx = PluginContext { state };
            // Catch panics both while constructing the future and while
            // polling it, so one plugin cannot take down the gateway.
            let handler = std::panic::catch_unwind(AssertUnwindSafe(|| plugin.handle(ctx, req)));
            let response = match handler {
                Ok(future) => match AssertUnwindSafe(future).catch_unwind().await {
                    Ok(response) => response,
                    Err(payload) => plugin_panic_response(&plugin_id, payload.as_ref()),
                },
                Err(payload) => plugin_panic_response(&plugin_id, payload.as_ref()),
            };
            tracing::debug!(
                %method,
                %path,
                plugin = %plugin_id,
                status = response.status().as_u16(),
                "plugin request completed"
            );
            return DispatchOutcome::Handled(response);
        }

        if let Some(plugin) = self
            .catalog
            .iter()
            .find(|plugin| path_matches(&plugin.manifest().mount, &path))
        {
            let manifest = plugin.manifest();
            let message = if registry.installed.contains(&manifest.id) {
                format!(
                    "plugin {:?} is installed but not enabled; run `upx plugin enable {}`",
                    manifest.id, manifest.id
                )
            } else {
                format!(
                    "plugin {:?} is not installed; run `upx plugin install {}`",
                    manifest.id, manifest.id
                )
            };
            return DispatchOutcome::Handled(public::json_error(StatusCode::NOT_FOUND, message));
        }

        if path == "/_upx" || path.starts_with(RESERVED_PREFIX) {
            return DispatchOutcome::Handled(public::json_error(
                StatusCode::NOT_FOUND,
                "no plugin is mounted at this path",
            ));
        }

        DispatchOutcome::Pass(req)
    }
}

#[derive(Debug)]
pub enum DispatchOutcome {
    Handled(Response),
    Pass(Request<Body>),
}

pub fn path_matches(mount: &str, path: &str) -> bool {
    path == mount
        || path
            .strip_prefix(mount)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn plugin_panic_response(plugin_id: &str, payload: &(dyn std::any::Any + Send)) -> Response {
    tracing::error!(
        plugin = %plugin_id,
        panic = %panic_message(payload),
        "plugin handler panicked"
    );
    public::json_error(StatusCode::INTERNAL_SERVER_ERROR, "plugin handler failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(installed: &[&str], enabled: &[&str]) -> PluginsConfig {
        PluginsConfig {
            installed: installed.iter().map(|id| id.to_string()).collect(),
            enabled: enabled.iter().map(|id| id.to_string()).collect(),
        }
    }

    #[test]
    fn catalog_manifests_are_unique_and_valid() {
        let plugins = catalog().unwrap();
        assert_eq!(plugins.len(), 2);
        assert!(plugins
            .iter()
            .any(|plugin| plugin.manifest().id == "status-page"));
        assert!(plugins
            .iter()
            .any(|plugin| plugin.manifest().id == "traffic-api"));
    }

    #[test]
    fn validates_installed_and_enabled_state() {
        assert!(validate_config(&PluginsConfig::default()).is_ok());
        assert!(validate_config(&selection(&["status-page"], &["status-page"])).is_ok());
        assert!(validate_config(&selection(&["missing"], &[])).is_err());
        assert!(validate_config(&selection(&[], &["status-page"])).is_err());
        assert!(validate_config(&selection(&["status-page", "status-page"], &[])).is_err());
        assert!(validate_config(&selection(
            &["status-page"],
            &["status-page", "status-page"]
        ))
        .is_err());
    }

    #[test]
    fn rejects_mounts_outside_the_reserved_prefix() {
        let mut manifest = PluginManifest {
            id: "bad".into(),
            name: "Bad".into(),
            version: "1.0.0".into(),
            description: "bad".into(),
            mount: "/http:".into(),
        };
        assert!(manifest.validate().is_err());
        manifest.mount = "/_upx/bad".into();
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn matches_only_path_boundaries() {
        assert!(path_matches("/_upx/status", "/_upx/status"));
        assert!(path_matches("/_upx/status", "/_upx/status/api/live"));
        assert!(!path_matches("/_upx/status", "/_upx/status-page"));
        assert!(!path_matches("/_upx/status", "/_upx"));
    }

    #[test]
    fn host_swaps_enabled_plugins() {
        let host = PluginHost::new(&PluginsConfig::default()).unwrap();
        assert!(host.active_ids().is_empty());
        host.apply(&selection(&["status-page"], &["status-page"]))
            .unwrap();
        assert_eq!(host.active_ids(), vec!["status-page".to_string()]);
        host.apply(&selection(&["status-page"], &[])).unwrap();
        assert!(host.active_ids().is_empty());
    }
}
