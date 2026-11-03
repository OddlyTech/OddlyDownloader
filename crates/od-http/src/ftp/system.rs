//! FTP-specific system proxy selection, snapshotted once for the entire transfer.

use crate::TransferError;
use od_platform::proxy::StaticProxy;
use std::net::IpAddr;
use url::Url;

pub(super) fn endpoint(source: &Url) -> Result<Option<String>, TransferError> {
    select(
        source,
        |key| std::env::var(key).ok(),
        || od_platform::proxy::ftp_proxy().map_err(|_| TransferError::UnsupportedProxy),
    )
}

fn select(
    source: &Url,
    env: impl Fn(&str) -> Option<String>,
    system: impl FnOnce() -> Result<StaticProxy, TransferError>,
) -> Result<Option<String>, TransferError> {
    let read = |lower: &str, upper: &str| {
        env(lower)
            .filter(|s| !s.is_empty())
            .or_else(|| env(upper).filter(|s| !s.is_empty()))
    };
    let endpoint = if source.scheme() == "ftps" {
        read("ftps_proxy", "FTPS_PROXY")
    } else {
        None
    }
    .or_else(|| read("ftp_proxy", "FTP_PROXY"))
    .or_else(|| read("all_proxy", "ALL_PROXY"));
    let no_proxy = read("no_proxy", "NO_PROXY");
    let settings = if endpoint.is_some() {
        StaticProxy {
            endpoint,
            bypass: Vec::new(),
            automatic: false,
        }
    } else {
        system()?
    };
    let bypass = no_proxy
        .map(|value| value.split(',').map(str::to_owned).collect())
        .unwrap_or(settings.bypass);
    let host = source
        .host_str()
        .ok_or(TransferError::FtpProtocol)?
        .trim_matches(['[', ']']);
    if bypass
        .iter()
        .any(|pattern| bypasses(host, source.port().unwrap_or(21), pattern))
    {
        return Ok(None);
    }
    if settings.automatic {
        return Err(TransferError::UnsupportedProxy);
    }
    Ok(settings.endpoint)
}

fn bypasses(host: &str, port: u16, pattern: &str) -> bool {
    if pattern.len() > 2048 {
        return false;
    }
    let mut pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    let ip = host.parse::<IpAddr>().ok();
    if pattern.eq_ignore_ascii_case("<local>") {
        return ip.is_none() && !host.contains('.');
    }
    if let Ok(network) = pattern.parse::<ipnet::IpNet>() {
        return ip.is_some_and(|ip| network.contains(&ip));
    }
    if let Some(bracketed) = pattern.strip_prefix('[') {
        let Some((name, suffix)) = bracketed.split_once(']') else {
            return false;
        };
        if !suffix.is_empty() && suffix.strip_prefix(':').and_then(|p| p.parse().ok()) != Some(port)
        {
            return false;
        }
        return name
            .parse::<IpAddr>()
            .ok()
            .is_some_and(|address| Some(address) == ip);
    }
    if let Ok(address) = pattern.parse::<IpAddr>() {
        return Some(address) == ip;
    }
    if let Some((name, explicit_port)) = pattern.rsplit_once(':') {
        if explicit_port.parse::<u16>().ok() != Some(port) {
            return false;
        }
        pattern = name;
    }
    let host = host.to_ascii_lowercase();
    let pattern = pattern.to_ascii_lowercase();
    if pattern.contains('*') {
        return wildcard(&host, &pattern);
    }
    if ip.is_some() {
        return false;
    }
    let pattern = pattern.trim_start_matches('.');
    host == pattern
        || host
            .strip_suffix(pattern)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn wildcard(host: &str, pattern: &str) -> bool {
    let (host, pattern) = (host.as_bytes(), pattern.as_bytes());
    let (mut h, mut p, mut star, mut retry) = (0, 0, None, 0);
    while h < host.len() {
        if p < pattern.len() && pattern[p] == host[h] {
            h += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = h;
        } else if let Some(at) = star {
            retry += 1;
            h = retry;
            p = at + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_ftp_selection_uses_ftp_environment_bypass_and_explicit_failures() {
        let url = Url::parse("ftps://server.example.test/file").unwrap();
        let env = |name: &str| match name {
            "ftp_proxy" => Some("http://ftp-proxy:88".into()),
            "all_proxy" => Some("socks5h://fallback:1080".into()),
            _ => None,
        };
        assert_eq!(
            select(&url, env, || panic!(
                "environment route must not read OS settings"
            ))
            .unwrap()
            .as_deref(),
            Some("http://ftp-proxy:88")
        );
        let system = || {
            Ok(StaticProxy {
                endpoint: Some("http://system:80".into()),
                automatic: true,
                bypass: vec!["*.example.test".into()],
            })
        };
        assert!(select(&url, |_| None, system).unwrap().is_none());
        assert!(matches!(
            select(
                &url,
                |key| (key == "NO_PROXY").then(|| "unrelated.invalid".into()),
                system
            ),
            Err(TransferError::UnsupportedProxy)
        ));
        assert_eq!(
            select(
                &url,
                |key| (key == "ftps_proxy").then(|| "https://secure:8443".into()),
                system
            )
            .unwrap()
            .as_deref(),
            Some("https://secure:8443")
        );
    }

    #[test]
    fn system_bypass_rules_respect_domain_boundaries_ports_ipv6_and_networks() {
        for (host, port, rule, expected) in [
            ("files.example.test", 21, "example.test", true),
            ("notexample.test", 21, "example.test", false),
            ("files.example.test", 21, "*.example.test", true),
            ("server", 21, "<local>", true),
            ("example.test", 21, "example.test:2121", false),
            ("::1", 21, "[::1]:21", true),
            ("::1", 2121, "[::1]:21", false),
            ("127.1.2.3", 21, "127.*", true),
            ("192.0.2.1", 21, "192.0.2.0/24", true),
            ("192.0.3.1", 21, "192.0.2.0/24", false),
        ] {
            assert_eq!(bypasses(host, port, rule), expected, "{host} {rule}");
        }
    }
}
