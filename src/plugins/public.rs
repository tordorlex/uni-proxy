//! Small response, query and payload helpers shared by public plugins.

use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, REFERRER_POLICY,
};
use axum::http::{HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use serde::Serialize;
use serde_json::json;

use crate::config::Config;
use crate::gateway::AppState;
use crate::traffic::resolve_period;
use crate::traffic::storage::{GroupBy, TrafficReport};

pub const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";
pub const TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

#[derive(Debug)]
pub struct PublicError {
    pub status: StatusCode,
    pub message: String,
}

impl PublicError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }
}

pub fn json<T: Serialize>(value: &T) -> Response {
    json_status(StatusCode::OK, value)
}

pub fn json_status<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|error| {
        serde_json::to_vec(&json!({ "error": format!("failed to encode response: {error}") }))
            .unwrap_or_else(|_| b"{\"error\":\"failed to encode response\"}".to_vec())
    });
    base_response(status, JSON_CONTENT_TYPE, body)
}

pub fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    json_status(status, &json!({ "error": message.into() }))
}

pub fn html(body: &'static str) -> Response {
    let mut response = base_response(StatusCode::OK, HTML_CONTENT_TYPE, body.as_bytes().to_vec());
    let headers = response.headers_mut();
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
             connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'",
        ),
    );
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

pub fn text(status: StatusCode, content_type: &'static str, body: impl Into<String>) -> Response {
    base_response(status, content_type, body.into().into_bytes())
}

pub fn method_not_allowed(allow: &'static str) -> Response {
    let mut response = json_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "method not allowed; use GET or HEAD",
    );
    response
        .headers_mut()
        .insert("allow", HeaderValue::from_static(allow));
    response
}

fn base_response(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, body.len())
        .header(CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// HEAD responses keep the GET headers (including Content-Length) but carry no
/// body, which is the expected HTTP semantics for public dashboards.
pub fn finish_read_request(method: &Method, response: Response) -> Response {
    if method == Method::HEAD {
        let (parts, _) = response.into_parts();
        Response::from_parts(parts, Body::empty())
    } else {
        response
    }
}

pub fn with_cors(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("accept, content-type"),
    );
    headers.insert("access-control-max-age", HeaderValue::from_static("600"));
    response
}

pub fn is_read_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
}

/// Extract a query parameter and percent-decode it. The parameter list is tiny
/// (period/group_by/target/limit), so a full form decoder is unnecessary.
pub fn query_param(uri: &Uri, key: &str) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(raw_key) == key {
            return Some(percent_decode(raw_value));
        }
    }
    None
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = hex_value(bytes[index + 1]);
                let low = hex_value(bytes[index + 2]);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        index += 3;
                    }
                    _ => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn parse_limit(uri: &Uri, default: usize, max: usize) -> Result<usize, PublicError> {
    match query_param(uri, "limit") {
        None => Ok(default.clamp(1, max)),
        Some(raw) => raw
            .parse::<usize>()
            .map(|value| value.clamp(1, max))
            .map_err(|_| PublicError::bad_request("limit must be a positive integer")),
    }
}

/// Public origin used in CLI output. Falls back to a loopback-friendly URL
/// when the gateway listens on a wildcard address.
pub fn public_base_url(config: &Config) -> String {
    if let Some(base) = config.public_base_url() {
        return base.to_string();
    }
    let scheme = if config.server.tls.is_some() {
        "https"
    } else {
        "http"
    };
    let host = match config.server.host.trim() {
        "0.0.0.0" | "" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        value if value.contains(':') && !value.starts_with('[') => format!("[{value}]"),
        value => value.to_string(),
    };
    format!("{scheme}://{host}:{}", config.server.port)
}

