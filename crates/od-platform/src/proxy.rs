//! Read-only static FTP proxy discovery. Automatic scripts are not evaluated.

use std::io;

#[derive(Default)]
pub struct StaticProxy {
    pub endpoint: Option<String>,
    pub bypass: Vec<String>,
    pub automatic: bool,
}

impl std::fmt::Debug for StaticProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticProxy")
            .field("configured", &self.endpoint.is_some())
            .field("automatic", &self.automatic)
            .finish_non_exhaustive()
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid system proxy configuration",
    )
}

/// Parse a WinINet static server list without confusing HTTP-only rules with FTP.
pub fn windows_static(
    enabled: bool,
    server: &str,
    bypass: &str,
    automatic: bool,
) -> io::Result<StaticProxy> {
    if server.len() > 32 * 1024
        || bypass.len() > 32 * 1024
        || server.chars().any(char::is_control)
        || bypass.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    let mut result = StaticProxy {
        endpoint: None,
        bypass: bypass
            .split(';')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        automatic,
    };
    if !enabled || server.trim().is_empty() {
        return Ok(result);
    }
    if !server.contains('=') {
        result.endpoint = Some(with_scheme(server.trim(), "http"));
        return Ok(result);
    }
    let mut ftp = None;
    let mut socks = None;
    for item in server.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let (scheme, endpoint) = item.split_once('=').ok_or_else(invalid)?;
        let slot = match scheme.trim().to_ascii_lowercase().as_str() {
            "ftp" | "ftps" => &mut ftp,
            "socks" => &mut socks,
            _ => continue,
        };
        if slot.is_some() || endpoint.trim().is_empty() {
            return Err(invalid());
        }
        *slot = Some(endpoint.trim().to_owned());
    }
    result.endpoint = ftp
        .map(|value| with_scheme(&value, "http"))
        // WinINet's unqualified SOCKS setting denotes SOCKS4, not SOCKS5.
        .or_else(|| socks.map(|value| with_scheme(&value, "socks4")));
    Ok(result)
}

fn with_scheme(value: &str, scheme: &str) -> String {
    if value.contains("://") {
        value.to_owned()
    } else {
        format!("{scheme}://{value}")
    }
}

#[cfg(windows)]
pub fn ftp_proxy() -> io::Result<StaticProxy> {
    fn optional<T>(result: windows_registry::Result<T>) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.code().0 as u32 == 0x80070002 => Ok(None),
            Err(_) => Err(io::Error::other("cannot read system proxy configuration")),
        }
    }
    let Some(settings) = optional(
        windows_registry::CURRENT_USER
            .open("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"),
    )?
    else {
        return Ok(StaticProxy::default());
    };
    let enabled = optional(settings.get_u32("ProxyEnable"))?.unwrap_or(0) != 0;
    let server = optional(settings.get_string("ProxyServer"))?.unwrap_or_default();
    let bypass = optional(settings.get_string("ProxyOverride"))?.unwrap_or_default();
    let pac =
        optional(settings.get_string("AutoConfigURL"))?.is_some_and(|value| !value.is_empty());
    let mut automatic = pac || optional(settings.get_u32("AutoDetect"))?.unwrap_or(0) != 0;
    if let Some(connections) = optional(settings.open("Connections"))?
        && let Some(value) = optional(connections.get_value("DefaultConnectionSettings"))?
    {
        if value.len() < 12 || value.len() > 64 * 1024 {
            return Err(invalid());
        }
        automatic |= value[8] & (4 | 8) != 0;
    }
    windows_static(enabled, &server, &bypass, automatic)
}

#[cfg(target_os = "macos")]
pub fn ftp_proxy() -> io::Result<StaticProxy> {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::{CFType, TCFType as _};
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::CFString;
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;
    let store = SCDynamicStoreBuilder::new("OddlyDownloader")
        .build()
        .ok_or_else(invalid)?;
    let Some(values) = store.get_proxies() else {
        return Ok(StaticProxy::default());
    };
    let number = |key: &str| {
        values
            .find(CFString::new(key))
            .and_then(|value| value.downcast::<CFNumber>())
            .and_then(|value| value.to_i32())
            .unwrap_or(0)
    };
    let string = |key: &str| {
        values
            .find(CFString::new(key))
            .and_then(|value| value.downcast::<CFString>())
            .map(|value| value.to_string())
    };
    let (kind, scheme, default_port) = if number("FTPEnable") != 0 {
        ("FTP", "http", 80)
    } else if number("SOCKSEnable") != 0 {
        ("SOCKS", "socks5h", 1080)
    } else {
        ("", "", 0)
    };
    let endpoint = if kind.is_empty() {
        None
    } else {
        let host = string(&format!("{kind}Proxy")).ok_or_else(invalid)?;
        if host.is_empty() || host.len() > 2048 || host.chars().any(char::is_control) {
            return Err(invalid());
        }
        let port = match number(&format!("{kind}Port")) {
            0 => default_port,
            port => u16::try_from(port).map_err(|_| invalid())?,
        };
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        Some(format!("{scheme}://{host}:{port}"))
    };
    let mut bypass = Vec::new();
    if let Some(array) = values
        .find(CFString::new("ExceptionsList"))
        .and_then(|value| value.downcast::<CFArray>())
    {
        if array.len() > 4096 {
            return Err(invalid());
        }
        for value in array.iter() {
            if value.is_null() {
                return Err(invalid());
            }
            // SCDynamicStore returns a property list: array elements are valid
            // CFType objects retained by the array for this entire iteration.
            let value = unsafe { CFType::wrap_under_get_rule(*value) };
            let value = value
                .downcast::<CFString>()
                .ok_or_else(invalid)?
                .to_string();
            if value.len() > 2048 || value.chars().any(char::is_control) {
                return Err(invalid());
            }
            bypass.push(value);
        }
    }
    if number("ExcludeSimpleHostnames") != 0 {
        bypass.push("<local>".into());
    }
    Ok(StaticProxy {
        endpoint,
        bypass,
        automatic: number("ProxyAutoConfigEnable") != 0 || number("ProxyAutoDiscoveryEnable") != 0,
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn ftp_proxy() -> io::Result<StaticProxy> {
    Ok(StaticProxy::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_ftp_rules_preserve_protocol_selection_bypass_and_automatic_flags() {
        let settings = windows_static(
            true,
            "http=web:80;ftp=files:81;socks=socks:1080",
            "<local>;*.example.test;127.*",
            false,
        )
        .unwrap();
        assert_eq!(settings.endpoint.as_deref(), Some("http://files:81"));
        assert_eq!(settings.bypass, ["<local>", "*.example.test", "127.*"]);
        assert!(!settings.automatic);
        assert!(
            windows_static(true, "http=web:80;https=web:81", "", false)
                .unwrap()
                .endpoint
                .is_none()
        );
        assert_eq!(
            windows_static(true, "all:8080", "", false)
                .unwrap()
                .endpoint
                .as_deref(),
            Some("http://all:8080")
        );
        assert_eq!(
            windows_static(true, "socks=legacy:1080", "", false)
                .unwrap()
                .endpoint
                .as_deref(),
            Some("socks4://legacy:1080")
        );
        assert!(
            windows_static(false, "all:8080", "", true)
                .unwrap()
                .automatic
        );
        assert!(windows_static(true, "ftp=one;ftp=two", "", false).is_err());
        assert!(windows_static(true, "ftp=one\r\nignored", "", false).is_err());
        assert!(
            !format!(
                "{:?}",
                windows_static(true, "http://fixture-user:fixture-secret@proxy", "", false)
                    .unwrap()
            )
            .contains("fixture-")
        );
    }
}
