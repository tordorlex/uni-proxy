//! Public status page plugin.
//!
//! The dashboard is a single self-contained HTML document (no external CDN),
//! backed by two read-only JSON endpoints. It is intentionally public: deploy
//! it behind an ACL if upstream names or traffic volume are sensitive.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::{Request, StatusCode, Uri};
use axum::response::Response;
use serde_json::json;

use super::public;
use super::{Plugin, PluginContext, PluginFuture, PluginManifest};
use crate::gateway::AppState;

const INDEX_HTML: &str = include_str!("../../plugins/status-page/index.html");
const MANIFEST: &str = include_str!("../../plugins/status-page/plugin.toml");

pub struct StatusPagePlugin {
    manifest: PluginManifest,
}

impl StatusPagePlugin {
    pub fn load() -> Result<Self> {
        let manifest = super::load_manifest(MANIFEST, "plugins/status-page/plugin.toml")
            .context("failed to load the status-page plugin")?;
        Ok(Self { manifest })
    }
}

impl Plugin for StatusPagePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn handle(&self, ctx: PluginContext, req: Request<Body>) -> PluginFuture {
        let mount = self.manifest.mount.clone();
        Box::pin(serve(ctx.state, req, mount))
    }
}

async fn serve(state: Arc<AppState>, req: Request<Body>, mount: String) -> Response {
    let method = req.method().clone();
    if !public::is_read_method(&method) {
        return public::method_not_allowed("GET, HEAD");
    }

    let sub = req
        .uri()
        .path()
        .strip_prefix(&mount)
        .unwrap_or("")
        .to_string();

    let response = match sub.as_str() {
        "" | "/" => public::html(INDEX_HTML),
        "/api/live" => public::json(&public::LivePayload::collect(&state)),
        "/api/traffic" => traffic_response(&state, req.uri().clone()).await,
        "/healthz" => public::json(&json!({
            "status": "ok",
            "plugin": "status-page",
            "version": crate::VERSION,
        })),
        _ => public::json_error(
            StatusCode::NOT_FOUND,
            "not found; available endpoints: /api/live, /api/traffic, /healthz",
        ),
    };
    public::finish_read_request(&method, response)
}

async fn traffic_response(state: &Arc<AppState>, uri: Uri) -> Response {
    let limit = match public::parse_limit(&uri, 50, 200) {
        Ok(limit) => limit,
        Err(error) => return public::json_error(error.status, error.message),
    };
    let period = public::query_param(&uri, "period").unwrap_or_else(|| "today".to_string());
    let group_by = public::query_param(&uri, "group_by").unwrap_or_else(|| "target".to_string());
    let target = public::query_param(&uri, "target");

    match public::collect_traffic(state, &period, &group_by, target.as_deref(), limit).await {
        Ok(payload) => public::json(&payload),
        Err(error) => public::json_error(error.status, error.message),
    }
}
