use super::*;
use crate::Downloader;
use crate::budget::ConnectionBudget;
use crate::test_server::{AuthConfig, AuthScheme};
use od_core::secrets::{SecretText, SiteCredentials};

fn login(url: &url::Url, password: &str) -> SiteCredentials {
    SiteCredentials {
        url_prefix: url.join("/").unwrap().to_string(),
        username: "fixture-user".into(),
        password: SecretText::new(password.into()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn basic_and_digest_algorithms_authenticate_real_segmented_downloads() {
    let mut schemes = vec![AuthScheme::Basic];
    schemes.extend(
        [
            "MD5",
            "SHA-256",
            "SHA-512-256",
            "MD5-sess",
            "SHA-256-sess",
            "SHA-512-256-sess",
        ]
        .map(|algorithm| AuthScheme::Digest {
            algorithm: algorithm.into(),
            qop: Some("auth".into()),
        }),
    );
    schemes.push(AuthScheme::Digest {
        algorithm: "SHA-256".into(),
        qop: Some("auth-int".into()),
    });
    schemes.push(AuthScheme::Digest {
        algorithm: "MD5".into(),
        qop: None,
    });
    for scheme in schemes {
        let server = TestServer::start(ServerConfig {
            size: 2 * MIB + 7,
            per_connection_bps: Some(8 * MIB),
            authentication: Some(AuthConfig {
                scheme,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("authenticated.bin");
        let downloader = Downloader::new(client().unwrap(), Arc::new(ConnectionBudget::default()))
            .with_site_login(login(&server.url, "fixture-password"))
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            downloader.download(
                &server.url,
                &destination,
                &options(4),
                Arc::new(Progress::default()),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_content(&destination, 2 * MIB + 7);
        assert_eq!(server.stats.auth_challenges.load(Ordering::SeqCst), 1);
        assert_eq!(server.stats.rejected_credentials.load(Ordering::SeqCst), 0);
        assert!(server.stats.authenticated_requests.load(Ordering::SeqCst) >= 2);
    }
}

#[tokio::test]
async fn stale_nonce_releases_the_single_connection_slot_before_retrying() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        authentication: Some(AuthConfig {
            scheme: AuthScheme::Digest {
                algorithm: "SHA-256".into(),
                qop: Some("auth".into()),
            },
            stale_once: true,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await
    .unwrap();
    let budget = Arc::new(ConnectionBudget::new(1, 1));
    let downloader = Downloader::new(client().unwrap(), budget.clone())
        .with_site_login(login(&server.url, "fixture-password"))
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("stale.bin");
    tokio::time::timeout(
        Duration::from_secs(10),
        downloader.download(
            &server.url,
            &destination,
            &options(1),
            Arc::new(Progress::default()),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_content(&destination, MIB);
    assert_eq!(server.stats.auth_challenges.load(Ordering::SeqCst), 2);
    assert_eq!(server.stats.rejected_credentials.load(Ordering::SeqCst), 0);
    let _permit = tokio::time::timeout(
        Duration::from_secs(2),
        budget.acquire(&server.url, &CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn wrong_credentials_stop_after_one_challenge_and_leave_no_published_file() {
    for scheme in [
        AuthScheme::Basic,
        AuthScheme::Digest {
            algorithm: "SHA-256".into(),
            qop: Some("auth".into()),
        },
    ] {
        let server = TestServer::start(ServerConfig {
            authentication: Some(AuthConfig {
                scheme,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        let downloader = Downloader::new(client().unwrap(), Arc::new(ConnectionBudget::new(1, 1)))
            .with_site_login(login(&server.url, "synthetic-wrong-password"))
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("rejected.bin");
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            downloader.download(
                &server.url,
                &destination,
                &DownloadOptions {
                    max_retries: 20,
                    ..options(4)
                },
                Arc::new(Progress::default()),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<crate::TransferError>(),
            Some(crate::TransferError::Authentication)
        ));
        assert!(!format!("{error:?}").contains("synthetic-wrong-password"));
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 2);
        assert!(!destination.exists());
    }
}

#[tokio::test]
async fn manual_authorization_takes_precedence_over_a_saved_site_password() {
    use base64::Engine as _;
    let server = TestServer::start(ServerConfig {
        size: MIB,
        authentication: Some(AuthConfig::default()),
        ..Default::default()
    })
    .await
    .unwrap();
    let headers = od_core::secrets::RequestHeaders(std::collections::BTreeMap::from([(
        "Authorization".into(),
        SecretText::new(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("fixture-user:fixture-password")
        )),
    )]));
    let downloader = Downloader::new(client().unwrap(), Arc::new(ConnectionBudget::default()))
        .with_request_headers(&server.url, headers)
        .unwrap()
        .with_site_login(login(&server.url, "wrong-password"))
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("manual.bin");
    downloader
        .download(
            &server.url,
            &destination,
            &options(1),
            Arc::new(Progress::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_content(&destination, MIB);
    assert_eq!(server.stats.auth_challenges.load(Ordering::SeqCst), 0);
}

async fn read_head(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt as _;
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        bytes.push(byte[0]);
        assert!(bytes.len() < 16 * 1024);
    }
    String::from_utf8(bytes).unwrap()
}

async fn redirect_return(cross_origin: bool) {
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = url::Url::parse(&format!(
        "http://{}/private/start",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = if cross_origin {
        url::Url::parse(&format!(
            "http://{}/bounce",
            target_listener.local_addr().unwrap()
        ))
        .unwrap()
    } else {
        source.join("/public").unwrap()
    };
    let return_url = source.clone();
    let target_task = tokio::spawn(async move {
        if !cross_origin {
            return;
        }
        let (mut stream, _) = target_listener.accept().await.unwrap();
        let request = read_head(&mut stream).await;
        assert!(!request.contains("Basic "));
        stream.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {return_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    });
    let return_url = source.clone();
    let source_task = tokio::spawn(async move {
        for step in 0..if cross_origin { 4 } else { 5 } {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_head(&mut stream).await;
            assert_eq!(
                request.contains("Basic "),
                step == 1 || step == 2,
                "credential scope at step {step}"
            );
            let response = match step {
                0 => "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                2 => format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                3 if !cross_origin => format!("HTTP/1.1 302 Found\r\nLocation: {return_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                _ => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into(),
            };
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let client = client().unwrap();
    let mut credentials = login(&source, "fixture-password");
    credentials.url_prefix = source.join("/private").unwrap().to_string();
    let transport = crate::transport::Transport {
        client: client.clone(),
        budget: Arc::new(ConnectionBudget::new(1, 1)),
        control: None,
        headers: None,
        authentication: Some(Arc::new(
            crate::auth::Authentication::new(credentials).unwrap(),
        )),
        connector_proxy_auth: false,
    };
    for _ in 0..2 {
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            transport.send(client.get(source.clone()), &CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        drop(response);
    }
    source_task.await.unwrap();
    target_task.await.unwrap();
}

#[tokio::test]
async fn credentials_stay_removed_after_cross_origin_and_out_of_prefix_return_redirects() {
    redirect_return(true).await;
    redirect_return(false).await;
}
