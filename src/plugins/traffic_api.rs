//! Public JSON traffic API plugin.
//!
//! Unlike the status page, this plugin exposes a CORS-enabled machine-readable
//! API that external dashboards or scripts can poll. It reads the same traffic
//! collector and SQLite aggregates as `upx traffic`.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, Uri};
use axum::response::Response;
use serde_json::json;

use super::public;
use super::{Plugin, PluginContext, PluginFuture, PluginManifest};
use crate::gateway::AppState;

const MANIFEST: &str = include_str!("../../plugins/traffic-api/plugin.toml");

pub struct TrafficApiPlugin {
    manifest: PluginManifest,
}

impl TrafficApiPlugin {
    pub fn load() -> Result<Self> {
        let manifest = super::load_manifest(MANIFEST, "plugins/traffic-api/plugin.toml")
            .context("failed to load the traffic-api plugin")?;
        Ok(Self { manifest })
    }
}

impl Plugin for TrafficApiPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn handle(&self, ctx: PluginContext, req: Request<Body>) -> PluginFuture {
        let manifest = self.manifest.clone();
        Box::pin(serve(ctx.state, req, manifest))
    }
}

async fn serve(state: Arc<AppState>, req: Request<Body>, manifest: PluginManifest) -> Response {
    let method = req.method().clone();

    if method == Method::OPTIONS {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        return public::with_cors(response);
    }
    if !public::is_read_method(&method) {
        return public::with_cors(public::method_not_allowed("GET, HEAD, OPTIONS"));
    }

    let sub = req
        .uri()
        .path()
        .strip_prefix(&manifest.mount)
        .unwrap_or("")
        .to_string();

    let response = match sub.as_str() {
        "" | "/" => public::json(&json!({
            "name": manifest.name,
            "version": manifest.version,
            "gateway_version": crate::VERSION,
            "description": manifest.description,
            "mount": manifest.mount,
            "endpoints": {
                "live": format!("{}/live", manifest.mount),
                "report": format!("{}/report?period=today&group_by=target&limit=50", manifest.mount),
                "health": format!("{}/healthz", manifest.mount),
            },
            "periods": ["today", "month", "all", "1h", "24h", "7d", "30d"],
            "group_by": ["target", "protocol", "none"],
        })),
        "/live" => public::json(&public::LivePayload::collect(&state)),
        "/report" | "/traffic" => report_response(&state, req.uri().clone()).await,
        "/healthz" => public::json(&json!({
            "status": "ok",
            "plugin": "traffic-api",
            "version": crate::VERSION,
        })),
        _ => public::json_error(
            StatusCode::NOT_FOUND,
            "not found; available endpoints: /live, /report, /healthz",
        ),
    };
    public::with_cors(public::finish_read_request(&method, response))
}

async fn report_response(state: &Arc<AppState>, uri: Uri) -> Response {
    let limit = match public::parse_limit(&uri, 100, 200) {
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
