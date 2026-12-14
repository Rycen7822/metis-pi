use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DomainPolicy {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

pub fn domain_matches(hostname: &str, entry: &str) -> bool {
    hostname == entry
        || (hostname.len() > entry.len()
            && hostname.ends_with(entry)
            && hostname.as_bytes()[hostname.len() - entry.len() - 1] == b'.')
}

pub fn assert_domain_policy(hostname: &str, policy: Option<&DomainPolicy>) -> Result<(), String> {
    let Some(policy) = policy else {
        return Ok(());
    };
    if policy
        .deny
        .iter()
        .any(|entry| domain_matches(hostname, &normalize_ip_input(entry)))
    {
        return Err(format!(
            "Blocked hostname by fetch_content domain policy: {hostname}"
        ));
    }
    if !policy.allow.is_empty()
        && !policy
            .allow
            .iter()
            .any(|entry| domain_matches(hostname, &normalize_ip_input(entry)))
    {
        return Err(format!(
            "Hostname not allowed by fetch_content domain policy: {hostname}"
        ));
    }
    Ok(())
}

pub fn is_loopback_hostname(hostname: &str) -> bool {
    let normalized = normalize_ip_input(hostname);
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    match IpAddr::from_str(&normalized) {
        Ok(IpAddr::V4(v4)) => v4.octets()[0] == 127,
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6.to_ipv4_mapped().is_some_and(|v4| v4.octets()[0] == 127)
        }
        Err(_) => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CidrRule {
    V4 { network: [u8; 4], prefix: u8 },
    V6 { network: [u8; 16], prefix: u8 },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SsrfCheckResult {
    pub allowed: bool,
    pub normalized_ip: String,
    pub family: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fake_ip_hint: bool,
}

pub fn normalize_ip_input(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let stripped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&trimmed);
    stripped.strip_suffix('.').unwrap_or(stripped).to_string()
}

pub fn parse_allow_ranges(entries: &[String]) -> Result<Vec<CidrRule>, String> {
    let mut rules = Vec::with_capacity(entries.len());
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rule = parse_cidr(trimmed)
            .ok_or_else(|| format!("Invalid CIDR notation in ssrf.allowRanges: \"{entry}\""))?;
        rules.push(rule);
    }
    Ok(rules)
}

pub fn parse_cidr(raw: &str) -> Option<CidrRule> {
    if raw.is_empty() {
        return None;
    }
    let (addr_part, prefix_part) = match raw.rfind('/') {
        Some(idx) => (&raw[..idx], Some(&raw[idx + 1..])),
        None => (raw, None),
    };

    if let Some(p) = prefix_part {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }

    if let Ok(v4) = Ipv4Addr::from_str(addr_part) {
        let prefix: u8 = match prefix_part {
            Some(p) => p.parse().ok()?,
            None => 32,
        };
        if !(1..=32).contains(&prefix) {
            return None;
        }
        return Some(CidrRule::V4 {
            network: v4.octets(),
            prefix,
        });
    }

    if let Ok(v6) = Ipv6Addr::from_str(addr_part) {
        let prefix: u8 = match prefix_part {
            Some(p) => p.parse().ok()?,
            None => 128,
        };
        if !(1..=128).contains(&prefix) {
            return None;
        }
        return Some(CidrRule::V6 {
            network: v6.octets(),
            prefix,
        });
    }

    None
}

fn bytes_match_prefix(addr: &[u8], network: &[u8], prefix: u8) -> bool {
    let prefix = prefix as usize;
    let full_bytes = prefix / 8;
    let rem_bits = prefix % 8;
    if addr.len() != network.len() || full_bytes > addr.len() {
        return false;
    }
    if addr[..full_bytes] != network[..full_bytes] {
        return false;
    }
    if rem_bits > 0 && full_bytes < addr.len() {
        let mask = !((1u8 << (8 - rem_bits)) - 1);
        if (addr[full_bytes] & mask) != (network[full_bytes] & mask) {
            return false;
        }
    }
    true
}

pub fn is_in_allowed_range(ip: IpAddr, rules: &[CidrRule]) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let bytes = v4.octets();
            rules.iter().any(|rule| match rule {
                CidrRule::V4 { network, prefix } => bytes_match_prefix(&bytes, network, *prefix),
                CidrRule::V6 { .. } => false,
            })
        }
        IpAddr::V6(v6) => {
            let bytes = v6.octets();
            rules.iter().any(|rule| match rule {
                CidrRule::V6 { network, prefix } => bytes_match_prefix(&bytes, network, *prefix),
                CidrRule::V4 { .. } => false,
            })
        }
    }
}

