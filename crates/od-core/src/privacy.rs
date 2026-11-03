//! Display adapters that keep URL credentials and tokens out of diagnostics.

use std::fmt;

use url::Url;

/// A URL formatted without user information, query parameters or fragments.
/// Opaque URLs (including magnets) are represented by their scheme only.
#[derive(Clone, Copy)]
pub struct RedactedUrl<'a>(pub &'a Url);

impl fmt::Display for RedactedUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.cannot_be_a_base() {
            return write!(f, "{}:[redacted]", self.0.scheme());
        }
        let mut safe = self.0.clone();
        let _ = safe.set_username("");
        let _ = safe.set_password(None);
        safe.set_query(None);
        safe.set_fragment(None);
        fmt::Display::fmt(&safe, f)
    }
}

impl fmt::Debug for RedactedUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Formats an untrusted source string without ever echoing an invalid URL.
pub fn redact_source(source: &str) -> String {
    Url::parse(source)
        .map(|url| RedactedUrl(&url).to_string())
        .unwrap_or_else(|_| "[invalid URL]".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_debug_remove_all_secret_components() {
        let url = Url::parse("https://alice:password@example.test:8443/file?token=secret#private")
            .unwrap();
        let safe = RedactedUrl(&url);
        assert_eq!(safe.to_string(), "https://example.test:8443/file");
        assert_eq!(format!("{safe:?}"), safe.to_string());
        assert_eq!(url.password(), Some("password"));
    }

    #[test]
    fn invalid_and_opaque_urls_are_not_echoed() {
        assert_eq!(redact_source("password goes here"), "[invalid URL]");
        assert_eq!(redact_source("magnet:?xt=private"), "magnet:[redacted]");
        assert_eq!(redact_source("data:text/plain,secret"), "data:[redacted]");
    }
}
