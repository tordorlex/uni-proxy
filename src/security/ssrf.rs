use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// SSRF policy for upstream addresses.
///
/// The gateway intentionally rejects every address that is not globally
/// routable, not merely the RFC1918/loopback ranges. This is the conservative
/// choice for a public proxy. Operators can opt out with
/// `security.allow_private_network = true` for trusted internal deployments.
pub fn is_ip_allowed(ip: IpAddr, allow_private: bool) -> bool {
    allow_private || is_global_ip(ip)
}

pub fn ensure_ip_allowed(ip: IpAddr, allow_private: bool) -> Result<(), SsrfError> {
    if is_ip_allowed(ip, allow_private) {
        Ok(())
    } else {
        Err(SsrfError {
            ip,
            reason: ip_reason(ip),
        })
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("upstream IP {ip} is blocked by the SSRF policy ({reason})")]
pub struct SsrfError {
    pub ip: IpAddr,
    pub reason: &'static str,
}

fn ip_reason(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => "loopback",
        IpAddr::V4(v4) if v4.is_private() => "private network",
        IpAddr::V4(v4) if v4.is_link_local() => "link-local",
        IpAddr::V4(v4) if v4.is_multicast() => "multicast",
        IpAddr::V4(v4) if v4.is_unspecified() => "unspecified",
        IpAddr::V4(_) => "reserved or non-global IPv4",
        IpAddr::V6(v6) if v6.is_loopback() => "loopback",
        IpAddr::V6(v6) if v6.is_unspecified() => "unspecified",
        IpAddr::V6(v6) if v6.is_multicast() => "multicast",
        IpAddr::V6(_) => "reserved or non-global IPv6",
    }
}

pub fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_ipv4(v4),
        IpAddr::V6(v6) => is_global_ipv6(v6),
    }
}

fn is_global_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
    {
        return false;
    }

    match a {
        0 => false,                              // 0.0.0.0/8 "this network"
        100 if (64..=127).contains(&b) => false, // 100.64.0.0/10 shared address space
        192 if b == 0 && c == 0 => false,        // 192.0.0.0/24 IETF protocol assignments
        192 if b == 0 && c == 2 => false,        // TEST-NET-1 (also covered above)
        192 if b == 88 && c == 99 => false,      // deprecated 6to4 relay anycast
        198 if b == 18 || b == 19 => false,      // 198.18.0.0/15 benchmarking
        198 if b == 51 && c == 100 => false,     // TEST-NET-2
        203 if b == 0 && c == 113 => false,      // TEST-NET-3
        240..=255 => false,                      // reserved, includes broadcast
        _ => true,
    }
}

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    // IPv4-mapped addresses must be judged as IPv4, otherwise ::ffff:127.0.0.1
    // could bypass the loopback check.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_global_ipv4(v4);
    }
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || prefix6(ip, Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7)
        || prefix6(ip, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10)
        || prefix6(ip, Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10)
    {
        return false;
    }

    // IPv4-embedded transition mechanisms. These can hide loopback/private
    // IPv4 destinations from a naive IPv6 check, so reject them entirely.
    let blocked_prefixes: [(Ipv6Addr, u32); 10] = [
        (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 96), // IPv4-compatible (deprecated)
        (Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96), // NAT64
        (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48), // local-use NAT64
        (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64), // discard-only
        (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32), // Teredo
        (Ipv6Addr::new(0x2001, 2, 0, 0, 0, 0, 0, 0), 48), // benchmarking
        (Ipv6Addr::new(0x2001, 0x10, 0, 0, 0, 0, 0, 0), 28), // ORCHID
        (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28), // ORCHIDv2
        (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32), // documentation
        (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16), // 6to4
    ];

    if blocked_prefixes
        .iter()
        .any(|(network, bits)| prefix6(ip, *network, *bits))
    {
        return false;
    }

    // 3fff::/20 is the newly assigned documentation prefix (RFC 9637).
    if prefix6(ip, Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20) {
        return false;
    }

    true
}

fn prefix6(ip: Ipv6Addr, network: Ipv6Addr, bits: u32) -> bool {
    debug_assert!(bits <= 128);
    if bits == 0 {
        return true;
    }
    let mask = u128::MAX << (128 - bits);
    (u128::from(ip) & mask) == (u128::from(network) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }

    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse().unwrap())
    }

    #[test]
    fn blocks_private_and_loopback_v4() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "100.64.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
        ] {
            assert!(!is_global_ip(v4(ip)), "should block {ip}");
        }
    }

    #[test]
    fn allows_public_v4() {
        for ip in ["1.1.1.1", "8.8.8.8", "203.0.114.1", "93.184.216.34"] {
            assert!(is_global_ip(v4(ip)), "should allow {ip}");
        }
    }

    #[test]
    fn blocks_special_v6() {
        for ip in [
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "ff02::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "64:ff9b::7f00:1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "3fff::1",
        ] {
            assert!(!is_global_ip(v6(ip)), "should block {ip}");
        }
    }

    #[test]
    fn allows_public_v6() {
        for ip in ["2606:4700:4700::1111", "2001:4860:4860::8888"] {
            assert!(is_global_ip(v6(ip)), "should allow {ip}");
        }
    }

    #[test]
    fn private_network_escape_hatch() {
        assert!(is_ip_allowed(v4("127.0.0.1"), true));
        assert!(!is_ip_allowed(v4("127.0.0.1"), false));
    }
}
