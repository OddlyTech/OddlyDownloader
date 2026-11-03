//! Parsing of the response headers that decide how a download can proceed.

use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, DATE, ETAG,
    HeaderMap, LAST_MODIFIED,
};

pub(crate) fn response_filename(headers: &HeaderMap, url: &url::Url) -> String {
    let unique = |name| {
        let mut values = headers.get_all(name).iter();
        let first = values.next()?;
        if values.next().is_some() {
            return None;
        }
        first.to_str().ok()
    };
    od_core::naming::suggested_filename(unique(CONTENT_DISPOSITION), url, unique(CONTENT_TYPE))
}

/// A parsed `Content-Range: bytes <first>-<last>/<total>` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub first: u64,
    /// Inclusive.
    pub last: u64,
    /// `None` when the server sent `*` for the complete length.
    pub total: Option<u64>,
}

/// Parses a `Content-Range` value. Only the `bytes` unit is accepted.
pub fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.trim().strip_prefix("bytes ")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (first, last) = range.trim().split_once('-')?;
    let first = first.trim().parse().ok()?;
    let last = last.trim().parse().ok()?;
    if last < first {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        total => {
            let total: u64 = total.parse().ok()?;
            if last >= total {
                return None;
            }
            Some(total)
        }
    };
    Some(ContentRange { first, last, total })
}

/// What the first response says about the resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeInfo {
    /// Complete length of the resource, when known.
    pub total: Option<u64>,
    /// The server honoured the range request with `206 Partial Content`.
    pub ranged: bool,
    /// Offset of the first body byte of this response.
    pub body_offset: u64,
    /// Exclusive end of the declared range in a 206 response.
    pub body_end: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub date: Option<String>,
}

