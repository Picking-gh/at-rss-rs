//! Protection against SSRF when fetching URLs taken from untrusted feeds.
//!
//! The shared HTTP client used for feed and torrent downloads resolves DNS
//! through [`PublicOnlyResolver`] and follows redirects only to public
//! http/https targets. Downloader RPC clients are intentionally separate and
//! may still talk to localhost/LAN addresses.

use std::{
    fmt,
    io::{Error as IoError, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Error produced when a request target is rejected by SSRF policy.
/// Carried through `reqwest::Error`'s source chain so callers can classify
/// the failure as permanent instead of retrying it like a network error.
#[derive(Debug)]
pub struct BlockedTarget(pub String);

impl fmt::Display for BlockedTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BlockedTarget {}

/// True when a request failed because SSRF protection blocked the target
/// (either in the custom DNS resolver or the redirect policy).
pub fn is_blocked_request_error(err: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> =
        Some(err as &(dyn std::error::Error + 'static));
    while let Some(e) = source {
        if e.downcast_ref::<BlockedTarget>().is_some() {
            return true;
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if io.kind() == ErrorKind::PermissionDenied {
                return true;
            }
        }
        source = e.source();
    }
    false
}

pub struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as BoxError)?;
            let public: Vec<SocketAddr> = resolved.filter(|addr| is_public_ip(addr.ip())).collect();
            if public.is_empty() {
                return Err(Box::new(IoError::new(
                    ErrorKind::PermissionDenied,
                    format!("blocked non-public address for host {host:?}"),
                )) as BoxError);
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

pub fn redirect_policy() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error(BlockedTarget("too many redirects".into()));
        }
        match ensure_public_url(attempt.url()) {
            Ok(()) => attempt.follow(),
            Err(reason) => {
                tracing::warn!(
                    url = %redact_url(attempt.url().as_str()),
                    %reason,
                    "blocked redirect to non-public target"
                );
                attempt.error(BlockedTarget(reason))
            }
        }
    })
}

fn has_safe_extension(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    [
        ".torrent", ".xml", ".rss", ".atom", ".json", ".html", ".htm", ".txt", ".nfo", ".jpg",
        ".jpeg", ".png", ".gif", ".webp", ".zip", ".mp4", ".mkv", ".avi",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// True for path segments that likely contain opaque tokens (long IDs, hex
/// hashes, JWTs, API keys) rather than human-readable route names/filenames.
fn is_opaque_path_segment(segment: &str) -> bool {
    if segment.is_empty() || segment == "." || segment == ".." {
        return false;
    }
    // Preserve recognizable filenames (e.g. Show.S01E01.1080p.torrent).
    if has_safe_extension(segment) {
        return false;
    }
    if !segment
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '~' | '.'))
    {
        return false;
    }
    let has_alpha = segment.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = segment.chars().any(|c| c.is_ascii_digit());
    segment.len() >= 16
        || (segment.len() >= 8 && !has_alpha)
        || (segment.len() >= 12 && has_alpha && has_digit)
}

fn redact_path(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if is_opaque_path_segment(segment) {
                "<redacted>"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Redact query strings, fragments, opaque path tokens and tracker/extra magnet
/// parameters before logging.
pub fn redact_url(url_str: &str) -> String {
    let Ok(parsed) = url::Url::parse(url_str) else {
        return "<invalid-url>".into();
    };
    match parsed.scheme() {
        "http" | "https" => {
            let host = parsed.host_str().unwrap_or("<unknown-host>");
            let mut out = format!("{}://{}", parsed.scheme(), host);
            if let Some(port) = parsed.port() {
                out.push_str(&format!(":{port}"));
            }
            out.push_str(&redact_path(parsed.path()));
            if parsed.query().is_some() {
                out.push_str("?<redacted>");
            }
            if parsed.fragment().is_some() {
                out.push_str("#<redacted>");
            }
            out
        }
        "magnet" => {
            let xt: Vec<String> = parsed
                .query_pairs()
                .filter(|(key, _)| key.eq_ignore_ascii_case("xt"))
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            if xt.is_empty() {
                "magnet:<redacted>".into()
            } else {
                format!("magnet:?{}", xt.join("&"))
            }
        }
        other => format!("{other}:<redacted>"),
    }
}

pub fn ensure_public_url_str(url_str: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url_str).map_err(|e| format!("invalid URL: {e}"))?;
    ensure_public_url(&parsed)
}

pub fn ensure_public_url(url: &url::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("blocked URL scheme: {}", url.scheme()));
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !is_public_ip_v4(ip) => {
            Err(format!("blocked non-public IPv4 address: {ip}"))
        }
        Some(url::Host::Ipv6(ip)) if !is_public_ip_v6(ip) => {
            Err(format!("blocked non-public IPv6 address: {ip}"))
        }
        Some(url::Host::Domain(host))
            if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") =>
        {
            Err(format!("blocked localhost host: {host}"))
        }
        Some(_) => Ok(()),
        None => Err("URL has no host".into()),
    }
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ip_v4(v4),
        IpAddr::V6(v6) => is_public_ip_v6(v6),
    }
}

