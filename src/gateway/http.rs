use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body as AxumBody;
use axum::extract::State;
use axum::http::header::ACCEPT;
use axum::http::{Request, Response};
use axum::response::IntoResponse;
use axum::routing::Router;

use crate::error::GatewayError;
use crate::gateway::connector::ConnectError;
use crate::gateway::headers;
use crate::gateway::target::Target;
use crate::gateway::websocket;
use crate::gateway::AppState;
use crate::plugins::DispatchOutcome;
use crate::traffic::counter::Protocol;
use crate::traffic::stream::CountingBody;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().fallback(handle).with_state(state)
}

async fn handle(State(state): State<Arc<AppState>>, req: Request<AxumBody>) -> Response<AxumBody> {
    let method = req.method().clone();
    let started = Instant::now();

    // Enabled plugins own their public path prefixes and are dispatched before
    // proxy target parsing, so plugin traffic is never counted as proxy usage.
    let req = match state.plugins.dispatch(state.clone(), req).await {
        DispatchOutcome::Handled(response) => return response,
        DispatchOutcome::Pass(req) => req,
    };

    let target_for_log = req
        .uri()
        .path_and_query()
        .and_then(|path| Target::from_path_and_query(path.as_str()).ok())
        .map(|target| target.host);

    let response = match dispatch(state, req).await {
        Ok(response) => response,
        Err(error) => {
            if error.status().is_server_error() {
                tracing::warn!(
                    %method,
                    host = target_for_log.as_deref().unwrap_or("-"),
                    status = error.status().as_u16(),
                    "proxy request failed: {error}"
                );
            } else {
                tracing::debug!(
                    %method,
                    host = target_for_log.as_deref().unwrap_or("-"),
                    status = error.status().as_u16(),
                    "proxy request rejected: {error}"
                );
            }
            error.into_response()
        }
    };

    tracing::debug!(
        %method,
        host = target_for_log.as_deref().unwrap_or("-"),
        status = response.status().as_u16(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "proxy request completed"
    );
    response
}

async fn dispatch(
    state: Arc<AppState>,
    req: Request<AxumBody>,
) -> Result<Response<AxumBody>, GatewayError> {
    let cfg = state.current_config();
    let target = Target::from_uri(req.uri())?;

    if target.scheme.is_websocket() {
        if !cfg.proxy.websocket {
            return Err(GatewayError::Forbidden(
                "WebSocket proxying is disabled".to_string(),
            ));
        }
        return websocket::proxy(state, req, target).await;
    }

    // Whitelist and port checks happen before DNS work.
    let security = state.current_security();
    security.authorize(&target.host, target.port)?;

    let client_origin = headers::request_origin(
        req.headers(),
        cfg.public_base_url(),
        cfg.server.tls.is_some(),
    );
    let protocol = protocol_from_request(req.headers());
    let (traffic, active) = state.traffic.record_request(&target.host, protocol);

    let upstream_uri = target.upstream_uri()?;
    let request_headers = headers::request_headers(req.headers(), &target, false);
    let method = req.method().clone();
    let body = CountingBody::request(req.into_body(), traffic.clone());

    let mut upstream = Request::builder()
        .method(method)
        .uri(upstream_uri)
        .body(body)
        .map_err(|error| {
            GatewayError::BadRequest(format!("could not build upstream request: {error}"))
        })?;
    *upstream.headers_mut() = request_headers;

    let header_timeout = Duration::from_secs(cfg.timeouts.response_header_secs);
    let upstream_response =
        tokio::time::timeout(header_timeout, state.http_client.request(upstream))
            .await
            .map_err(|_| {
                GatewayError::GatewayTimeout(
                    "timed out waiting for upstream response headers".into(),
                )
            })?
            .map_err(map_client_error)?;

    let status = upstream_response.status();
    let upstream_headers = upstream_response.headers().clone();
    let is_sse = headers::is_sse(&upstream_headers);
    let mut response_headers = headers::response_headers(&upstream_headers, false);

    headers::apply_redirect_rewrite(
        status,
        &mut response_headers,
        &target,
        &client_origin,
        cfg.proxy.redirect_policy,
    );

    let idle_secs = if is_sse {
        cfg.timeouts.sse_idle_secs
    } else {
        cfg.timeouts.body_idle_secs
    };
    let response_body = CountingBody::response(
        upstream_response.into_body(),
        traffic,
        active,
        Some(Duration::from_secs(idle_secs)),
    );

    let mut builder = Response::builder().status(status);
    if let Some(headers) = builder.headers_mut() {
        *headers = response_headers;
    }
    builder.body(AxumBody::new(response_body)).map_err(|error| {
        GatewayError::Internal(format!("could not build downstream response: {error}"))
    })
}

fn protocol_from_request(headers: &axum::http::HeaderMap) -> Protocol {
    let accepts_sse = headers
        .get(ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false);
    if accepts_sse {
        Protocol::Sse
    } else {
        Protocol::Http
    }
}

fn map_client_error(error: hyper_util::client::legacy::Error) -> GatewayError {
    use std::error::Error as _;

    let mut source: Option<&(dyn std::error::Error + 'static)> = error.source();
    while let Some(current) = source {
        if let Some(connect) = current.downcast_ref::<ConnectError>() {
            return match connect {
                ConnectError::NotAuthorized(_)
                | ConnectError::BlockedAddress { .. }
                | ConnectError::NoAddresses { .. } => GatewayError::Forbidden(connect.to_string()),
                ConnectError::Timeout => {
                    GatewayError::GatewayTimeout("upstream connection timed out".to_string())
                }
                _ => GatewayError::BadGateway(connect.to_string()),
            };
        }
        source = current.source();
    }

    let message = error.to_string();
    if message.contains("timed out") {
        GatewayError::GatewayTimeout(message)
    } else {
        GatewayError::BadGateway(format!("upstream request failed: {message}"))
    }
}
