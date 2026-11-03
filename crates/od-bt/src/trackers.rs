//! Public tracker subscriptions.
//!
//! Subscriptions and diagnostics are bounded; source URLs are redacted.

use std::collections::BTreeSet;
use std::time::Duration;

use url::Url;

/// Subscription sources tried by default. The jsDelivr mirrors come first
/// because raw.githubusercontent.com is often unreachable from mainland China.
pub const DEFAULT_SOURCES: &[&str] = &[
    "https://cdn.jsdelivr.net/gh/ngosang/trackerslist@master/trackers_best.txt",
    "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection@master/best.txt",
    "https://trackerslist.com/best.txt",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
];

/// Used when no subscription source can be reached.
pub const FALLBACK_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.dler.org:6969/announce",
    "udp://tracker.theoks.net:6969/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://tracker.filemail.com:6969/announce",
    "udp://tracker.gmi.gd:6969/announce",
    "udp://tracker.srv00.com:6969/announce",
    "http://tracker.opentrackr.org:1337/announce",
    "https://tracker.ghostchu-services.top:443/announce",
    "https://tracker.zhuqiy.com:443/announce",
];

/// Parses a tracker list with one URL per line (commas also separate).
///
/// Keeps only the schemes librqbit can announce to (`udp`, `http`, `https`),
/// skips blank lines and `#` comments, and drops duplicates while preserving
/// the original order.
pub fn parse_tracker_list(text: &str) -> Vec<Url> {
    let mut seen = BTreeSet::new();
    text.split(['\n', '\r', ','])
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| Url::parse(line).ok())
        .filter(|url| matches!(url.scheme(), "udp" | "http" | "https") && url.host_str().is_some())
        .filter(|url| seen.insert(url.as_str().to_owned()))
        .collect()
}

/// The built-in fallback list, parsed.
pub fn fallback_trackers() -> Vec<Url> {
    parse_tracker_list(&FALLBACK_TRACKERS.join("\n"))
}

/// What happened when fetching one subscription source.
#[derive(Debug)]
pub struct SourceReport {
    pub source: String,
    /// Number of usable trackers the source provided, or the fetch error.
    pub result: Result<usize, String>,
}

/// Fetches every source concurrently and merges the lists in source order.
///
/// Unreachable sources are reported but never fail the call; the caller falls
/// back to [`fallback_trackers`] when the merged list is empty.
pub async fn fetch_subscriptions(
    sources: &[&str],
    timeout: Duration,
) -> (Vec<Url>, Vec<SourceReport>) {
    let client = match reqwest::Client::builder().timeout(timeout).build() {
        Ok(client) => client,
        Err(_) => {
            let reports = sources
                .iter()
                .map(|source| SourceReport {
                    source: od_core::redact_source(source),
                    result: Err("creating tracker client failed".into()),
                })
                .collect();
            return (Vec::new(), reports);
        }
    };

    let mut fetches = tokio::task::JoinSet::new();
    for (index, source) in sources.iter().enumerate() {
        let client = client.clone();
        let source = (*source).to_owned();
        fetches.spawn(async move {
            let text = fetch_text(&client, &source).await;
            (index, od_core::redact_source(&source), text)
        });
    }
    let mut outcomes = Vec::with_capacity(sources.len());
    while let Some(joined) = fetches.join_next().await {
        if let Ok(outcome) = joined {
            outcomes.push(outcome);
        }
    }
    outcomes.sort_by_key(|(index, ..)| *index);

    let mut merged = String::new();
    let mut reports = Vec::with_capacity(outcomes.len());
    for (_, source, text) in outcomes {
        let result = text.map(|text| {
            let count = parse_tracker_list(&text).len();
            merged.push_str(&text);
            merged.push('\n');
            count
        });
        reports.push(SourceReport { source, result });
    }
    (parse_tracker_list(&merged), reports)
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let bytes = fetch_bytes(client, url, 2 * 1024 * 1024).await?;
    String::from_utf8(bytes).map_err(|_| "tracker subscription is not UTF-8".into())
}

pub(crate) async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| "metadata request failed")?
        .error_for_status()
        .map_err(|_| "metadata server returned an error status")?;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err("metadata response exceeds size limit".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "metadata body transfer failed")?
    {
        if chunk.len() > limit - bytes.len() {
            return Err("metadata response exceeds size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lines_and_commas_and_drops_duplicates() {
        let list = "udp://a.example:1337/announce\n\n\
                    # comment\r\n\
                    http://b.example/announce,udp://a.example:1337/announce\n\
                    https://c.example/announce";
        let parsed: Vec<_> = parse_tracker_list(list)
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            parsed,
            [
                "udp://a.example:1337/announce",
                "http://b.example/announce",
                "https://c.example/announce",
            ]
        );
    }

    #[test]
    fn rejects_unsupported_schemes_and_garbage() {
        let list = "wss://tracker.example/announce\nnot a url\nudp://ok.example:1/announce";
        let parsed = parse_tracker_list(list);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].scheme(), "udp");
    }

    #[test]
    fn fallback_list_is_valid_and_unique() {
        assert_eq!(fallback_trackers().len(), FALLBACK_TRACKERS.len());
    }

    #[tokio::test]
    async fn errors_redact_subscription_credentials_and_queries() {
        let server = od_http::test_server::TestServer::start(od_http::test_server::ServerConfig {
            faulty: 0..usize::MAX,
            fault: od_http::test_server::Fault::Forbidden,
            ..Default::default()
        })
        .await
        .unwrap();
        let mut source = server.url.clone();
        source.set_username("private-user").unwrap();
        source.set_password(Some("private-password")).unwrap();
        source.set_query(Some("token=private-token"));
        let (trackers, reports) =
            fetch_subscriptions(&[source.as_str()], Duration::from_secs(2)).await;
        assert!(trackers.is_empty());
        assert!(reports[0].result.is_err());
        assert!(!format!("{reports:?}").contains("private"));
        assert!(!format!("{reports:?}").contains("token="));
    }

    #[tokio::test]
    async fn bounded_metadata_rejects_bodies_with_and_without_content_length() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for unknown_length in [false, true] {
            let server =
                od_http::test_server::TestServer::start(od_http::test_server::ServerConfig {
                    size: 2048,
                    accept_ranges: false,
                    unknown_length,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(
                fetch_bytes(&client, server.url.as_str(), 1024)
                    .await
                    .unwrap_err(),
                "metadata response exceeds size limit"
            );
        }
    }
}
