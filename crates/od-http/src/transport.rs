//! Keep connection leases alive through body consumption and every redirect hop.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use reqwest::header::{
    AUTHORIZATION, COOKIE, HOST, HeaderValue, LOCATION, PROXY_AUTHORIZATION, REFERER,
};
use tokio_util::sync::CancellationToken;

use crate::budget::{ConnectionBudget, ConnectionPermit};
use crate::error::TransferError;
use crate::runtime_control::{ConnectionActivity, RuntimeControl};

#[derive(Clone)]
pub(crate) struct Transport {
    pub client: reqwest::Client,
    pub budget: Arc<ConnectionBudget>,
    pub control: Option<Arc<RuntimeControl>>,
    pub headers: Option<Arc<ScopedHeaders>>,
    pub authentication: Option<Arc<crate::auth::Authentication>>,
    pub connector_proxy_auth: bool,
}

pub(crate) struct ScopedHeaders {
    origin: String,
    values: reqwest::header::HeaderMap,
}

impl ScopedHeaders {
    fn has_authorization(&self) -> bool {
        self.values.contains_key(AUTHORIZATION)
    }

    pub fn new(
        source: &url::Url,
        headers: od_core::secrets::RequestHeaders,
    ) -> Result<Self, TransferError> {
        headers.validate().map_err(|_| TransferError::Request)?;
        let mut values = reqwest::header::HeaderMap::new();
        for (name, value) in &headers.0 {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| TransferError::Request)?;
            let mut value =
                HeaderValue::from_str(value.expose()).map_err(|_| TransferError::Request)?;
            value.set_sensitive(true);
            values.insert(name, value);
        }
        Ok(Self {
            origin: od_core::secrets::origin_key(source).map_err(|_| TransferError::Request)?,
            values,
        })
    }

    fn apply(&self, request: &mut reqwest::Request, allowed: bool) {
        let allowed = allowed
            && od_core::secrets::origin_key(request.url())
                .is_ok_and(|origin| origin == self.origin);
        for (name, value) in &self.values {
            request.headers_mut().insert(
                name.clone(),
                if allowed {
                    value.clone()
                } else {
                    HeaderValue::from_static("")
                },
            );
        }
    }
}

pub(crate) struct Response {
    response: reqwest::Response,
    _permit: ConnectionPermit,
    _activity: Option<ConnectionActivity>,
}

impl Deref for Response {
    type Target = reqwest::Response;
    fn deref(&self) -> &Self::Target {
        &self.response
    }
}

impl DerefMut for Response {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.response
    }
}

