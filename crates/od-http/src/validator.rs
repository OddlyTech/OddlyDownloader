//! Strong validators for combining bytes from separate HTTP responses.

use std::time::Duration;

/// A conservative margin when the origin's clock relationship is unknown.
const DATE_MARGIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Validator<'a> {
    Etag(&'a str),
    LastModified(&'a str),
}

impl<'a> Validator<'a> {
    pub(crate) fn value(self) -> &'a str {
        match self {
            Self::Etag(value) | Self::LastModified(value) => value,
        }
    }
}

pub(crate) fn select<'a>(
    etag: Option<&'a str>,
    last_modified: Option<&'a str>,
    date: Option<&str>,
) -> Option<Validator<'a>> {
    if let Some(etag) = etag {
        // RFC 9110 section 13.1.5 only permits a date when there is no ETag;
        // a weak or malformed tag must not silently fall back to a date.
        return strong_etag(etag).then_some(Validator::Etag(etag));
    }
    let modified = last_modified?;
    let modified_time = httpdate::parse_http_date(modified).ok()?;
    let response_time = httpdate::parse_http_date(date?).ok()?;
    (response_time.duration_since(modified_time).ok()? >= DATE_MARGIN)
        .then_some(Validator::LastModified(modified))
}

fn strong_etag(value: &str) -> bool {
    let Some(opaque) = value.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return false;
    };
    opaque
        .bytes()
        .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte) || byte >= 0x80)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODIFIED: &str = "Wed, 21 Oct 2015 07:28:00 GMT";
    const DATE: &str = "Wed, 21 Oct 2015 07:30:00 GMT";

    #[test]
    fn only_strong_entity_tags_can_identify_partial_bytes() {
        for tag in ["\"\"", "\"v1\"", "\"path\\tag\""] {
            assert_eq!(select(Some(tag), None, None), Some(Validator::Etag(tag)));
        }
        for tag in [
            "",
            "\"",
            "W/\"weak\"",
            "\"space inside\"",
            "\"quote\"inside\"",
            "\"tab\tinside\"",
            "\"delete\u{7f}\"",
        ] {
            assert_eq!(select(Some(tag), Some(MODIFIED), Some(DATE)), None);
        }
    }

    #[test]
    fn date_validators_require_valid_dates_and_a_clock_margin() {
        for date in [
            None,
            Some("invalid"),
            Some("Wed, 21 Oct 2015 07:27:59 GMT"),
            Some(MODIFIED),
            Some("Wed, 21 Oct 2015 07:28:59 GMT"),
        ] {
            assert_eq!(select(None, Some(MODIFIED), date), None);
        }
        assert_eq!(select(None, Some("invalid"), Some(DATE)), None);
        assert_eq!(
            select(None, Some(MODIFIED), Some("Wed, 21 Oct 2015 07:29:00 GMT")),
            Some(Validator::LastModified(MODIFIED))
        );
        assert_eq!(
            select(None, Some(MODIFIED), Some(DATE)),
            Some(Validator::LastModified(MODIFIED))
        );
    }
}