pub fn is_fake_ip_proxy_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 198 && (b == 18 || b == 19)
}

pub fn is_blocked_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || is_fake_ip_proxy_v4(v4)
        || a >= 224
}

pub fn is_blocked_ipv6(v6: Ipv6Addr) -> bool {
    let segs = v6.segments();
    if segs == [0, 0, 0, 0, 0, 0, 0, 0] {
        return true;
    }
    if segs == [0, 0, 0, 0, 0, 0, 0, 1] {
        return true;
    }
    // Unique local fc00::/7
    if (segs[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-local fe80::/10
    if (segs[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Multicast ff00::/8
    if (segs[0] & 0xff00) == 0xff00 {
        return true;
    }
    // IPv4-mapped ::ffff:0:0/96
    if segs[0..5] == [0, 0, 0, 0, 0] && segs[5] == 0xffff {
        let mapped = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_ipv4(mapped);
    }
    false
}

impl SsrfCheckResult {
    fn allow(normalized_ip: String, family: u8) -> Self {
        Self {
            allowed: true,
            normalized_ip,
            family,
            reason: None,
            fake_ip_hint: false,
        }
    }

    fn block(normalized_ip: String, family: u8, reason: String, fake_ip_hint: bool) -> Self {
        Self {
            allowed: false,
            normalized_ip,
            family,
            reason: Some(reason),
            fake_ip_hint,
        }
    }
}

#[cfg(test)]
pub fn check_ssrf_ip(raw_ip: &str, allow_ranges: &[String]) -> Result<SsrfCheckResult, String> {
    check_ssrf_ip_for_host(raw_ip, None, allow_ranges)
}

pub fn check_ssrf_ip_for_host(
    raw_ip: &str,
    hostname: Option<&str>,
    allow_ranges: &[String],
) -> Result<SsrfCheckResult, String> {
    let rules = parse_allow_ranges(allow_ranges)?;
    let normalized = normalize_ip_input(raw_ip);
    let ip = IpAddr::from_str(&normalized)
        .map_err(|_| format!("Invalid IP address: {raw_ip}"))?;
    let family = if ip.is_ipv4() { 4 } else { 6 };

    if is_in_allowed_range(ip, &rules) {
        return Ok(SsrfCheckResult::allow(normalized, family));
    }

    let (blocked, fake_ip_hint) = match ip {
        IpAddr::V4(v4) => (is_blocked_ipv4(v4), is_fake_ip_proxy_v4(v4)),
        IpAddr::V6(v6) => (is_blocked_ipv6(v6), false),
    };
    if !blocked {
        return Ok(SsrfCheckResult::allow(normalized, family));
    }
    let subject = match hostname {
        Some(host) => format!(" for {host}: {normalized}"),
        None => format!(": {normalized}"),
    };
    let reason = if fake_ip_hint {
        format!(
            concat!(
                "Blocked internal address{}. This address is in 198.18.0.0/15, ",
                "commonly used by TUN/fake-IP proxies. If that matches your setup, ",
                "configure webAccess.ssrf.allowRanges with [\"198.18.0.0/15\"] in metis-pi.toml."
            ),
            subject
        )
    } else {
        format!("Blocked internal address{subject}")
    };
    Ok(SsrfCheckResult::block(normalized, family, reason, fake_ip_hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_loopback_link_local_and_mapped_ips() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "198.18.0.1",
            "::1",
            "[::1]",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.5",
        ] {
            let res = check_ssrf_ip(ip, &[]).expect("valid IP");
            assert!(!res.allowed, "{ip} should be blocked");
        }
    }

    #[test]
    fn allows_public_ips_and_configured_allow_ranges() {
        let public_v4 = check_ssrf_ip("93.184.216.34", &[]).unwrap();
        assert!(public_v4.allowed);
        assert_eq!(public_v4.family, 4);

        let public_v6 = check_ssrf_ip("[2606:2800:220:1:248:1893:25c8:1946]", &[]).unwrap();
        assert!(public_v6.allowed);
        assert_eq!(public_v6.family, 6);

        let fake_blocked = check_ssrf_ip("198.18.0.5", &[]).unwrap();
        assert!(!fake_blocked.allowed);
        assert!(fake_blocked.fake_ip_hint);

        let fake_allowed =
            check_ssrf_ip("198.18.0.5", &["198.18.0.0/15".to_string()]).unwrap();
        assert!(fake_allowed.allowed);

        // Rejects invalid /0 CIDR
        assert!(check_ssrf_ip("127.0.0.1", &["0.0.0.0/0".to_string()]).is_err());
        assert!(check_ssrf_ip("127.0.0.1", &["198.18.0.0/".to_string()]).is_err());
    }
}