#[derive(Clone, Debug, Serialize)]
pub struct LivePayload {
    pub status: &'static str,
    pub version: &'static str,
    pub uptime_secs: u64,
    pub started_at: i64,
    pub generated_at: i64,
    pub requests_total: u64,
    pub upload_bytes_total: u64,
    pub download_bytes_total: u64,
    pub active_connections: u64,
    pub active_http: u64,
    pub active_sse: u64,
    pub active_websocket: u64,
    pub requests_per_sec: f64,
    pub traffic_persistence: bool,
    pub enabled_plugins: Vec<String>,
}

impl LivePayload {
    pub fn collect(state: &AppState) -> Self {
        let snapshot = state.traffic.live_snapshot();
        Self {
            status: "running",
            version: crate::VERSION,
            uptime_secs: state.started_at.elapsed().as_secs(),
            started_at: state.started_wall.timestamp(),
            generated_at: chrono::Utc::now().timestamp(),
            requests_total: snapshot.requests_total,
            upload_bytes_total: snapshot.upload_bytes_total,
            download_bytes_total: snapshot.download_bytes_total,
            active_connections: snapshot.active_connections,
            active_http: snapshot.active_http,
            active_sse: snapshot.active_sse,
            active_websocket: snapshot.active_websocket,
            requests_per_sec: snapshot.requests_per_sec,
            traffic_persistence: state.traffic.persistence_enabled(),
            enabled_plugins: state.plugins.active_ids(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TrafficPayload {
    pub persistence: bool,
    pub period: String,
    pub group_by: GroupBy,
    pub target: Option<String>,
    pub limit: usize,
    pub truncated: bool,
    pub report: Option<TrafficReport>,
}

pub async fn collect_traffic(
    state: &Arc<AppState>,
    period_raw: &str,
    group_by_raw: &str,
    target: Option<&str>,
    limit: usize,
) -> Result<TrafficPayload, PublicError> {
    let period =
        resolve_period(period_raw).map_err(|error| PublicError::bad_request(error.to_string()))?;
    let group_by = match group_by_raw.trim() {
        "" => GroupBy::Target,
        raw => GroupBy::parse(raw)
            .ok_or_else(|| PublicError::bad_request("group_by must be target, protocol or none"))?,
    };
    let target = target.map(str::trim).filter(|value| !value.is_empty());
    let limit = limit.clamp(1, 200);

    if !state.traffic.persistence_enabled() {
        return Ok(TrafficPayload {
            persistence: false,
            period: period.label,
            group_by,
            target: target.map(str::to_string),
            limit,
            truncated: false,
            report: None,
        });
    }

    let mut report = state
        .traffic
        .report(&period, target, group_by)
        .await
        .map_err(|error| PublicError::unavailable(format!("traffic report failed: {error}")))?;
    let truncated = report.rows.len() > limit;
    if truncated {
        report.rows.truncate(limit);
    }

    Ok(TrafficPayload {
        persistence: true,
        period: report.period.clone(),
        group_by: report.group_by,
        target: target.map(str::to_string),
        limit,
        truncated,
        report: Some(report),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_query_parameters() {
        let uri: Uri = "/x?period=24h&target=a%2Eb&x=hello+world".parse().unwrap();
        assert_eq!(query_param(&uri, "period").as_deref(), Some("24h"));
        assert_eq!(query_param(&uri, "target").as_deref(), Some("a.b"));
        assert_eq!(query_param(&uri, "x").as_deref(), Some("hello world"));
        assert_eq!(query_param(&uri, "missing"), None);
    }

    #[test]
    fn public_base_url_handles_wildcards() {
        let mut config = Config::default();
        config.server.host = "0.0.0.0".into();
        config.server.port = 18080;
        assert_eq!(public_base_url(&config), "http://127.0.0.1:18080");

        config.server.host = "::".into();
        assert_eq!(public_base_url(&config), "http://[::1]:18080");

        config.server.public_base_url = Some("https://proxy.example.com".into());
        assert_eq!(public_base_url(&config), "https://proxy.example.com");
    }
}
