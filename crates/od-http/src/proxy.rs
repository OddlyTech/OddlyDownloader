//! Explicit proxy routing, with credentials limited to the proxy connector.

use od_core::proxy::{ProxyConfig, ProxyCredentials, normalize_endpoint};

use crate::TransferError;

pub fn configure(
    builder: reqwest::ClientBuilder,
    config: &ProxyConfig,
    credentials: Option<&ProxyCredentials>,
) -> Result<reqwest::ClientBuilder, TransferError> {
    match config {
        ProxyConfig::System => Ok(builder),
        ProxyConfig::Direct => Ok(builder.no_proxy()),
        ProxyConfig::Manual { url } => {
            let endpoint = normalize_endpoint(url).map_err(|_| TransferError::Request)?;
            let mut proxy = reqwest::Proxy::all(&endpoint).map_err(|_| TransferError::Request)?;
            if let Some(credentials) = credentials {
                if normalize_endpoint(&credentials.endpoint)
                    .map_err(|_| TransferError::ProxyAuthentication)?
                    != endpoint
                    || credentials.username.is_empty()
                    || credentials.username.len() > 255
                    || credentials
                        .username
                        .chars()
                        .any(|c| c.is_control() || c == ':')
                    || credentials.password.expose().chars().any(char::is_control)
                    || credentials.password.expose().len() > od_core::secrets::MAX_SECRET_BYTES
                    || (endpoint.starts_with("socks5") && credentials.password.expose().len() > 255)
                {
                    return Err(TransferError::ProxyAuthentication);
                }
                proxy = proxy.basic_auth(&credentials.username, credentials.password.expose());
            }
            // Explicit routing ignores environment and system exclusions.
            Ok(builder.no_proxy().proxy(proxy))
        }
    }
}