fn is_public_ip_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64; // 100.64.0.0/10
    let is_ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0; // 192.0.0.0/24
    let is_benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19); // 198.18.0.0/15
    let is_6to4_relay = o[0] == 192 && o[1] == 88 && o[2] == 99; // 192.88.99.0/24
    let is_reserved = o[0] >= 240 || o[0] == 0;

    !(is_cgnat
        || is_ietf_protocol
        || is_benchmark
        || is_6to4_relay
        || is_reserved
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified())
}

fn is_public_ip_v6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_unicast_link_local() {
        return false;
    }
    let seg = ip.segments();
    let is_ula = (seg[0] & 0xfe00) == 0xfc00; // fc00::/7
    let is_site_local = (seg[0] & 0xffc0) == 0xfec0; // fec0::/10 (deprecated)
    let is_documentation = seg[0] == 0x2001 && seg[1] == 0x0db8; // 2001:db8::/32
    let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000; // 2001::/32
    if is_ula || is_site_local || is_documentation || is_teredo {
        return false;
    }
    // 6to4 (2002::/16) embeds an IPv4 address in segments 1-2.
    if seg[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            seg[1] as u8,
            (seg[2] >> 8) as u8,
            seg[2] as u8,
        );
        if !is_public_ip_v4(embedded) {
            return false;
        }
    }
    // NAT64 well-known prefix (64:ff9b::/96) embeds an IPv4 address.
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        let embedded = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        if !is_public_ip_v4(embedded) {
            return false;
        }
    }
    // IPv4-mapped / IPv4-compatible addresses inherit IPv4 restrictions.
    if let Some(v4) = ip.to_ipv4() {
        if !is_public_ip_v4(v4) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_non_public_ips() {
        for addr in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "192.88.99.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "2001::1",
            "2002:7f00:1::",
            "64:ff9b::7f00:1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {addr} to be blocked");
        }
    }

    #[test]
    fn allows_public_ips() {
        for addr in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_public_ip(ip), "expected {addr} to be allowed");
        }
    }

    #[test]
    fn redacts_sensitive_url_parts() {
        assert_eq!(
            redact_url("https://example.com/rss/path?token=secret#frag"),
            "https://example.com/rss/path?<redacted>#<redacted>"
        );
        assert_eq!(
            redact_url("https://user:pass@example.com:8443/a.torrent?k=v"),
            "https://example.com:8443/a.torrent?<redacted>"
        );
        assert_eq!(
            redact_url(
                "magnet:?xt=urn:btih:abc&tr=http%3A%2F%2Ftracker%3Fpasskey%3Dsecret&dn=name"
            ),
            "magnet:?xt=urn:btih:abc"
        );
        assert_eq!(redact_url("not a url"), "<invalid-url>");
        assert_eq!(
            redact_url("https://example.com/rss/0123456789abcdef0123456789abcdef"),
            "https://example.com/rss/<redacted>"
        );
        assert_eq!(
            redact_url("https://example.com/files/Show.S01E01.1080p.torrent"),
            "https://example.com/files/Show.S01E01.1080p.torrent"
        );
        assert_eq!(
            redact_url("https://example.com/rss/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3In0.sig"),
            "https://example.com/rss/<redacted>"
        );
    }

    struct DenyResolver;

    impl Resolve for DenyResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let host = name.as_str().to_owned();
            Box::pin(async move {
                Err(Box::new(IoError::new(
                    ErrorKind::PermissionDenied,
                    format!("blocked test host {host:?}"),
                )) as BoxError)
            })
        }
    }

    #[tokio::test]
    async fn recognizes_resolver_blocked_errors_as_permanent() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(DenyResolver))
            .build()
            .expect("test client");
        let err = client
            .get("http://blocked.invalid/")
            .send()
            .await
            .expect_err("resolver should block request");
        assert!(
            is_blocked_request_error(&err),
            "expected blocked error classification, got: {err:?}"
        );
    }

    #[test]
    fn blocks_non_public_url_targets() {
        for url in [
            "http://127.0.0.1/",
            "http://localhost/",
            "http://192.168.1.1/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:8080/",
            "http://[fd00::1]/",
            "file:///etc/passwd",
            "ftp://example.com/file",
        ] {
            assert!(
                ensure_public_url_str(url).is_err(),
                "expected {url} to be blocked"
            );
        }
        assert!(ensure_public_url_str("https://example.com/rss.xml").is_ok());
        assert!(ensure_public_url_str("http://8.8.8.8/").is_ok());
    }
}
