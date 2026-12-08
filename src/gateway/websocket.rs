use std::sync::Arc;
use std::time::Duration;

use axum::body::Body as AxumBody;
use axum::http::{Request, Response, StatusCode};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;

use crate::error::GatewayError;
use crate::gateway::headers;
use crate::gateway::target::Target;
use crate::gateway::AppState;
use crate::traffic::counter::Protocol;
use crate::traffic::stream::{empty_body, CountingBody, CountingIo, IdleTimeoutIo};

/// Perform the HTTP/1.1 upgrade on both sides, then hand the raw byte streams
/// to `copy_bidirectional`. No WebSocket frame parsing or re-encoding occurs.
pub async fn proxy(
    state: Arc<AppState>,
    mut req: Request<AxumBody>,
    target: Target,
) -> Result<Response<AxumBody>, GatewayError> {
    let cfg = state.current_config();
    let security = state.current_security();
    security.authorize(&target.host, target.port)?;

    if !headers::is_websocket_upgrade(req.headers()) {
        return Err(GatewayError::BadRequest(
            "WebSocket target paths require a valid Upgrade: websocket handshake".to_string(),
        ));
    }
    if req.method() != http::Method::GET {
        return Err(GatewayError::BadRequest(
            "WebSocket handshakes must use GET".to_string(),
        ));
    }

    let (traffic, active) = state
        .traffic
        .record_request(&target.host, Protocol::WebSocket);

    // Grab the downstream upgrade future before consuming/borrowing headers.
    let downstream_upgrade = hyper::upgrade::on(&mut req);
    let request_headers = headers::request_headers(req.headers(), &target, true);

    let upstream_uri = target.upstream_uri()?;
    let upstream_io = state.connector.connect_tunnel(&upstream_uri).await?;

    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(upstream_io))
        .await
        .map_err(|error| {
            GatewayError::BadGateway(format!("upstream WebSocket handshake failed: {error}"))
        })?;
    tokio::spawn(async move {
        if let Err(error) = connection.with_upgrades().await {
            tracing::debug!(%error, "upstream WebSocket connection closed");
        }
    });

    let mut upstream_request = Request::builder()
        .method(http::Method::GET)
        .uri(upstream_uri)
        .version(http::Version::HTTP_11)
        .body(empty_body())
        .map_err(|error| {
            GatewayError::Internal(format!(
                "could not build WebSocket upgrade request: {error}"
            ))
        })?;
    *upstream_request.headers_mut() = request_headers;

    let header_timeout = Duration::from_secs(cfg.timeouts.response_header_secs);
    let mut upstream_response =
        tokio::time::timeout(header_timeout, sender.send_request(upstream_request))
            .await
            .map_err(|_| {
                GatewayError::GatewayTimeout(
                    "timed out waiting for upstream WebSocket handshake".into(),
                )
            })?
            .map_err(|error| {
                GatewayError::BadGateway(format!("upstream WebSocket upgrade failed: {error}"))
            })?;

    if upstream_response.status() != StatusCode::SWITCHING_PROTOCOLS {
        // Pass a non-101 handshake response through so clients can see the
        // upstream's error status and body.
        let status = upstream_response.status();
        let response_headers = headers::response_headers(upstream_response.headers(), false);
        let idle = Duration::from_secs(cfg.timeouts.body_idle_secs);
        let body =
            CountingBody::response(upstream_response.into_body(), traffic, active, Some(idle));
        let mut builder = Response::builder().status(status);
        if let Some(headers) = builder.headers_mut() {
            *headers = response_headers;
        }
        return builder.body(AxumBody::new(body)).map_err(|error| {
            GatewayError::Internal(format!("could not build WebSocket error response: {error}"))
        });
    }

    let upstream_upgrade = hyper::upgrade::on(&mut upstream_response);
    let response_headers = headers::response_headers(upstream_response.headers(), true);

    let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    if let Some(headers) = builder.headers_mut() {
        *headers = response_headers;
    }
    let response = builder.body(AxumBody::empty()).map_err(|error| {
        GatewayError::Internal(format!("could not build WebSocket 101 response: {error}"))
    })?;

    let idle_secs = cfg.timeouts.websocket_idle_secs;
    tokio::spawn(run_tunnel(
        downstream_upgrade,
        upstream_upgrade,
        traffic,
        active,
        Duration::from_secs(idle_secs),
    ));

    Ok(response)
}

async fn run_tunnel(
    downstream_upgrade: OnUpgrade,
    upstream_upgrade: OnUpgrade,
    traffic: crate::traffic::counter::TrafficHandle,
    active: crate::traffic::counter::ActiveGuard,
    idle: Duration,
) {
    let downstream = match downstream_upgrade.await {
        Ok(upgraded) => upgraded,
        Err(error) => {
            tracing::debug!(%error, "downstream WebSocket upgrade failed");
            return;
        }
    };
    let upstream = match upstream_upgrade.await {
        Ok(upgraded) => upgraded,
        Err(error) => {
            tracing::debug!(%error, "upstream WebSocket upgrade failed");
            return;
        }
    };

    let mut downstream = TokioIo::new(downstream);
    let upstream = TokioIo::new(upstream);
    let upstream = CountingIo::new(upstream, traffic);
    let mut upstream = IdleTimeoutIo::new(upstream, idle);

    match tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await {
        Ok((from_client, from_upstream)) => {
            tracing::debug!(from_client, from_upstream, "WebSocket tunnel closed");
        }
        Err(error) => {
            tracing::debug!(%error, "WebSocket tunnel ended with an error");
        }
    }
    drop(active);
}
