//! Validated proxy endpoints and settings; credentials are stored separately.

use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ProxyConfig {
    #[default]
    System,
    Direct,
    Manual {
        url: String,
    },
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System => f.write_str("ProxyConfig::System"),
            Self::Direct => f.write_str("ProxyConfig::Direct"),
            Self::Manual { url } => f
                .debug_tuple("ProxyConfig::Manual")
                .field(&crate::redact_source(url))
                .finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("invalid proxy configuration")]
pub struct ProxyError;

impl ProxyConfig {
    pub fn parse(value: &str) -> Result<Self, ProxyError> {
        match value.to_ascii_lowercase().as_str() {
            "system" => Ok(Self::System),
            "direct" => Ok(Self::Direct),
            _ => Ok(Self::Manual {
                url: normalize_endpoint(value)?,
            }),
        }
    }

    pub fn validate(&self) -> Result<(), ProxyError> {
        if let Self::Manual { url } = self {
            normalize_endpoint(url)?;
        }
        Ok(())
    }

    pub fn endpoint(&self) -> Result<Option<String>, ProxyError> {
        match self {
            Self::Manual { url } => normalize_endpoint(url).map(Some),
            _ => Ok(None),
        }
    }
}

pub fn normalize_endpoint(value: &str) -> Result<String, ProxyError> {
    if value.len() > 2048 || value.chars().any(char::is_control) {
        return Err(ProxyError);
    }
    let mut url = Url::parse(value).map_err(|_| ProxyError)?;
    let default_port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => return Err(ProxyError),
    };
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(ProxyError);
    }
    let host = url::Host::parse(url.host_str().ok_or(ProxyError)?)
        .map_err(|_| ProxyError)?
        .to_string();
    url.set_host(Some(&host)).map_err(|_| ProxyError)?;
    url.set_port(Some(url.port().unwrap_or(default_port)))
        .map_err(|_| ProxyError)?;
    url.set_path("/");
    Ok(url.into())
}

pub struct ProxyCredentials {
    pub endpoint: String,
    pub username: String,
    pub password: crate::secrets::SecretText,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ProxyLoginInput {
    pub endpoint: String,
    pub username: String,
    pub password: crate::secrets::SecretText,
}

impl std::fmt::Debug for ProxyLoginInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyLoginInput([REDACTED])")
    }
}

impl ProxyLoginInput {
    pub fn validate(&self) -> Result<(), ProxyError> {
        let endpoint = normalize_endpoint(&self.endpoint)?;
        if self.username.is_empty()
            || self.username.len() > 255
            || self.username.chars().any(|c| c.is_control() || c == ':')
            || self.password.expose().chars().any(char::is_control)
            || self.password.expose().len() > crate::secrets::MAX_SECRET_BYTES
            || (endpoint.starts_with("socks5") && self.password.expose().len() > 255)
        {
            return Err(ProxyError);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyLogin {
    pub id: i64,
    pub endpoint: String,
    pub username: String,
    #[serde(default)]
    pub revision: u64,
}

impl ProxyLogin {
    pub fn version(&self) -> crate::secrets::LoginVersion {
        crate::secrets::LoginVersion {
            id: self.id,
            revision: self.revision,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProxyReference {
    pub login: ProxyLogin,
    pub key: crate::secrets::SecretId,
}

impl std::fmt::Debug for ProxyCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyCredentials([REDACTED])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_endpoints_are_normalized_without_allowing_embedded_credentials_or_paths() {
        assert_eq!(
            normalize_endpoint("http://EXAMPLE.test:80").unwrap(),
            "http://example.test/"
        );
        assert_eq!(
            normalize_endpoint("socks5h://[::1]").unwrap(),
            "socks5h://[::1]:1080/"
        );
        assert_eq!(
            normalize_endpoint("socks5://EXAMPLE.test").unwrap(),
            "socks5://example.test:1080/"
        );
        for invalid in [
            "ftp://proxy.test",
            "http://user:fixture-password@proxy.test",
            "https://proxy.test/path",
            "socks5://proxy.test?token=fixture-secret",
            "http://proxy.test/#fragment",
            "http://proxy.test:0",
            "http://proxy.\ntest",
        ] {
            assert!(normalize_endpoint(invalid).is_err());
        }
        assert!(matches!(
            ProxyConfig::parse("system").unwrap(),
            ProxyConfig::System
        ));
        assert!(matches!(
            ProxyConfig::parse("direct").unwrap(),
            ProxyConfig::Direct
        ));
        let invalid = ProxyConfig::Manual {
            url: "http://user:fixture-password@proxy.test/?token=fixture-secret".into(),
        };
        assert!(!format!("{invalid:?}").contains("fixture-"));
    }
}
