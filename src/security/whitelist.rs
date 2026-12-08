use std::fmt;
use std::net::IpAddr;

use anyhow::{bail, Context, Result};

/// A single whitelist rule.
///
/// Supported syntax:
/// * `api.openai.com` — exact hostname
/// * `*.example.com` — any subdomain of example.com, but not example.com itself
/// * `example.com:8443` — exact hostname and port
/// * `203.0.113.10` / `[::1]:8080` — exact IP address
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetPattern {
    host: PatternHost,
    port: Option<u16>,
    source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PatternHost {
    Exact(String),
    Wildcard(String),
    Ip(IpAddr),
}

impl TargetPattern {
    pub fn parse(raw: &str) -> Result<Self> {
        let source = raw.trim().to_string();
        if source.is_empty() {
            bail!("whitelist target must not be empty");
        }
        if source.contains("://") {
            bail!("whitelist target must be a host or host:port, not a URL");
        }
        if source.contains('/') || source.contains('?') || source.contains('#') {
            bail!("whitelist target must not contain a path, query, or fragment");
        }
        if source.contains('@') {
            bail!("whitelist target must not contain user information");
        }

        let (host_raw, port) = split_host_port(&source)?;
        let normalized = normalize_host(host_raw)?;

        let host = if let Some(suffix) = normalized.strip_prefix("*.") {
            if suffix.is_empty() || suffix.contains('*') {
                bail!("invalid wildcard whitelist target: {source}");
            }
            if suffix.parse::<IpAddr>().is_ok() {
                bail!("wildcards are not supported for IP addresses: {source}");
            }
            if !suffix.contains('.') {
                bail!("wildcard whitelist target needs a complete domain: {source}");
            }
            PatternHost::Wildcard(suffix.to_string())
        } else if normalized.contains('*') {
            bail!("a wildcard is only allowed as the leading `*.` label: {source}");
        } else if let Ok(ip) = normalized.parse::<IpAddr>() {
            PatternHost::Ip(ip)
        } else {
            PatternHost::Exact(normalized)
        };

        Ok(Self { host, port, source })
    }

    /// Match a target host and effective port.
    pub fn matches(&self, host: &str, port: u16) -> bool {
        if let Some(required_port) = self.port {
            if required_port != port {
                return false;
            }
        }

        let host = normalize_host_unchecked(host);
        match &self.host {
            PatternHost::Exact(expected) => expected == &host,
            PatternHost::Wildcard(suffix) => {
                host.len() > suffix.len() + 1
                    && host.ends_with(suffix)
                    && host.as_bytes().get(host.len() - suffix.len() - 1) == Some(&b'.')
            }
            PatternHost::Ip(expected) => host
                .parse::<IpAddr>()
                .map(|actual| actual == *expected)
                .unwrap_or(false),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self.host {
            PatternHost::Exact(_) => "Exact",
            PatternHost::Wildcard(_) => "Wildcard",
            PatternHost::Ip(_) => "IP",
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }
}

impl fmt::Display for TargetPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

fn split_host_port(input: &str) -> Result<(&str, Option<u16>)> {
    if let Some(rest) = input.strip_prefix('[') {
        let close = rest
            .find(']')
            .with_context(|| format!("unterminated IPv6 address: {input}"))?;
        let host = &rest[..close];
        let tail = &rest[close + 1..];
        let port = if tail.is_empty() {
            None
        } else if let Some(port) = tail.strip_prefix(':') {
            Some(parse_port(port)?)
        } else {
            bail!("unexpected characters after IPv6 address: {input}");
        };
        Ok((host, port))
    } else {
        let colons = input.bytes().filter(|b| *b == b':').count();
        match colons {
            0 => Ok((input, None)),
            1 => {
                let (host, port) = input
                    .rsplit_once(':')
                    .expect("one colon must split into two parts");
                if host.is_empty() {
                    bail!("missing host in whitelist target: {input}");
                }
                Ok((host, Some(parse_port(port)?)))
            }
            _ => bail!("IPv6 addresses in whitelist targets must be bracketed: {input}"),
        }
    }
}

fn parse_port(raw: &str) -> Result<u16> {
    let port = raw
        .parse::<u16>()
        .with_context(|| format!("invalid port in whitelist target: {raw}"))?;
    if port == 0 {
        bail!("port must be between 1 and 65535");
    }
    Ok(port)
}

fn normalize_host(raw: &str) -> Result<String> {
    let host = raw.trim();
    if host.is_empty() {
        bail!("whitelist target host must not be empty");
    }
    if host.contains(char::is_whitespace) {
        bail!("whitelist target must not contain whitespace");
    }
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty() {
        bail!("whitelist target host must not be empty");
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }
    if host.starts_with('.') || host.contains("..") {
        bail!("invalid hostname in whitelist target: {raw}");
    }
    let labels: Vec<&str> = host.split('.').collect();
    let valid = labels.iter().enumerate().all(|(index, label)| {
        if index == 0 && *label == "*" {
            return labels.len() > 1;
        }
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && !label.starts_with('-')
            && !label.ends_with('-')
    });
    if !valid {
        bail!("invalid hostname in whitelist target: {raw}");
    }
    Ok(host.to_string())
}

pub(crate) fn normalize_host_unchecked(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Compiled, read-only whitelist used by the request path.
#[derive(Clone, Debug)]
pub struct Whitelist {
    pub enabled: bool,
    patterns: Vec<TargetPattern>,
}

impl Whitelist {
    pub fn new(enabled: bool, targets: &[String]) -> Result<Self> {
        let mut patterns = Vec::with_capacity(targets.len());
        for target in targets {
            patterns.push(TargetPattern::parse(target)?);
        }
        Ok(Self { enabled, patterns })
    }

    pub fn patterns(&self) -> &[TargetPattern] {
        &self.patterns
    }

    pub fn allows(&self, host: &str, port: u16) -> bool {
        if !self.enabled {
            return true;
        }
        self.patterns
            .iter()
            .any(|pattern| pattern.matches(host, port))
    }

    /// Return the first matching rule, if whitelisting is enabled.
    pub fn matched_rule(&self, host: &str, port: u16) -> Option<&TargetPattern> {
        if !self.enabled {
            return None;
        }
        self.patterns
            .iter()
            .find(|pattern| pattern.matches(host, port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_domain() {
        let rule = TargetPattern::parse("api.openai.com").unwrap();
        assert!(rule.matches("api.openai.com", 443));
        assert!(rule.matches("API.OPENAI.COM.", 80));
        assert!(!rule.matches("x.api.openai.com", 443));
        assert!(!rule.matches("api.openai.com.evil", 443));
    }

    #[test]
    fn wildcard_excludes_root_and_matches_depth() {
        let rule = TargetPattern::parse("*.example.com").unwrap();
        assert!(rule.matches("a.example.com", 443));
        assert!(rule.matches("a.b.example.com", 443));
        assert!(!rule.matches("example.com", 443));
        assert!(!rule.matches("badexample.com", 443));
    }

    #[test]
    fn host_port_rule() {
        let rule = TargetPattern::parse("example.com:8443").unwrap();
        assert!(rule.matches("example.com", 8443));
        assert!(!rule.matches("example.com", 443));
    }

    #[test]
    fn ip_rule() {
        let rule = TargetPattern::parse("203.0.113.10").unwrap();
        assert!(rule.matches("203.0.113.10", 80));
        assert!(!rule.matches("203.0.113.11", 80));
        assert_eq!(rule.kind(), "IP");
    }

    #[test]
    fn ipv6_rule() {
        let rule = TargetPattern::parse("[2001:4860:4860::8888]:443").unwrap();
        assert!(rule.matches("2001:4860:4860::8888", 443));
        assert!(!rule.matches("2001:4860:4860::8888", 80));
    }

    #[test]
    fn invalid_patterns() {
        for invalid in [
            "",
            "http://example.com",
            "example.com/path",
            "foo*bar.com",
            "*example.com",
            "*.com",
            "example.com:0",
            "example.com:abc",
            "::1",
            "user@example.com",
        ] {
            assert!(
                TargetPattern::parse(invalid).is_err(),
                "expected invalid: {invalid}"
            );
        }
    }

    #[test]
    fn disabled_whitelist_allows_all() {
        let wl = Whitelist::new(false, &[]).unwrap();
        assert!(wl.allows("anything.example", 443));
    }
}