impl ProbeInfo {
    pub(crate) fn validator(&self) -> Option<crate::validator::Validator<'_>> {
        crate::validator::select(
            self.etag.as_deref(),
            self.last_modified.as_deref(),
            self.date.as_deref(),
        )
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProbeError {
    #[error("unexpected HTTP status {0}")]
    Status(u16),
    #[error("missing or malformed Content-Range in a 206 response")]
    BadContentRange,
    #[error("Content-Length does not match Content-Range")]
    BadContentLength,
    #[error("server did not honor the identity content-coding requirement")]
    UnsupportedContentEncoding,
    #[error("response contains ambiguous or unsupported entity-tag headers")]
    BadEntityTag,
}

/// Interprets the response to `GET` with `Range: bytes=<offset>-`.
pub fn interpret_probe(status: StatusCode, headers: &HeaderMap) -> Result<ProbeInfo, ProbeError> {
    for value in headers.get_all(CONTENT_ENCODING) {
        let identity = value.to_str().ok().is_some_and(|value| {
            value
                .split(',')
                .all(|coding| coding.trim().eq_ignore_ascii_case("identity"))
        });
        if !identity {
            return Err(ProbeError::UnsupportedContentEncoding);
        }
    }
    let header = |name| {
        let values = headers.get_all(name);
        let mut values = values.iter();
        let first = values.next()?;
        if values.next().is_some() {
            return None;
        }
        first.to_str().ok().map(str::to_owned)
    };
    // Retain weak and malformed tags so they cannot fall back to a date.
    let etag = header(ETAG);
    if headers.contains_key(ETAG) && etag.is_none() {
        return Err(ProbeError::BadEntityTag);
    }
    let last_modified = header(LAST_MODIFIED).filter(|value| !value.is_empty());
    let date = header(DATE);
    match status {
        StatusCode::PARTIAL_CONTENT => {
            let range = header(CONTENT_RANGE)
                .as_deref()
                .and_then(parse_content_range)
                .ok_or(ProbeError::BadContentRange)?;
            if range.total.is_none() {
                return Err(ProbeError::BadContentRange);
            }
            if let Some(length) = header(CONTENT_LENGTH)
                && length.parse::<u64>().ok() != Some(range.last - range.first + 1)
            {
                return Err(ProbeError::BadContentLength);
            }
            Ok(ProbeInfo {
                total: range.total,
                ranged: true,
                body_offset: range.first,
                body_end: Some(range.last + 1),
                etag,
                last_modified,
                date,
            })
        }
        StatusCode::OK => Ok(ProbeInfo {
            total: header(CONTENT_LENGTH).and_then(|length| length.parse().ok()),
            ranged: false,
            body_offset: 0,
            body_end: None,
            etag,
            last_modified,
            date,
        }),
        StatusCode::RANGE_NOT_SATISFIABLE
            if header(CONTENT_RANGE).as_deref() == Some("bytes */0") =>
        {
            Ok(ProbeInfo {
                total: Some(0),
                ranged: false,
                body_offset: 0,
                body_end: None,
                etag,
                last_modified,
                date,
            })
        }
        other => Err(ProbeError::Status(other.as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn ambiguous_response_names_fall_back_to_url_and_unambiguous_mime() {
        let url = url::Url::parse("https://example.test/%E4%B8%AD%E6%96%87?token=private").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
        headers.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=first.zip"),
        );
        headers.append(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=second.zip"),
        );
        assert_eq!(response_filename(&headers, &url), "中文.pdf");
        headers.append(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
        assert_eq!(response_filename(&headers, &url), "中文");
        headers.insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename*=UTF-8''%E6%8A%A5%E5%91%8A.zip"),
        );
        assert_eq!(response_filename(&headers, &url), "报告.zip");
    }

    #[test]
    fn content_range_variants() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange {
                first: 0,
                last: 99,
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("bytes 5-9/*").and_then(|r| r.total),
            None
        );
        assert_eq!(parse_content_range("bytes 9-5/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("bytes0-99/100"), None);
    }

    #[test]
    fn partial_content_is_ranged_but_weak_etags_cannot_validate_it() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-9/10"));
        headers.insert(ETAG, HeaderValue::from_static("W/\"weak\""));
        let info = interpret_probe(StatusCode::PARTIAL_CONTENT, &headers).unwrap();
        assert!(info.ranged);
        assert_eq!(info.total, Some(10));
        assert_eq!(info.body_end, Some(10));
        assert_eq!(info.etag.as_deref(), Some("W/\"weak\""));
        assert_eq!(info.validator(), None);
    }

    #[test]
    fn plain_ok_means_no_ranges() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("42"));
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        let info = interpret_probe(StatusCode::OK, &headers).unwrap();
        assert!(!info.ranged);
        assert_eq!(info.total, Some(42));
        assert_eq!(info.etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            interpret_probe(StatusCode::NOT_FOUND, &headers),
            Err(ProbeError::Status(404))
        );
    }

    #[test]
    fn content_coding_requires_only_identity_tokens() {
        for coding in ["identity", "Identity", "identity, identity"] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_ENCODING, HeaderValue::from_str(coding).unwrap());
            assert!(interpret_probe(StatusCode::OK, &headers).is_ok());
            headers.append(CONTENT_ENCODING, HeaderValue::from_static("br"));
            assert_eq!(
                interpret_probe(StatusCode::OK, &headers),
                Err(ProbeError::UnsupportedContentEncoding)
            );
        }
        for coding in ["gzip", "br", "", "gzip, identity"] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_ENCODING, HeaderValue::from_str(coding).unwrap());
            assert_eq!(
                interpret_probe(StatusCode::OK, &headers),
                Err(ProbeError::UnsupportedContentEncoding)
            );
        }
    }

    #[test]
    fn ambiguous_or_non_text_entity_tags_never_fall_back_to_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(
            LAST_MODIFIED,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        headers.insert(
            DATE,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:30:00 GMT"),
        );
        headers.insert(ETAG, HeaderValue::from_bytes(b"\"\xff\"").unwrap());
        assert_eq!(
            interpret_probe(StatusCode::OK, &headers),
            Err(ProbeError::BadEntityTag)
        );
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        headers.append(ETAG, HeaderValue::from_static("W/\"v2\""));
        assert_eq!(
            interpret_probe(StatusCode::OK, &headers),
            Err(ProbeError::BadEntityTag)
        );
    }
}
