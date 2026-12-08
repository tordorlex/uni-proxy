use std::collections::HashSet;

use axum::http::header::{
    CONNECTION, CONTENT_TYPE, HOST, LOCATION, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER,
    TRANSFER_ENCODING, UPGRADE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use crate::config::RedirectPolicy;
use crate::gateway::target::Target;

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

/// Headers that must never be forwarded to an upstream.
fn hop_by_hop_names(headers: &HeaderMap) -> HashSet<HeaderName> {
    let mut names: HashSet<HeaderName> = HOP_BY_HOP
        .iter()
        .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
        .collect();

    // RFC 9110: every token listed in Connection is itself hop-by-hop.
    if let Some(value) = headers.get(CONNECTION) {
        if let Ok(value) = value.to_str() {
            for token in value.split(',') {
                if let Ok(name) = HeaderName::from_bytes(token.trim().as_bytes()) {
                    names.insert(name);
                }
            }
        }
    }
    names
}

/// Build the upstream request headers.
pub fn request_headers(src: &HeaderMap, target: &Target, websocket: bool) -> HeaderMap {
    let drop_names = hop_by_hop_names(src);
    let mut dst = HeaderMap::with_capacity(src.len() + 2);

    for (name, value) in src {
        if name == HOST || drop_names.contains(name) {
            continue;
        }
        if !websocket
            && (name == UPGRADE
                || name == CONNECTION
                || name == PROXY_AUTHORIZATION
                || name == PROXY_AUTHENTICATE
                || name == TE
                || name == TRAILER
                || name == TRANSFER_ENCODING)
        {
            continue;
        }
        dst.append(name.clone(), value.clone());
    }

    if let Ok(host) = HeaderValue::from_str(&target.host_header()) {
        dst.insert(HOST, host);
    }
    if websocket {
        dst.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        dst.insert(UPGRADE, HeaderValue::from_static("websocket"));
    }
    dst
}

/// Build downstream response headers. `websocket` keeps the 101 upgrade
/// headers that are technically hop-by-hop.
pub fn response_headers(src: &HeaderMap, websocket: bool) -> HeaderMap {
    let drop_names = hop_by_hop_names(src);
    let mut dst = HeaderMap::with_capacity(src.len());
    for (name, value) in src {
        if drop_names.contains(name) {
            continue;
        }
        if websocket
            && (name == CONNECTION
                || name == UPGRADE
                || name.as_str().starts_with("sec-websocket-"))
        {
            dst.append(name.clone(), value.clone());
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
    if websocket {
        dst.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        dst.insert(UPGRADE, HeaderValue::from_static("websocket"));
    }
    dst
}

/// Return the client-visible origin, used to prefix rewritten redirects.
pub fn request_origin(
    headers: &HeaderMap,
    public_base_url: Option<&str>,
    native_tls: bool,
) -> String {
    if let Some(base) = public_base_url {
        return base.trim_end_matches('/').to_string();
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| *value == "http" || *value == "https")
        .unwrap_or(if native_tls { "https" } else { "http" });
    let host = headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

/// Apply the configured redirect policy to a Location header.
pub fn rewrite_location(
    location: &str,
    target: &Target,
    client_origin: &str,
    policy: RedirectPolicy,
) -> Option<String> {
    if policy == RedirectPolicy::None {
        return None;
    }
    let base = client_origin.trim_end_matches('/');
    let lower = location.to_ascii_lowercase();

    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(format!("{base}/{location}"));
    }
    if location.starts_with("//") {
        return Some(format!("{base}/{}:{location}", target.scheme));
    }
    if location.starts_with('/') {
        return Some(format!("{base}/{}{location}", target.origin()));
    }
    // Relative paths and query-only redirects already resolve inside the
    // path-prefixed proxy URL; leave them untouched.
    None
}

/// Rewrite a response's Location header in place.
pub fn apply_redirect_rewrite(
    status: StatusCode,
    headers: &mut HeaderMap,
    target: &Target,
    client_origin: &str,
    policy: RedirectPolicy,
) -> bool {
    if !status.is_redirection() {
        return false;
    }
    let Some(location) = headers.get(LOCATION) else {
        return false;
    };
    let Ok(location) = location.to_str() else {
        return false;
    };
    let Some(rewritten) = rewrite_location(location, target, client_origin, policy) else {
        return false;
    };
    let Ok(value) = HeaderValue::from_str(&rewritten) else {
        return false;
    };
    headers.insert(LOCATION, value);
    true
}

/// Whether a request carries a valid HTTP/1.1 WebSocket upgrade.
pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let upgrade = headers
        .get(UPGRADE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !upgrade {
        return false;
    }
    headers
        .get(CONNECTION)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
        .unwrap_or(false)
}

pub fn is_sse(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .map(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn strips_hop_by_hop_and_connection_tokens() {
        let src = header_map(&[
            ("authorization", "Bearer secret"),
            ("connection", "keep-alive, x-remove-me"),
            ("x-remove-me", "1"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("x-keep", "yes"),
            ("host", "old.example"),
        ]);
        let target = Target::from_path_and_query("/https://api.example.com/v1").unwrap();
        let out = request_headers(&src, &target, false);
        assert_eq!(out.get("authorization").unwrap(), "Bearer secret");
        assert_eq!(out.get("x-keep").unwrap(), "yes");
        assert_eq!(out.get("host").unwrap(), "api.example.com");
        assert!(out.get("connection").is_none());
        assert!(out.get("x-remove-me").is_none());
        assert!(out.get("keep-alive").is_none());
        assert!(out.get("transfer-encoding").is_none());
    }

    #[test]
    fn websocket_keeps_upgrade_headers() {
        let src = header_map(&[
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "abc"),
            ("sec-websocket-version", "13"),
        ]);
        let target = Target::from_path_and_query("/wss://api.example.com/ws").unwrap();
        let out = request_headers(&src, &target, true);
        assert_eq!(out.get("connection").unwrap(), "Upgrade");
        assert_eq!(out.get("upgrade").unwrap(), "websocket");
        assert_eq!(out.get("sec-websocket-key").unwrap(), "abc");
    }

    #[test]
    fn redirect_rewrite_forms() {
        let target = Target::from_path_and_query("/https://api.example.com/v1/x").unwrap();
        assert_eq!(
            rewrite_location(
                "https://other.example/a?b=1",
                &target,
                "https://proxy.example.com",
                RedirectPolicy::Rewrite
            )
            .unwrap(),
            "https://proxy.example.com/https://other.example/a?b=1"
        );
        assert_eq!(
            rewrite_location(
                "/login",
                &target,
                "https://proxy.example.com",
                RedirectPolicy::Rewrite
            )
            .unwrap(),
            "https://proxy.example.com/https://api.example.com/login"
        );
        assert_eq!(
            rewrite_location(
                "next",
                &target,
                "https://proxy.example.com",
                RedirectPolicy::Rewrite
            ),
            None
        );
        assert_eq!(
            rewrite_location(
                "/login",
                &target,
                "https://proxy.example.com",
                RedirectPolicy::None
            ),
            None
        );
    }

    #[test]
    fn origin_uses_native_tls_and_forwarded_proto() {
        let map = header_map(&[("host", "proxy.example.com")]);
        assert_eq!(
            request_origin(&map, None, true),
            "https://proxy.example.com"
        );
        assert_eq!(
            request_origin(&map, None, false),
            "http://proxy.example.com"
        );
        let forwarded = header_map(&[
            ("host", "proxy.example.com"),
            ("x-forwarded-proto", "https"),
        ]);
        assert_eq!(
            request_origin(&forwarded, None, false),
            "https://proxy.example.com"
        );
        assert_eq!(
            request_origin(&map, Some("https://public.example"), false),
            "https://public.example"
        );
    }

    #[test]
    fn websocket_upgrade_detection() {
        assert!(is_websocket_upgrade(&header_map(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
        ])));
        assert!(!is_websocket_upgrade(&header_map(&[
            ("connection", "keep-alive"),
            ("upgrade", "websocket"),
        ])));
        assert!(!is_websocket_upgrade(&header_map(&[
            ("connection", "Upgrade"),
            ("upgrade", "h2c"),
        ])));
    }

    #[test]
    fn sse_detection() {
        assert!(is_sse(&header_map(&[(
            "content-type",
            "text/event-stream; charset=utf-8"
        )])));
        assert!(!is_sse(&header_map(&[(
            "content-type",
            "application/json"
        )])));
    }
}
