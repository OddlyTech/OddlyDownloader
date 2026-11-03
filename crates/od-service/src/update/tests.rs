use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use od_core::update::{
    ManifestDocument, ManifestEnvelope, PackageDocument, TrustedKey, manifest_signature_input,
    package_signature_input,
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_rustls::{TlsAcceptor, rustls};

const NOW: u64 = 2_000_000;
const TARGET: &str = "x86_64-pc-windows-msvc";

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    chunked: bool,
    declared: Option<u64>,
    gate: Option<Arc<Gate>>,
}

impl Reply {
    fn body(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body,
            chunked: false,
            declared: None,
            gate: None,
        }
    }

    fn redirect(location: &str) -> Self {
        Self {
            status: 302,
            headers: vec![("Location", location.into())],
            ..Self::body(Vec::new())
        }
    }
}

struct Fixture {
    base: Url,
    certificate: reqwest::Certificate,
    routes: Arc<Mutex<BTreeMap<String, Reply>>>,
    requests: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
    pair: Ed25519KeyPair,
    content: Vec<u8>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("https://{}/", listener.local_addr().unwrap())).unwrap();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])
                .unwrap();
        let certificate = reqwest::Certificate::from_der(cert.der().as_ref()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let routes = Arc::new(Mutex::new(BTreeMap::<String, Reply>::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shared_routes = routes.clone();
        let shared_requests = requests.clone();
        let server = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { break; };
                        let acceptor = acceptor.clone();
                        let routes = shared_routes.clone();
                        let requests = shared_requests.clone();
                        connections.spawn(async move {
                            let Ok(mut stream) = acceptor.accept(socket).await else { return; };
                            let mut head = Vec::new();
                            while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
                                let Ok(byte) = stream.read_u8().await else { return; };
                                head.push(byte);
                            }
                            let head = String::from_utf8(head).unwrap();
                            let route = head.split_ascii_whitespace().nth(1).unwrap_or("/")
                                .split('?').next().unwrap().to_owned();
                            requests.lock().unwrap().push(head);
                            let reply = routes.lock().unwrap().get(&route).cloned().unwrap_or_else(|| {
                                Reply { status: 404, ..Reply::body(Vec::new()) }
                            });
                            let mut headers = format!("HTTP/1.1 {} Fixture\r\nConnection: close\r\n", reply.status);
                            if reply.chunked {
                                headers.push_str("Transfer-Encoding: chunked\r\n");
                            } else {
                                headers.push_str(&format!("Content-Length: {}\r\n", reply.declared.unwrap_or(reply.body.len() as u64)));
                            }
                            for (name, value) in reply.headers {
                                headers.push_str(&format!("{name}: {value}\r\n"));
                            }
                            headers.push_str("\r\n");
                            if stream.write_all(headers.as_bytes()).await.is_err() { return; }
                            for (index, bytes) in reply.body.chunks(1024).enumerate() {
                                if reply.chunked && stream.write_all(format!("{:x}\r\n", bytes.len()).as_bytes()).await.is_err() { return; }
                                if stream.write_all(bytes).await.is_err() { return; }
                                if reply.chunked && stream.write_all(b"\r\n").await.is_err() { return; }
                                if index == 0 && let Some(gate) = &reply.gate {
                                    let _ = stream.flush().await;
                                    gate.entered.notify_one();
                                    gate.release.notified().await;
                                }
                            }
                            if reply.chunked { let _ = stream.write_all(b"0\r\n\r\n").await; }
                            let _ = stream.shutdown().await;
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Self {
            base,
            certificate,
            routes,
            requests,
            server,
            pair: Ed25519KeyPair::from_seed_unchecked(&[51; 32]).unwrap(),
            content: (0..128 * 1024).map(|index| (index % 251) as u8).collect(),
        }
    }

    fn route(&self, path: &str, reply: Reply) {
        self.routes.lock().unwrap().insert(path.into(), reply);
    }

    fn document(&self) -> ManifestDocument {
        let digest: [u8; 32] = Sha256::digest(&self.content).into();
        let signature = self.pair.sign(
            &package_signature_input(
                "0.2.0",
                TARGET,
                PackageFormat::Nsis,
                self.content.len() as u64,
                &digest,
            )
            .unwrap(),
        );
        ManifestDocument {
            product: "OddlyDownloader".into(),
            channel: ReleaseChannel::Stable,
            version: "0.2.0".into(),
            published_at: NOW - 60,
            expires_at: NOW + 3600,
            notes: "Offline fixture only; never executed.".into(),
            packages: vec![PackageDocument {
                target: TARGET.into(),
                format: PackageFormat::Nsis,
                url: self
                    .base
                    .join("package?token=synthetic-query")
                    .unwrap()
                    .into(),
                bytes: self.content.len() as u64,
                sha256: hex(&digest),
                signature: hex(signature.as_ref()),
            }],
        }
    }

    fn envelope(&self, document: &ManifestDocument) -> Vec<u8> {
        let payload = serde_json::to_string(document).unwrap();
        let signature = self.pair.sign(&manifest_signature_input(&payload).unwrap());
        serde_json::to_vec(&ManifestEnvelope {
            format_version: 1,
            key_id: "fixture".into(),
            payload,
            signature: hex(signature.as_ref()),
        })
        .unwrap()
    }

    fn source(&self) -> UpdateSource {
        UpdateSource {
            manifest_url: self.base.join("manifest?token=synthetic-query").unwrap(),
            verifier: ManifestVerifier::new(vec![
                TrustedKey::new(
                    "fixture".into(),
                    self.pair.public_key().as_ref().try_into().unwrap(),
                )
                .unwrap(),
            ])
            .unwrap(),
            current_version: "0.1.0".into(),
            channel: ReleaseChannel::Stable,
            target: TARGET.into(),
        }
    }

    fn client(&self) -> UpdateClient {
        let mut client = UpdateClient::from_builder(
            self.source(),
            od_http::download::client_builder()
                .no_proxy()
                .add_root_certificate(self.certificate.clone()),
        )
        .unwrap();
        client.now = Arc::new(|| NOW);
        client
    }

    fn serve_release(&self) {
        self.route("/manifest", Reply::body(self.envelope(&self.document())));
        self.route("/package", Reply::body(self.content.clone()));
    }

    async fn release(&self, client: &UpdateClient) -> Arc<VerifiedUpdate> {
        let result = bounded(client.check(&CancellationToken::new()))
            .await
            .unwrap();
        let ReleaseCheck::Available(release) = result else {
            panic!("fixture should be newer");
        };
        Arc::new(release)
    }
}

fn hex(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("local fixture timed out")
}

fn empty(path: &Path) -> bool {
    !path.exists() || std::fs::read_dir(path).unwrap().next().is_none()
}

#[tokio::test]
async fn https_release_downloads_with_safe_redirects_and_requires_reverification() {
    let fixture = Fixture::start().await;
    fixture.serve_release();
    fixture.route("/manifest", Reply::redirect("/metadata"));
    fixture.route(
        "/metadata",
        Reply::body(fixture.envelope(&fixture.document())),
    );
    fixture.route("/package", Reply::redirect("/artifact"));
    fixture.route("/artifact", Reply::body(fixture.content.clone()));
    let client = fixture.client();
    let release = fixture.release(&client).await;
    let cache = tempfile::tempdir().unwrap();
    let (progress, latest) = watch::channel(DownloadProgress::default());
    let cancel = CancellationToken::new();
    let staged = bounded(client.download(
        release,
        PackageFormat::Nsis,
        cache.path(),
        &cancel,
        Some(&progress),
    ))
    .await
    .unwrap();
    assert_eq!(staged.version(), "0.2.0");
    assert_eq!(staged.format(), PackageFormat::Nsis);
    assert!(staged.path().starts_with(cache.path()));
    assert_eq!(std::fs::read(staged.path()).unwrap(), fixture.content);
    assert_eq!(
        *latest.borrow(),
        DownloadProgress {
            received: fixture.content.len() as u64,
            total: fixture.content.len() as u64
        }
    );
    bounded(staged.verify(NOW, &cancel)).await.unwrap();
    assert_eq!(
        bounded(staged.verify(NOW + 3600, &cancel)).await,
        Err(UpdateError::Time.into())
    );
    let mut corrupt = fixture.content.clone();
    corrupt[0] ^= 1;
    std::fs::write(staged.path(), corrupt).unwrap();
    assert_eq!(
        bounded(staged.verify(NOW, &cancel)).await,
        Err(UpdateError::PackageChecksum.into())
    );
    drop(staged);
    assert!(empty(cache.path()));
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for request in requests.iter() {
        for name in ["cookie:", "authorization:", "referer:"] {
            assert!(!request.to_ascii_lowercase().contains(name));
        }
        assert!(
            request
                .to_ascii_lowercase()
                .contains("accept-encoding: identity")
        );
    }
}

#[tokio::test]
async fn same_version_is_current_only_after_the_entire_signed_document_is_checked() {
    let fixture = Fixture::start().await;
    fixture.serve_release();
    let mut client = fixture.client();
    client.source.current_version = "0.2.0+installed".into();
    assert!(matches!(
        bounded(client.check(&CancellationToken::new())).await,
        Ok(ReleaseCheck::Current)
    ));
    let mut document = fixture.document();
    document.packages[0].signature = "00".repeat(64);
    fixture.route("/manifest", Reply::body(fixture.envelope(&document)));
    assert_eq!(
        bounded(client.check(&CancellationToken::new())).await.err(),
        Some(UpdateError::PackageSignature.into())
    );
}

#[tokio::test]
async fn bad_certificate_and_unsafe_redirects_fail_without_forwarding_requests() {
    let fixture = Fixture::start().await;
    fixture.serve_release();
    let client = UpdateClient::new(fixture.source(), &ProxyConfig::Direct, None).unwrap();
    assert_eq!(
        bounded(client.check(&CancellationToken::new())).await.err(),
        Some(FetchError::Network)
    );
    assert!(fixture.requests.lock().unwrap().is_empty());
    let client = fixture.client();
    for location in [
        "http://127.0.0.1:1/leak",
        "https://user:synthetic-password@127.0.0.1:1/leak",
        "https://127.0.0.1:1/leak#fragment",
        "file:///update",
        "https://127.0.0.1:0/leak",
    ] {
        fixture.requests.lock().unwrap().clear();
        fixture.route("/manifest", Reply::redirect(location));
        let error = bounded(client.check(&CancellationToken::new()))
            .await
            .err()
            .unwrap();
        assert_eq!(error, FetchError::Redirect);
        assert!(!format!("{error:?}: {error}").contains("synthetic"));
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    }
    fixture.requests.lock().unwrap().clear();
    fixture.route("/manifest", Reply::redirect("/manifest"));
    assert_eq!(
        bounded(client.check(&CancellationToken::new())).await.err(),
        Some(FetchError::Redirect)
    );
    assert_eq!(fixture.requests.lock().unwrap().len(), REDIRECT_LIMIT + 1);
}

#[tokio::test]
async fn manifest_limits_apply_to_status_encoding_declared_and_streamed_bytes() {
    let fixture = Fixture::start().await;
    let client = fixture.client();
    let body = fixture.envelope(&fixture.document());
    for (reply, expected) in [
        (
            Reply {
                status: 206,
                ..Reply::body(body.clone())
            },
            FetchError::Status,
        ),
        (
            Reply {
                headers: vec![("Content-Encoding", "gzip".into())],
                ..Reply::body(body.clone())
            },
            FetchError::Encoding,
        ),
        (
            Reply {
                headers: vec![
                    ("Content-Encoding", "identity".into()),
                    ("Content-Encoding", "gzip".into()),
                ],
                ..Reply::body(body.clone())
            },
            FetchError::Encoding,
        ),
        (
            Reply {
                declared: Some(MANIFEST_LIMIT + 1),
                ..Reply::body(body)
            },
            FetchError::Size,
        ),
        (
            Reply {
                chunked: true,
                ..Reply::body(vec![b'x'; MANIFEST_LIMIT as usize + 1])
            },
            FetchError::Size,
        ),
    ] {
        fixture.route("/manifest", reply);
        assert_eq!(
            bounded(client.check(&CancellationToken::new())).await.err(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn corrupt_short_and_oversized_packages_never_leave_ready_files() {
    let fixture = Fixture::start().await;
    fixture.serve_release();
    let client = fixture.client();
    let release = fixture.release(&client).await;
    let cache = tempfile::tempdir().unwrap();
    let mut corrupt = fixture.content.clone();
    corrupt[0] ^= 1;
    let mut long = fixture.content.clone();
    long.push(1);
    for (reply, expected) in [
        (Reply::body(corrupt), UpdateError::PackageChecksum.into()),
        (
            Reply {
                chunked: true,
                ..Reply::body(long)
            },
            FetchError::Size,
        ),
        (
            Reply {
                chunked: true,
                ..Reply::body(vec![7; 2048])
            },
            UpdateError::PackageSize.into(),
        ),
        (
            Reply {
                declared: Some(fixture.content.len() as u64),
                ..Reply::body(vec![7; 2048])
            },
            FetchError::Network,
        ),
        (
            Reply {
                declared: Some(fixture.content.len() as u64 + 1),
                ..Reply::body(Vec::new())
            },
            FetchError::Size,
        ),
        (
            Reply {
                headers: vec![("Content-Encoding", "gzip".into())],
                ..Reply::body(fixture.content.clone())
            },
            FetchError::Encoding,
        ),
    ] {
        fixture.route("/package", reply);
        let result = bounded(client.download(
            release.clone(),
            PackageFormat::Nsis,
            cache.path(),
            &CancellationToken::new(),
            None,
        ))
        .await;
        assert_eq!(result.err(), Some(expected));
        assert!(empty(cache.path()));
    }
}

#[tokio::test]
async fn cancellation_stops_partial_download_and_preserves_unrelated_files() {
    let fixture = Fixture::start().await;
    fixture.serve_release();
    let client = fixture.client();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        bounded(client.check(&cancel)).await.err(),
        Some(FetchError::Cancelled)
    );
    assert!(fixture.requests.lock().unwrap().is_empty());
    let release = fixture.release(&client).await;
    let gate = Arc::new(Gate::default());
    fixture.route(
        "/package",
        Reply {
            gate: Some(gate),
            ..Reply::body(fixture.content.clone())
        },
    );
    let cache = tempfile::tempdir().unwrap();
    let sentinel = cache.path().join("keep.txt");
    std::fs::write(&sentinel, "unrelated").unwrap();
    let cancel = CancellationToken::new();
    let (progress, mut latest) = watch::channel(DownloadProgress::default());
    let operation = client.download(
        release.clone(),
        PackageFormat::Nsis,
        cache.path(),
        &cancel,
        Some(&progress),
    );
    tokio::pin!(operation);
    bounded(async {
        loop {
            tokio::select! {
                result = &mut operation => panic!("download ended before cancellation: {:?}", result.err()),
                changed = latest.changed() => { changed.unwrap(); }
            }
            if latest.borrow().received > 0 { break; }
        }
    }).await;
    cancel.cancel();
    assert_eq!(
        bounded(&mut operation).await.err(),
        Some(FetchError::Cancelled)
    );
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "unrelated");
    assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 1);
    fixture.route("/package", Reply::body(fixture.content.clone()));
    let staged = bounded(client.download(
        release,
        PackageFormat::Nsis,
        cache.path(),
        &CancellationToken::new(),
        None,
    ))
    .await
    .unwrap();
    drop(staged);
    assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn release_expiring_during_download_is_rejected_after_transfer_and_cleaned() {
    let fixture = Fixture::start().await;
    fixture.serve_release();
    let mut client = fixture.client();
    let now = Arc::new(AtomicU64::new(NOW));
    let clock = now.clone();
    client.now = Arc::new(move || clock.load(Ordering::SeqCst));
    let release = fixture.release(&client).await;
    let gate = Arc::new(Gate::default());
    fixture.route(
        "/package",
        Reply {
            gate: Some(gate.clone()),
            ..Reply::body(fixture.content.clone())
        },
    );
    let cache = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let operation = client.download(release, PackageFormat::Nsis, cache.path(), &cancel, None);
    tokio::pin!(operation);
    bounded(async {
        tokio::select! {
            result = &mut operation => panic!("download did not wait: {:?}", result.err()),
            _ = gate.entered.notified() => {}
        }
    })
    .await;
    now.store(NOW + 3600, Ordering::SeqCst);
    gate.release.notify_one();
    assert_eq!(
        bounded(&mut operation).await.err(),
        Some(UpdateError::Time.into())
    );
    assert!(empty(cache.path()));
}

#[test]
fn verification_cancellation_returns_a_terminal_read_error() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut reader = CancelRead {
        inner: io::Cursor::new(b"fixture"),
        cancel: &cancel,
    };
    assert_ne!(
        reader.read(&mut [0; 8]).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
}

#[tokio::test]
async fn total_deadline_still_applies_after_response_headers_arrive() {
    let fixture = Fixture::start().await;
    fixture.route(
        "/manifest",
        Reply {
            gate: Some(Arc::new(Gate::default())),
            ..Reply::body(vec![b'x'; 4096])
        },
    );
    let client = fixture.client();
    let cancel = CancellationToken::new();
    let result: Result<(), FetchError> = bounded(async {
        let mut response = client
            .request(
                &client.source.manifest_url,
                Duration::from_millis(100),
                &cancel,
            )
            .await?;
        while chunk(&mut response, &cancel).await?.is_some() {}
        Ok(())
    })
    .await;
    assert_eq!(result, Err(FetchError::Network));
}
