//! Public (GitHub-hosted) HTTP proxy list sources and line parsers.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// (display name, raw url). All plain-text lists refreshed by their owners.
pub const SOURCES: &[(&str, &str)] = &[
    (
        "TheSpeedX",
        "https://raw.githubusercontent.com/TheSpeedX/PROXY-List/master/http.txt",
    ),
    (
        "proxifly",
        "https://raw.githubusercontent.com/proxifly/free-proxy-list/main/proxies/protocols/http/data.txt",
    ),
    (
        "proxy4parsing",
        "https://raw.githubusercontent.com/proxy4parsing/proxy-list/main/http.txt",
    ),
    (
        "r00tee",
        "https://raw.githubusercontent.com/r00tee/Proxy-List/main/Https.txt",
    ),
    (
        "mmpx12",
        "https://raw.githubusercontent.com/mmpx12/proxy-list/master/http.txt",
    ),
    (
        "monosans",
        "https://raw.githubusercontent.com/monosans/proxy-list/main/proxies/http.txt",
    ),
    (
        "sunny9577",
        "https://raw.githubusercontent.com/sunny9577/proxy-scraper/master/proxies.txt",
    ),
    (
        "MuRongPIG",
        "https://raw.githubusercontent.com/MuRongPIG/Proxy-Master/main/http.txt",
    ),
    (
        "clarketm",
        "https://raw.githubusercontent.com/clarketm/proxy-list/master/proxy-list-raw.txt",
    ),
    (
        "roosterkid",
        "https://raw.githubusercontent.com/roosterkid/openproxylist/main/HTTPS_RAW.txt",
    ),
    (
        "zloi-user",
        "https://raw.githubusercontent.com/zloi-user/hideip.me/main/http.txt",
    ),
    (
        "prxchk",
        "https://raw.githubusercontent.com/prxchk/proxy-list/main/http.txt",
    ),
    (
        "ShiftyTR",
        "https://raw.githubusercontent.com/ShiftyTR/Proxy-List/master/http.txt",
    ),
];

/// A parsed upstream proxy candidate.
pub struct Candidate {
    pub addr: SocketAddr,
    pub auth: Option<Arc<(String, String)>>,
    pub source: &'static str,
}

/// Parses one list line. Accepts the formats used by the public lists:
/// `ip:port`, `ip:port:user:pass`, `user:pass@ip:port`, `[v6]:port`,
/// optionally prefixed with `http://` / `https://`. SOCKS lines are skipped.
pub fn parse_line(line: &str, source: &'static str) -> Option<Candidate> {
    parse_line_ex(line, source, false)
}

/// Same as [`parse_line`], but `allow_local` keeps loopback/private addresses
/// (used for `--proxy-file`, which is how the test harness injects upstreams).
pub fn parse_line_ex(line: &str, source: &'static str, allow_local: bool) -> Option<Candidate> {
    let mut s = line.trim();
    if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
        return None;
    }
    // Drop trailing inline comments and whitespace-separated metadata.
    if let Some(p) = s.find([' ', '\t', ',', '|', ';']) {
        s = &s[..p];
    }
    // Protocol handling: keep only HTTP-ish proxies.
    let mut auth: Option<Arc<(String, String)>> = None;
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("socks5://")
        .or_else(|| lower.strip_prefix("socks4://"))
        .or_else(|| lower.strip_prefix("socks://"))
    {
        let _ = rest;
        return None;
    }
    s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("HTTP://"))
        .or_else(|| s.strip_prefix("HTTPS://"))
        .unwrap_or(s);

    // user:pass@host:port
    if let Some((creds, hostport)) = s.split_once('@') {
        let (u, p) = creds.split_once(':')?;
        if u.is_empty() {
            return None;
        }
        auth = Some(Arc::new((u.to_string(), p.to_string())));
        s = hostport;
    }

    // host:port[:user:pass], with bracketed IPv6 support.
    let (host, port_and_rest) = if let Some(rest) = s.strip_prefix('[') {
        let (h, tail) = rest.split_once(']')?;
        (h, tail.strip_prefix(':')?)
    } else {
        s.split_once(':')?
    };
    let (port_str, mut rest_s) = match port_and_rest.split_once(':') {
        Some((p, r)) => (p, Some(r)),
        None => (port_and_rest, None),
    };
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    if auth.is_none()
        && let Some(r) = rest_s.take()
    {
        let (u, p) = r.split_once(':')?;
        if !u.is_empty() {
            auth = Some(Arc::new((u.to_string(), p.to_string())));
        }
    }
    if rest_s.is_some() {
        return None;
    }

    let ip: IpAddr = host.parse().ok()?;
    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    if !allow_local && (ip.is_loopback() || is_private(&ip)) {
        return None;
    }
    Some(Candidate {
        addr: SocketAddr::new(ip, port),
        auth,
        source,
    })
}

fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(line: &str) -> Option<String> {
        parse_line(line, "t").map(|c| c.addr.to_string())
    }

    #[test]
    fn parses_forms() {
        assert_eq!(a("1.2.3.4:8080").as_deref(), Some("1.2.3.4:8080"));
        assert_eq!(a("http://1.2.3.4:3128").as_deref(), Some("1.2.3.4:3128"));
        assert_eq!(a("  1.2.3.4:80  ").as_deref(), Some("1.2.3.4:80"));
        assert_eq!(a("1.2.3.4:8080\n").as_deref(), Some("1.2.3.4:8080"));
        assert_eq!(a("[2001:db8::1]:8080").as_deref(), Some("[2001:db8::1]:8080"));
        assert_eq!(a("1.2.3.4:1080:user:pass").as_deref(), Some("1.2.3.4:1080"));
        assert_eq!(a("user:pass@1.2.3.4:1080").as_deref(), Some("1.2.3.4:1080"));
        // rejected
        assert_eq!(a("socks5://1.2.3.4:1080"), None);
        assert_eq!(a("# comment 1.2.3.4:80"), None);
        assert_eq!(a("1.2.3.4"), None);
        assert_eq!(a("1.2.3.4:0"), None);
        assert_eq!(a("127.0.0.1:8080"), None);
    }

    #[test]
    fn keeps_credentials() {
        let c = parse_line("1.2.3.4:1080:bob:s3cr3t", "t").unwrap();
        let creds = c.auth.unwrap();
        assert_eq!(creds.0, "bob");
        assert_eq!(creds.1, "s3cr3t");
    }
}
