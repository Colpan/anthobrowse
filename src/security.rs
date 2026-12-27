use anyhow::{anyhow, bail, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

/// CDP `Network.setBlockedURLs` patterns that unconditionally block dangerous non-HTTP(S) schemes.
pub const UNSAFE_SCHEME_CDP_BLOCK_PATTERNS: &[&str] = &[
    "file://*",
    "ftp://*",
    "chrome://*",
    "chrome-extension://*",
    "devtools://*",
    "view-source:*",
];

/// CDP `Network.setBlockedURLs` patterns blocking browser subresource (`fetch`, `XHR`, `<img>`,
/// `<script>`, `<iframe>`, `WebSocket`) access to loopback, RFC1918 LANs, link-local, and cloud
/// metadata endpoints during untrusted web investigations.
pub const PRIVATE_NETWORK_CDP_BLOCK_PATTERNS: &[&str] = &[
    "*://localhost/*",
    "*://localhost:*",
    "*://*.localhost/*",
    "*://*.localhost:*",
    "*://*.local/*",
    "*://*.local:*",
    "*://*.internal/*",
    "*://*.internal:*",
    "*://*.home.arpa/*",
    "*://metadata.google.internal/*",
    "*://metadata/*",
    "*://127.*",
    "*://0.*",
    "*://10.*",
    "*://192.168.*",
    "*://169.254.*",
    "*://100.100.100.200/*",
    "*://172.16.*",
    "*://172.17.*",
    "*://172.18.*",
    "*://172.19.*",
    "*://172.20.*",
    "*://172.21.*",
    "*://172.22.*",
    "*://172.23.*",
    "*://172.24.*",
    "*://172.25.*",
    "*://172.26.*",
    "*://172.27.*",
    "*://172.28.*",
    "*://172.29.*",
    "*://172.30.*",
    "*://172.31.*",
    "*://[::1]*",
    "*://[::]*",
    "*://[::ffff:*",
    "*://[fe80:*",
    "*://[fc*",
    "*://[fd*",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpAuthority {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

/// Parse an `http://` or `https://` URL's scheme, host, and port, rejecting all other schemes.
pub fn parse_http_authority(raw_url: &str) -> Result<ParsedHttpAuthority> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        bail!("empty URL");
    }
    let (scheme_raw, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| anyhow!("blocked non-HTTP(S) URL scheme in {trimmed}"))?;
    let scheme = scheme_raw.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80u16,
        "https" => 443u16,
        _ => bail!("blocked unsafe URL scheme `{scheme}://` in {trimmed}"),
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        bail!("missing URL host in {trimmed}");
    }

    // Strip optional userinfo (`user:pass@host`)
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };

    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let close_idx = after_open
            .find(']')
            .ok_or_else(|| anyhow!("malformed IPv6 host in {trimmed}"))?;
        let ipv6_raw = &after_open[..close_idx];
        // Strip optional `%zone_id`
        let ipv6_clean = ipv6_raw.split('%').next().unwrap_or(ipv6_raw);
        let tail = &after_open[close_idx + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| anyhow!("invalid port in {trimmed}"))?
        } else {
            bail!("unexpected characters after IPv6 literal in {trimmed}");
        };
        (ipv6_clean.to_ascii_lowercase(), port)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        if h.contains(':') {
            bail!("unbracketed IPv6 host in {trimmed}");
        }
        let port = if p_str.is_empty() {
            default_port
        } else {
            p_str
                .parse::<u16>()
                .map_err(|_| anyhow!("invalid port in {trimmed}"))?
        };
        (h.to_ascii_lowercase(), port)
    } else {
        (host_port.to_ascii_lowercase(), default_port)
    };

    let clean_host = host.trim_end_matches('.').to_string();
    if clean_host.is_empty()
        || clean_host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("invalid host in {trimmed}");
    }

    Ok(ParsedHttpAuthority {
        scheme,
        host: clean_host,
        port,
    })
}

