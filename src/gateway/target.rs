use std::fmt;
use std::net::IpAddr;

use http::Uri;

use crate::error::GatewayError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetScheme {
    Http,
    Https,
    Ws,
    Wss,
}

impl TargetScheme {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            "ws" => Some(Self::Ws),
            "wss" => Some(Self::Wss),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Ws => "ws",
            Self::Wss => "wss",
        }
    }

    /// Scheme used on the wire when connecting upstream.
    pub fn upstream_scheme(self) -> &'static str {
        match self {
            Self::Http | Self::Ws => "http",
            Self::Https | Self::Wss => "https",
        }
    }

    pub fn is_websocket(self) -> bool {
        matches!(self, Self::Ws | Self::Wss)
    }

    pub fn is_tls(self) -> bool {
        matches!(self, Self::Https | Self::Wss)
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Http | Self::Ws => 80,
            Self::Https | Self::Wss => 443,
        }
    }
}

impl fmt::Display for TargetScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated target extracted from the path prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub scheme: TargetScheme,
    pub host: String,
    pub port: u16,
    pub explicit_port: bool,
    pub path_and_query: String,
}

impl Target {
    pub fn from_path_and_query(raw: &str) -> Result<Self, GatewayError> {
        let path = raw.split('?').next().unwrap_or(raw);
        let raw = raw.strip_prefix('/').unwrap_or(raw);
        let Some((scheme_raw, rest)) = raw.split_once("://") else {
            return Err(GatewayError::BadRequest(format!(
                "missing target URL; use /http://host/path, /https://host/path, /ws://host/path or /wss://host/path (got {path})"
            )));
        };
        let scheme = TargetScheme::parse(scheme_raw).ok_or_else(|| {
            GatewayError::BadRequest(format!(
                "unsupported target scheme {scheme_raw:?}; only http, https, ws and wss are allowed"
            ))
        })?;

        if rest.is_empty() {
            return Err(GatewayError::BadRequest(
                "target URL is missing a host".to_string(),
            ));
        }

        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() {
            return Err(GatewayError::BadRequest(
                "target URL is missing a host".to_string(),
            ));
        }
        if authority.contains('@') {
            return Err(GatewayError::BadRequest(
                "target URL must not contain user information".to_string(),
            ));
        }

        let (host, port, explicit_port) = parse_authority(authority, scheme.default_port())?;
        let host = normalize_host(&host)?;

        let mut path_and_query = rest[authority_end..].to_string();
        if path_and_query.is_empty() {
            path_and_query.push('/');
        } else if path_and_query.starts_with('?') {
            path_and_query.insert(0, '/');
        }
        if !path_and_query.starts_with('/') {
            return Err(GatewayError::BadRequest("invalid target path".to_string()));
        }
        if path_and_query.contains('#') {
            return Err(GatewayError::BadRequest(
                "target URL must not contain a fragment".to_string(),
            ));
        }
        validate_percent_encoding(&path_and_query)?;
        // Validate the resulting upstream URI now, so errors are reported as a
        // client error before any DNS or connection work happens.
        let uri = format!(
            "{}://{}{}",
            scheme.upstream_scheme(),
            authority_for_uri(&host, port, scheme),
            path_and_query
        );
        uri.parse::<Uri>()
            .map_err(|_| GatewayError::BadRequest("target URL is not a valid URI".to_string()))?;

        Ok(Self {
            scheme,
            host,
            port,
            explicit_port,
            path_and_query,
        })
    }

    pub fn from_uri(uri: &Uri) -> Result<Self, GatewayError> {
        let raw = uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or_else(|| uri.path());
        Self::from_path_and_query(raw)
    }

    pub fn default_port(&self) -> u16 {
        self.scheme.default_port()
    }

    pub fn is_ip_literal(&self) -> bool {
        self.host.parse::<IpAddr>().is_ok()
    }

    pub fn host_header(&self) -> String {
        if self.port == self.scheme.default_port() {
            bracket_ipv6(&self.host)
        } else {
            format!("{}:{}", bracket_ipv6(&self.host), self.port)
        }
    }

    pub fn upstream_uri(&self) -> Result<Uri, GatewayError> {
        let authority = authority_for_uri(&self.host, self.port, self.scheme);
        format!(
            "{}://{}{}",
            self.scheme.upstream_scheme(),
            authority,
            self.path_and_query
        )
        .parse()
        .map_err(|_| GatewayError::BadRequest("target URL is not a valid URI".to_string()))
    }

    /// The original absolute target URL, e.g. `https://api.example.com/v1`.
    pub fn absolute_url(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme,
            authority_for_uri(&self.host, self.port, self.scheme),
            self.path_and_query
        )
    }

    /// The path prefix clients use to reach this target.
    pub fn proxy_path(&self) -> String {
        format!("/{}", self.absolute_url())
    }

    pub fn origin(&self) -> String {
        format!(
            "{}://{}",
            self.scheme,
            authority_for_uri(&self.host, self.port, self.scheme)
        )
    }

    pub fn protocol_label(&self) -> &'static str {
        match self.scheme {
            TargetScheme::Http => "http",
            TargetScheme::Https => "https",
            TargetScheme::Ws => "ws",
            TargetScheme::Wss => "wss",
        }
    }
}

