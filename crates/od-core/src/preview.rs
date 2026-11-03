//! Advisory metadata for a source that has not been added as a task.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::{TaskOptions, validate_source};
use crate::secrets::RequestHeaders;

#[derive(Clone, Serialize, Deserialize)]
pub struct ProbeRequest {
    pub source: String,
    #[serde(default)]
    pub options: Option<TaskOptions>,
    #[serde(default)]
    pub headers: RequestHeaders,
}

impl ProbeRequest {
    pub fn validate(&self) -> anyhow::Result<url::Url> {
        let source = validate_source(&self.source)?;
        if let Some(options) = &self.options {
            options.validate()?;
        }
        self.headers.validate()?;
        if !self.headers.is_empty() && !matches!(source.scheme(), "http" | "https") {
            anyhow::bail!("request headers require an HTTP source");
        }
        Ok(source)
    }
}

impl fmt::Debug for ProbeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbeRequest")
            .field("source", &crate::redact_source(&self.source))
            .field("options", &self.options)
            .field("headers", &self.headers)
            .finish()
    }
}

/// No source URL, validators or raw response headers cross this boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePreview {
    pub file_name: String,
    pub total_bytes: Option<u64>,
    pub supports_resume: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_probe_requests_load_defaults_and_hide_request_secrets() {
        let mut request: ProbeRequest =
            serde_json::from_str(r#"{"source":"https://example.test/file?token=preview-private"}"#)
                .unwrap();
        assert!(request.options.is_none());
        assert!(request.headers.is_empty());
        assert!(request.validate().is_ok());
        assert!(!format!("{request:?}").contains("preview-private"));
        request.source = "https://user:preview-private@example.test/file".into();
        let error = request.validate().unwrap_err();
        assert!(!format!("{error:?} {request:?}").contains("preview-private"));
    }
}
