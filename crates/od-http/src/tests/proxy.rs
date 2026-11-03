use super::*;
use crate::Downloader;
use crate::budget::ConnectionBudget;
use od_core::proxy::{ProxyConfig, ProxyCredentials};
use od_core::secrets::SecretText;

mod fixture;
use fixture::{Kind, Proxy, header, tls_config};

#[tokio::test]
async fn http_https_and_socks_proxies_download_with_isolated_proxy_credentials() {
    for kind in [Kind::Http, Kind::Https, Kind::Socks] {
        let server = TestServer::start(ServerConfig {
            size: MIB + 17,
            ..Default::default()
        })
        .await
        .unwrap();
        let upstream = server.url.socket_addrs(|| None).unwrap()[0];
        let proxy = Proxy::start(kind, upstream, true, false).await;
        // .invalid is interpreted by the fixture proxy, never by public DNS.
        let url = url::Url::parse("http://origin.invalid/file.bin?signature=synthetic").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("proxy.bin");
        tokio::time::timeout(
            Duration::from_secs(10),
            proxy.downloader(true, true).download(
                &url,
                &destination,
                &options(3),
                Arc::new(Progress::default()),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_content(&destination, MIB + 17);
        assert_eq!(proxy.stats.rejected.load(Ordering::SeqCst), 0);
        assert_eq!(
            server
                .stats
                .received_proxy_authorization
                .load(Ordering::SeqCst),
            0
        );
        if matches!(kind, Kind::Socks) {
            assert!(
                proxy
                    .stats
                    .destinations
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|(kind, name)| *kind == 3 && name == "origin.invalid")
            );
        } else {
            assert!(!proxy.stats.heads.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn socks_local_dns_uses_an_ip_and_direct_mode_does_not_contact_a_proxy() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let proxy = Proxy::start(
        Kind::Socks,
        server.url.socket_addrs(|| None).unwrap()[0],
        false,
        false,
    )
    .await;
    let endpoint = proxy.endpoint.replace("socks5h:", "socks5:");
    let mut url = server.url.clone();
    url.set_host(Some("localhost")).unwrap();
    let directory = tempfile::tempdir().unwrap();
    for (name, config) in [
        ("socks.bin", ProxyConfig::parse(&endpoint).unwrap()),
        ("direct.bin", ProxyConfig::Direct),
    ] {
        let downloader = Downloader::configured(
            crate::client_builder(),
            Arc::new(ConnectionBudget::default()),
            &config,
            None,
        )
        .unwrap();
        downloader
            .download(
                &url,
                &directory.path().join(name),
                &options(1),
                Arc::new(Progress::default()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_content(&directory.path().join(name), MIB);
    }
    let destinations = proxy.stats.destinations.lock().unwrap();
    assert_eq!(destinations.len(), 1);
    assert!([1, 4].contains(&destinations[0].0));
}

#[tokio::test]
async fn proxy_authorization_survives_a_cross_origin_redirect_while_origin_headers_do_not() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let proxy = Proxy::start(
        Kind::Http,
        server.url.socket_addrs(|| None).unwrap()[0],
        true,
        true,
    )
    .await;
    let url = url::Url::parse("http://first-origin.invalid/redirect").unwrap();
    let headers = serde_json::from_str(r#"{"Cookie":"origin-only-secret"}"#).unwrap();
    let downloader = proxy
        .downloader(true, true)
        .with_request_headers(&url, headers)
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("redirect.bin");
    downloader
        .download(
            &url,
            &destination,
            &options(1),
            Arc::new(Progress::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_content(&destination, MIB);
    let heads = proxy.stats.heads.lock().unwrap();
    assert_eq!(heads.len(), 2);
    assert!(heads[0].contains("origin-only-secret"));
    assert!(!heads[1].contains("origin-only-secret"));
    assert!(
        heads.iter().all(
            |head| header(head, "proxy-authorization").is_some_and(|v| v.starts_with("Basic "))
        )
    );
    assert_eq!(
        server
            .stats
            .received_proxy_authorization
            .load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn untrusted_https_proxy_and_wrong_proxy_password_fail_without_publishing() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    for kind in [Kind::Http, Kind::Https, Kind::Socks] {
        let proxy = Proxy::start(
            kind,
            server.url.socket_addrs(|| None).unwrap()[0],
            true,
            false,
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("failed.bin");
        let mut credentials = proxy.credentials();
        credentials.password = SecretText::new("fixture-wrong-secret".into());
        let mut builder = crate::client_builder();
        if let Some(cert) = &proxy.certificate {
            builder = builder.add_root_certificate(cert.clone());
        }
        let downloader = Downloader::configured(
            builder,
            Arc::new(ConnectionBudget::default()),
            &ProxyConfig::parse(&proxy.endpoint).unwrap(),
            Some(&credentials),
        )
        .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            downloader.download(
                &server.url,
                &destination,
                &DownloadOptions {
                    max_retries: 0,
                    ..options(1)
                },
                Arc::new(Progress::default()),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(!format!("{error:?}").contains("fixture-wrong-secret"));
        assert!(!destination.exists());
        assert_eq!(proxy.stats.rejected.load(Ordering::SeqCst), 1);
        if matches!(kind, Kind::Https) {
            let result = proxy
                .downloader(true, false)
                .download(
                    &server.url,
                    &destination,
                    &DownloadOptions {
                        max_retries: 0,
                        ..options(1)
                    },
                    Arc::new(Progress::default()),
                    CancellationToken::new(),
                )
                .await;
            assert!(result.is_err());
            assert!(!destination.exists());
            assert_eq!(proxy.stats.heads.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn https_destination_uses_an_authenticated_connect_tunnel_and_validates_origin_tls() {
    use tokio::net::{TcpListener, TcpStream};
    let server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let upstream = server.url.socket_addrs(|| None).unwrap()[0];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (acceptor, certificate) = tls_config();
    let tls_server = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                result = listener.accept() => {
                    let Ok((socket, _)) = result else { break; };
                    let acceptor = acceptor.clone();
                    connections.spawn(async move {
                        let Ok(mut stream) = acceptor.accept(socket).await else { return; };
                        let mut destination = TcpStream::connect(upstream).await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut destination).await;
                    });
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    });
    let proxy = Proxy::start(Kind::Http, address, true, false).await;
    let url = url::Url::parse(&format!("https://{address}/file.bin")).unwrap();
    let config = ProxyConfig::parse(&proxy.endpoint).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let downloader = Downloader::configured(
        crate::client_builder().add_root_certificate(certificate),
        Arc::new(ConnectionBudget::default()),
        &config,
        Some(&proxy.credentials()),
    )
    .unwrap();
    let destination = directory.path().join("tunnel.bin");
    let result = downloader
        .download(
            &url,
            &destination,
            &options(2),
            Arc::new(Progress::default()),
            CancellationToken::new(),
        )
        .await;
    let rejected = proxy
        .downloader(true, false)
        .download(
            &url,
            &directory.path().join("untrusted.bin"),
            &DownloadOptions {
                max_retries: 0,
                ..options(1)
            },
            Arc::new(Progress::default()),
            CancellationToken::new(),
        )
        .await;
    tls_server.abort();
    result.unwrap();
    assert!(rejected.is_err());
    assert_content(&destination, MIB);
    assert_eq!(
        server
            .stats
            .received_proxy_authorization
            .load(Ordering::SeqCst),
        0
    );
    assert!(
        proxy
            .stats
            .heads
            .lock()
            .unwrap()
            .iter()
            .all(|head| head.starts_with("CONNECT "))
    );
}