fn parse_authority(
    authority: &str,
    default_port: u16,
) -> Result<(String, u16, bool), GatewayError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']').ok_or_else(|| {
            GatewayError::BadRequest("unterminated IPv6 address in target URL".to_string())
        })?;
        let host = &rest[..close];
        let tail = &rest[close + 1..];
        let (port, explicit) = if tail.is_empty() {
            (default_port, false)
        } else if let Some(port) = tail.strip_prefix(':') {
            (parse_port(port)?, true)
        } else {
            return Err(GatewayError::BadRequest(
                "invalid characters after IPv6 address in target URL".to_string(),
            ));
        };
        return Ok((host.to_string(), port, explicit));
    }

    let colons = authority.bytes().filter(|b| *b == b':').count();
    match colons {
        0 => Ok((authority.to_string(), default_port, false)),
        1 => {
            let (host, port) = authority
                .rsplit_once(':')
                .expect("one colon must split into two parts");
            Ok((host.to_string(), parse_port(port)?, true))
        }
        _ => Err(GatewayError::BadRequest(
            "IPv6 addresses in target URLs must be enclosed in brackets".to_string(),
        )),
    }
}

fn parse_port(raw: &str) -> Result<u16, GatewayError> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| GatewayError::BadRequest("invalid port in target URL".to_string()))?;
    if port == 0 {
        return Err(GatewayError::BadRequest(
            "target port must be between 1 and 65535".to_string(),
        ));
    }
    Ok(port)
}

fn normalize_host(raw: &str) -> Result<String, GatewayError> {
    let host = raw.trim();
    if host.is_empty() {
        return Err(GatewayError::BadRequest(
            "target host must not be empty".to_string(),
        ));
    }
    if host.contains(char::is_whitespace)
        || host.contains('/')
        || host.contains('\\')
        || host.contains('@')
        || host.contains('%')
    {
        return Err(GatewayError::BadRequest(
            "target host contains invalid characters".to_string(),
        ));
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }

    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.contains("..") {
        return Err(GatewayError::BadRequest(
            "target host is not a valid hostname".to_string(),
        ));
    }
    if host.split('.').any(|label| {
        label.is_empty()
            || label.len() > 63
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || label.starts_with('-')
            || label.ends_with('-')
    }) {
        return Err(GatewayError::BadRequest(
            "target host is not a valid hostname".to_string(),
        ));
    }
    Ok(host)
}

fn validate_percent_encoding(value: &str) -> Result<(), GatewayError> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return Err(GatewayError::BadRequest(
                    "target URL contains an invalid percent-encoded sequence".to_string(),
                ));
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    Ok(())
}

fn bracket_ipv6(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn authority_for_uri(host: &str, port: u16, scheme: TargetScheme) -> String {
    if port == scheme.default_port() {
        bracket_ipv6(host)
    } else {
        format!("{}:{}", bracket_ipv6(host), port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Target {
        Target::from_path_and_query(raw).unwrap()
    }

    #[test]
    fn parses_https_path_and_query() {
        let target = parse("/https://api.openai.com/v1/chat/completions?foo=a%2Fb&x=1");
        assert_eq!(target.scheme, TargetScheme::Https);
        assert_eq!(target.host, "api.openai.com");
        assert_eq!(target.port, 443);
        assert_eq!(target.path_and_query, "/v1/chat/completions?foo=a%2Fb&x=1");
        assert_eq!(
            target.upstream_uri().unwrap().to_string(),
            "https://api.openai.com/v1/chat/completions?foo=a%2Fb&x=1"
        );
        assert_eq!(target.host_header(), "api.openai.com");
    }

    #[test]
    fn parses_websocket_schemes() {
        let target = parse("/ws://api.example.com/socket?x=1");
        assert!(target.scheme.is_websocket());
        assert_eq!(target.port, 80);
        assert_eq!(
            target.upstream_uri().unwrap().to_string(),
            "http://api.example.com/socket?x=1"
        );
        let target = parse("/wss://api.example.com:8443/socket");
        assert_eq!(target.port, 8443);
        assert_eq!(
            target.upstream_uri().unwrap().to_string(),
            "https://api.example.com:8443/socket"
        );
    }

    #[test]
    fn preserves_root_and_empty_path() {
        let target = parse("/https://example.com");
        assert_eq!(target.path_and_query, "/");
        let target = parse("/https://example.com?x=1");
        assert_eq!(target.path_and_query, "/?x=1");
    }

    #[test]
    fn preserves_double_slashes_and_encoding() {
        let target = parse("/http://example.com/a//b/%2F?q=%20");
        assert_eq!(target.path_and_query, "/a//b/%2F?q=%20");
    }

    #[test]
    fn parses_ipv4_and_ipv6() {
        let target = parse("/http://203.0.113.10:8080/x");
        assert_eq!(target.host, "203.0.113.10");
        assert_eq!(target.port, 8080);
        assert_eq!(target.host_header(), "203.0.113.10:8080");

        let target = parse("/https://[2001:4860:4860::8888]/dns-query");
        assert_eq!(target.host, "2001:4860:4860::8888");
        assert_eq!(target.host_header(), "[2001:4860:4860::8888]");
        assert_eq!(
            target.upstream_uri().unwrap().to_string(),
            "https://[2001:4860:4860::8888]/dns-query"
        );
    }

    #[test]
    fn rejects_bad_targets() {
        for raw in [
            "/",
            "/https://",
            "/ftp://example.com",
            "/https://user:pass@example.com/",
            "/https://example.com:0/",
            "/https://exa mple.com/",
            "/https://example.com/#frag",
            "/https://example.com/%zz",
            "/https://[::1/",
        ] {
            assert!(
                Target::from_path_and_query(raw).is_err(),
                "expected error for {raw}"
            );
        }
    }

    #[test]
    fn scheme_is_case_insensitive() {
        let target = parse("/HTTPS://Example.COM/Path");
        assert_eq!(target.scheme, TargetScheme::Https);
        assert_eq!(target.host, "example.com");
        assert_eq!(target.path_and_query, "/Path");
    }
}