/// True when `ip` belongs to loopback, unspecified, RFC1918 private, link-local / cloud metadata,
/// CGNAT (`100.64.0.0/10`), unique-local IPv6 (`fc00::/7`), multicast, or reserved space.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_non_public_ipv4(mapped_v4);
            }
            is_non_public_ipv6(v6)
        }
    }
}

fn is_non_public_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || o[0] == 0 // 0.0.0.0/8 ("this" network)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64) // 100.64.0.0/10 CGNAT & Alibaba IMDS
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF protocol assignments
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 benchmarking
        || o[0] >= 240 // 240.0.0.0/4 reserved
}

fn is_non_public_ipv6(v6: Ipv6Addr) -> bool {
    let s = v6.segments();
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 Unique Local (includes AWS fd00:ec2::254)
        || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 Link-Local
        || (s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 documentation
}

fn is_blocked_internal_hostname(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
        || host.ends_with(".localdomain")
        || host == "metadata"
        || host == "instance-data"
        || host == "metadata.google.internal"
}

/// Detect obfuscated integer, hex, or octal IPv4 hostnames (e.g. `2130706433`, `0x7f000001`, `0177.0.0.1`)
/// that standard `Ipv4Addr::from_str` rejects but browsers/libc `inet_aton` accept.
fn is_obfuscated_numeric_ipv4(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return false;
    }
    if host.chars().all(|c| c.is_ascii_digit())
        || (host.starts_with("0x") && host[2..].chars().all(|c| c.is_ascii_hexdigit()))
    {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    (2..=4).contains(&parts.len())
        && parts.iter().all(|p| {
            !p.is_empty()
                && (p.chars().all(|c| c.is_ascii_digit())
                    || (p.starts_with("0x")
                        && p.len() > 2
                        && p[2..].chars().all(|c| c.is_ascii_hexdigit())))
        })
}

fn check_parsed_authority_static(
    auth: &ParsedHttpAuthority,
    raw_url: &str,
    allow_private_network: bool,
) -> Result<Option<IpAddr>> {
    let ip_opt = auth.host.parse::<IpAddr>().ok();
    if allow_private_network {
        return Ok(ip_opt);
    }
    if is_blocked_internal_hostname(&auth.host) {
        bail!(
            "blocked internal/local hostname `{}` in URL {raw_url}",
            auth.host
        );
    }
    if is_obfuscated_numeric_ipv4(&auth.host) {
        bail!(
            "blocked obfuscated numeric IP host `{}` in URL {raw_url}",
            auth.host
        );
    }
    if let Some(ip) = ip_opt {
        if is_non_public_ip(ip) {
            bail!("blocked non-public IP `{ip}` in URL {raw_url}");
        }
    }
    Ok(ip_opt)
}

/// Synchronous URL scheme + SSRF validator (for blocking threads such as `ureq` PDF fetches).
pub fn validate_navigation_url_sync(
    raw_url: &str,
    allow_private_network: bool,
    resolve_dns: bool,
) -> Result<()> {
    let auth = parse_http_authority(raw_url)?;
    let ip_opt = check_parsed_authority_static(&auth, raw_url, allow_private_network)?;
    if !allow_private_network && resolve_dns && ip_opt.is_none() {
        if let Ok(addrs) = (auth.host.as_str(), auth.port).to_socket_addrs() {
            for sa in addrs {
                if is_non_public_ip(sa.ip()) {
                    bail!(
                        "blocked URL {raw_url}: host `{}` resolves to non-public IP {}",
                        auth.host,
                        sa.ip()
                    );
                }
            }
        }
    }
    Ok(())
}

/// Async URL scheme + SSRF validator using non-blocking `tokio::net::lookup_host`.
pub async fn validate_navigation_url_async(
    raw_url: &str,
    allow_private_network: bool,
    resolve_dns: bool,
) -> Result<()> {
    let auth = parse_http_authority(raw_url)?;
    let ip_opt = check_parsed_authority_static(&auth, raw_url, allow_private_network)?;
    if !allow_private_network && resolve_dns && ip_opt.is_none() {
        if let Ok(addrs) = tokio::net::lookup_host((auth.host.as_str(), auth.port)).await {
            for sa in addrs {
                if is_non_public_ip(sa.ip()) {
                    bail!(
                        "blocked URL {raw_url}: host `{}` resolves to non-public IP {}",
                        auth.host,
                        sa.ip()
                    );
                }
            }
        }
    }
    Ok(())
}

/// Resolve an HTTP `Location` redirect target against `base_url` without external URL crates.
pub fn resolve_http_redirect_url(base_url: &str, location: &str) -> Result<String> {
    let loc = location.trim();
    if loc.is_empty() {
        bail!("empty redirect Location header");
    }
    if loc.contains("://") {
        let _ = parse_http_authority(loc)?;
        return Ok(loc.to_string());
    }
    let auth = parse_http_authority(base_url)?;
    if let Some(proto_rel) = loc.strip_prefix("//") {
        let candidate = format!("{}://{}", auth.scheme, proto_rel);
        let _ = parse_http_authority(&candidate)?;
        return Ok(candidate);
    }
    let (_, after_scheme) = base_url
        .trim()
        .split_once("://")
        .ok_or_else(|| anyhow!("invalid base URL {base_url}"))?;
    let path_start = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let origin = format!("{}://{}", auth.scheme, &after_scheme[..path_start]);
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let base_path_part = &after_scheme[path_start..];
    let base_path = base_path_part.split(['?', '#']).next().unwrap_or("/");
    let parent_dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{parent_dir}{loc}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_unsafe_schemes_always() {
        for bad in [
            "file:///etc/passwd",
            "chrome://settings",
            "devtools://devtools/bundled/inspector.html",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
            "ftp://example.com/pub",
        ] {
            assert!(
                validate_navigation_url_sync(bad, true, false).is_err(),
                "expected scheme block for {bad}"
            );
            assert!(
                validate_navigation_url_sync(bad, false, false).is_err(),
                "expected scheme block for {bad}"
            );
        }
    }

    #[test]
    fn blocks_private_loopback_metadata_and_obfuscated_ips_by_default() {
        for blocked in [
            "http://localhost:8080/admin",
            "http://sub.localhost/api",
            "http://printer.local/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://127.0.0.1:9876/",
            "http://10.0.0.5/secret",
            "http://172.16.4.2/",
            "http://172.31.255.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.100.100.200/latest/meta-data/",
            "http://0.0.0.0:3000/",
            "http://[::1]:8000/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fd00:ec2::254]/",
            "http://[fe80::1]/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
        ] {
            assert!(
                validate_navigation_url_sync(blocked, false, false).is_err(),
                "expected SSRF block for {blocked}"
            );
        }

        // Allowed when `allow_private_network = true`
        assert!(validate_navigation_url_sync("http://127.0.0.1:8080/test", true, false).is_ok());
        assert!(validate_navigation_url_sync("http://localhost:3000/", true, false).is_ok());

        // Public hosts and public IPs allowed when `allow_private_network = false`
        assert!(validate_navigation_url_sync("https://172.32.0.1/pricing", false, false).is_ok());
        assert!(validate_navigation_url_sync("https://93.184.216.34/docs", false, false).is_ok());
        assert!(validate_navigation_url_sync("https://www.rust-lang.org/", false, false).is_ok());
    }

    #[test]
    fn resolves_relative_and_protocol_relative_http_redirects() {
        assert_eq!(
            resolve_http_redirect_url("https://example.com/docs/guide", "/files/fees.pdf").unwrap(),
            "https://example.com/files/fees.pdf"
        );
        assert_eq!(
            resolve_http_redirect_url("https://example.com/docs/guide?v=1", "schedule.pdf")
                .unwrap(),
            "https://example.com/docs/schedule.pdf"
        );
        assert_eq!(
            resolve_http_redirect_url("https://example.com/a", "//cdn.example.com/doc.pdf")
                .unwrap(),
            "https://cdn.example.com/doc.pdf"
        );
        assert!(resolve_http_redirect_url("https://example.com/a", "file:///etc/passwd").is_err());
    }
}