impl Transport {
    pub async fn send(
        &self,
        request: reqwest::RequestBuilder,
        cancel: &CancellationToken,
    ) -> Result<Response, TransferError> {
        let mut request = request.build().map_err(TransferError::from)?;
        let mut headers_allowed = true;
        let mut login_allowed = self
            .authentication
            .as_ref()
            .is_some_and(|auth| auth.allows(request.url()));
        let manual_authorization = self
            .headers
            .as_ref()
            .is_some_and(|headers| headers.has_authorization());
        let mut hop = 0;
        let mut authentication_retries = 0;
        let mut refreshed_nonce = false;
        loop {
            if let Some(headers) = &self.headers {
                headers.apply(&mut request, headers_allowed);
            }
            let mut signed = None;
            if let Some(authentication) = &self.authentication
                && !manual_authorization
            {
                if request.method() != reqwest::Method::GET {
                    return Err(TransferError::Authentication);
                }
                if login_allowed {
                    signed = authentication.cached(request.url())?;
                }
                request.headers_mut().insert(
                    AUTHORIZATION,
                    signed.as_ref().map_or_else(
                        || HeaderValue::from_static(""),
                        |signed| signed.value.clone(),
                    ),
                );
            }
            let permit = self
                .budget
                .acquire(request.url(), cancel)
                .await
                .map_err(|_| TransferError::Cancelled)?;
            let activity = self
                .control
                .as_ref()
                .map(|control| control.connection_started());
            let attempt = request.try_clone().ok_or(TransferError::Request)?;
            let response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransferError::Cancelled),
                result = self.client.execute(attempt) => result.map_err(|error| {
                    let error = TransferError::from(error);
                    if let Some(control) = &self.control {
                        control.failure(&od_core::hosts::host_key(request.url()).unwrap_or_default(), &error);
                    }
                    error
                })?,
            };
            // Custom clients must preserve the same per-hop budget guarantees.
            if response.url() != request.url() {
                return Err(TransferError::Request);
            }
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                if !login_allowed || manual_authorization || authentication_retries >= 2 {
                    return Err(TransferError::Authentication);
                }
                let previous = signed.as_ref().map(|signed| &signed.attempt);
                let stale = matches!(previous, Some(crate::auth::Attempt::Digest { .. }));
                if stale && refreshed_nonce {
                    return Err(TransferError::Authentication);
                }
                self.authentication
                    .as_ref()
                    .ok_or(TransferError::Authentication)?
                    .challenge(request.url(), response.headers(), previous)?;
                refreshed_nonce |= stale;
                authentication_retries += 1;
                // A one-slot budget must be able to admit the authenticated retry.
                drop(response);
                drop(activity);
                drop(permit);
                continue;
            }
            if response.status() == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED {
                return Err(TransferError::ProxyAuthentication);
            }
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if !response.status().is_success()
                    && response.status() != reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                {
                    let error = TransferError::Status(response.status().as_u16());
                    if let Some(control) = &self.control {
                        control.failure(
                            &od_core::hosts::host_key(request.url()).unwrap_or_default(),
                            &error,
                        );
                    }
                    return Err(error);
                }
                if let Some(control) = &self.control {
                    control.response_host(response.url());
                }
                return Ok(Response {
                    response,
                    _permit: permit,
                    _activity: activity,
                });
            }
            if hop == 10 {
                return Err(TransferError::Request);
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(TransferError::Request)?;
            if location.len() > 16 * 1024 {
                return Err(TransferError::Request);
            }
            let next = request
                .url()
                .join(location)
                .map_err(|_| TransferError::Request)?;
            if !matches!(next.scheme(), "http" | "https")
                || next.host_str().is_none()
                || !next.username().is_empty()
                || next.password().is_some()
            {
                return Err(TransferError::Request);
            }
            if next.origin() != request.url().origin() {
                headers_allowed = false;
                login_allowed = false;
                for header in [AUTHORIZATION, COOKIE, REFERER] {
                    // Client::execute merges default headers on every hop. An empty
                    // value prevents a removed credential from being reinserted.
                    request
                        .headers_mut()
                        .insert(header, HeaderValue::from_static(""));
                }
                if self.connector_proxy_auth {
                    request.headers_mut().remove(PROXY_AUTHORIZATION);
                } else {
                    request
                        .headers_mut()
                        .insert(PROXY_AUTHORIZATION, HeaderValue::from_static(""));
                }
            }
            login_allowed &= self
                .authentication
                .as_ref()
                .is_some_and(|auth| auth.allows(&next));
            request.headers_mut().remove(HOST);
            *request.url_mut() = next;
            hop += 1;
            authentication_retries = 0;
            refreshed_nonce = false;
            drop(response);
            drop(activity);
            drop(permit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderMap;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    async fn once(response: String) -> (url::Url, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut byte = [0u8; 1];
            while !bytes.ends_with(b"\r\n\r\n") && bytes.len() < 16 * 1024 {
                stream.read_exact(&mut byte).await.unwrap();
                bytes.push(byte[0]);
            }
            stream.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(bytes).unwrap()
        });
        (url, task)
    }

    #[tokio::test]
    async fn redirect_congestion_is_recorded_for_the_host_that_refused_the_request() {
        let (mut target, target_request) = once(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .into(),
        )
        .await;
        target.set_host(Some("localhost")).unwrap();
        let (source, source_request) = once(format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        let budget = Arc::new(ConnectionBudget::new(1, 1));
        let downloader = crate::Downloader::new(
            crate::client_builder().no_proxy().build().unwrap(),
            budget.clone(),
        );
        let directory = tempfile::tempdir().unwrap();
        let result = downloader
            .download(
                &source,
                &directory.path().join("file.bin"),
                &crate::DownloadOptions {
                    adaptive: true,
                    max_retries: 0,
                    ..Default::default()
                },
                Arc::new(crate::Progress::default()),
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err());
        source_request.await.unwrap();
        target_request.await.unwrap();
        assert!(budget.profile("127.0.0.1").is_none());
        let profile = budget.profile("localhost").unwrap();
        assert_eq!(profile.cap_connections, Some(2));
    }

    #[tokio::test]
    async fn cross_origin_redirect_releases_its_slot_and_cannot_reapply_default_credentials() {
        let (target, target_request) =
            once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into())
                .await;
        let (source, source_request) = once(format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Basic synthetic-private-auth"),
        );
        headers.insert(
            COOKIE,
            HeaderValue::from_static("session=synthetic-private-cookie"),
        );
        headers.insert(
            REFERER,
            HeaderValue::from_static("https://example.test/?synthetic-private-query"),
        );
        let client = crate::client_builder()
            .no_proxy()
            .default_headers(headers)
            .build()
            .unwrap();
        let transport = Transport {
            client: client.clone(),
            budget: Arc::new(ConnectionBudget::new(1, 1)),
            control: None,
            headers: None,
            authentication: None,
            connector_proxy_auth: false,
        };
        let mut response = tokio::time::timeout(
            Duration::from_secs(5),
            transport.send(client.get(source), &CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.unwrap() {
            body.extend_from_slice(&chunk);
        }
        assert_eq!(body, b"ok");
        assert!(source_request.await.unwrap().contains("synthetic-private"));
        assert!(!target_request.await.unwrap().contains("synthetic-private"));
    }

    #[tokio::test]
    async fn custom_headers_are_not_reintroduced_after_a_cross_origin_return_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source =
            url::Url::parse(&format!("http://{}/start", listener.local_addr().unwrap())).unwrap();
        let returned = source.join("/finish").unwrap();
        let (target, target_request) = once(format!("HTTP/1.1 302 Found\r\nLocation: {returned}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        let requests = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut byte = [0u8; 1];
                while !bytes.ends_with(b"\r\n\r\n") && bytes.len() < 16 * 1024 {
                    stream.read_exact(&mut byte).await.unwrap();
                    bytes.push(byte[0]);
                }
                requests.push(String::from_utf8(bytes).unwrap());
                let response = if index == 0 {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        let headers = serde_json::from_str(r#"{"Cookie":"synthetic-private-cookie","X-Api-Key":"synthetic-private-key","User-Agent":"synthetic-private-agent"}"#).unwrap();
        let mut defaults = HeaderMap::new();
        defaults.insert(
            "x-api-key",
            HeaderValue::from_static("synthetic-private-default"),
        );
        let client = crate::client_builder()
            .no_proxy()
            .default_headers(defaults)
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("file");
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            crate::Downloader::new(client, Arc::new(ConnectionBudget::new(1, 1)))
                .with_request_headers(&source, headers)
                .unwrap()
                .download(
                    &source,
                    &destination,
                    &crate::DownloadOptions::default(),
                    Arc::new(crate::Progress::default()),
                    CancellationToken::new(),
                ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            outcome,
            crate::Outcome::Completed { bytes: 2, .. }
        ));
        let requests = requests.await.unwrap();
        assert!(requests[0].contains("synthetic-private-key"));
        assert!(!requests[1].contains("synthetic-private"));
        assert!(!target_request.await.unwrap().contains("synthetic-private"));
        assert_eq!(std::fs::read(destination).unwrap(), b"ok");
    }
}
