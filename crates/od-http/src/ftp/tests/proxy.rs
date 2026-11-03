use super::*;
use crate::ftp::proxy_test_server::{Config as ProxyOptions, TestProxy};
use od_core::proxy::{ProxyConfig, ProxyCredentials};

fn credentials(endpoint: &str, correct: bool) -> ProxyCredentials {
    ProxyCredentials {
        endpoint: endpoint.to_owned(),
        username: "fixture-proxy-user".into(),
        password: SecretText::new(
            if correct {
                "fixture-proxy-secret"
            } else {
                "fixture-wrong-secret"
            }
            .into(),
        ),
    }
}

fn proxy_options() -> ProxyOptions {
    ProxyOptions {
        credentials: Some(("fixture-proxy-user".into(), "fixture-proxy-secret".into())),
        ..Default::default()
    }
}

#[tokio::test]
async fn ftp_and_ftps_route_control_and_data_through_http_https_and_socks_proxies() {
    for secure in [false, true] {
        for kind in ["http", "https", "socks5", "socks5h"] {
            for epsv in [true, false] {
                let (origin_tls, origin_trust) = tls();
                let (proxy_tls, proxy_trust) = tls();
                let size = 3 * MIB + 13;
                let mut server = TestServer::start(Config {
                    size,
                    epsv,
                    spoof_pasv_ip: !epsv,
                    tls: secure.then_some(origin_tls),
                    credentials: Some(("fixture-site-user".into(), "fixture-site-secret".into())),
                    ..Default::default()
                })
                .await
                .unwrap();
                let local_dns = kind == "socks5";
                server
                    .url
                    .set_host(Some(if secure || local_dns {
                        "localhost"
                    } else {
                        "origin.invalid"
                    }))
                    .unwrap();
                let proxy = TestProxy::start(ProxyOptions {
                    socks: kind.starts_with("socks5"),
                    tls: (kind == "https").then_some(proxy_tls),
                    ..proxy_options()
                })
                .await
                .unwrap();
                let endpoint = proxy.endpoint.replace("socks5h://", &format!("{kind}://"));
                let client = Downloader::configured(
                    Arc::default(),
                    &ProxyConfig::parse(&endpoint).unwrap(),
                    Some(&credentials(&endpoint, true)),
                )
                .unwrap()
                .with_proxy_tls_config(proxy_trust)
                .with_tls_config(origin_trust)
                .with_site_login(SiteCredentials {
                    url_prefix: server.url.join("/").unwrap().to_string(),
                    username: "fixture-site-user".into(),
                    password: SecretText::new("fixture-site-secret".into()),
                });
                let directory = tempfile::tempdir().unwrap();
                let destination = directory.path().join("tunnel.bin");
                run(&client, &server, &destination, &options(2))
                    .await
                    .unwrap_or_else(|error| {
                        panic!("{kind} secure={secure} epsv={epsv}: {error:#}")
                    });
                assert_content(&destination, size);
                let targets = proxy.stats.targets.lock().unwrap();
                assert!(
                    targets.len() >= 5,
                    "both control and data must use the proxy"
                );
                assert!(
                    targets
                        .iter()
                        .any(|(_, _, port)| Some(*port) != server.url.port())
                );
                assert!(targets.iter().all(|(atyp, host, _)| if local_dns {
                    matches!(atyp, 1 | 4) && host.parse::<std::net::IpAddr>().unwrap().is_loopback()
                } else {
                    *atyp == 3 && host == server.url.host_str().unwrap()
                }));
                assert_eq!(
                    proxy.stats.authenticated.load(Ordering::SeqCst),
                    targets.len()
                );
                assert_eq!(proxy.stats.rejected.load(Ordering::SeqCst), 0);
                assert_eq!(server.stats.tls_data.load(Ordering::SeqCst) > 0, secure);
            }
        }
    }
}

#[tokio::test]
async fn ftp_proxy_authentication_data_denial_and_untrusted_proxy_tls_never_fall_back() {
    for socks in [false, true] {
        for reject_data in [false, true] {
            let mut server = TestServer::start(Config {
                size: MIB + 3,
                ..Default::default()
            })
            .await
            .unwrap();
            server.url.set_host(Some("origin.invalid")).unwrap();
            let proxy = TestProxy::start(ProxyOptions {
                socks,
                reject_data,
                control_port: server.url.port().unwrap(),
                ..proxy_options()
            })
            .await
            .unwrap();
            let client = Downloader::configured(
                Arc::default(),
                &ProxyConfig::parse(&proxy.endpoint).unwrap(),
                Some(&credentials(&proxy.endpoint, reject_data)),
            )
            .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let destination = directory.path().join("denied.bin");
            let error = run(&client, &server, &destination, &options(1))
                .await
                .unwrap_err();
            assert!(!format!("{error:#?}").contains("fixture-"));
            assert!(!destination.exists());
            assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
            assert!(proxy.stats.rejected.load(Ordering::SeqCst) > 0);
            if !reject_data {
                assert!(matches!(
                    error.downcast_ref::<TransferError>(),
                    Some(TransferError::ProxyAuthentication)
                ));
            }
        }
    }
    let server = TestServer::start(Config::default()).await.unwrap();
    let (acceptor, _) = tls();
    let (_, wrong_trust) = tls();
    let proxy = TestProxy::start(ProxyOptions {
        tls: Some(acceptor),
        ..Default::default()
    })
    .await
    .unwrap();
    let client = Downloader::configured(
        Arc::default(),
        &ProxyConfig::parse(&proxy.endpoint).unwrap(),
        None,
    )
    .unwrap()
    .with_proxy_tls_config(wrong_trust);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("untrusted.bin");
    let error = run(&client, &server, &destination, &options(1))
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<TransferError>(),
        Some(TransferError::Tls)
    ));
    assert_eq!(server.stats.logins.load(Ordering::SeqCst), 0);
    assert!(!destination.exists());
}

#[tokio::test]
async fn ftp_proxy_handshake_is_bounded_and_cancellation_releases_the_entire_pair() {
    let server = TestServer::start(Config {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    for response in [
        b"not HTTP\r\n\r\n".to_vec(),
        vec![b'a'; 32 * 1024 + 1],
        b"HTTP/1.1 407 Denied\r\nX-Secret: fixture-response-secret\r\n\r\n".to_vec(),
    ] {
        let proxy = TestProxy::start(ProxyOptions {
            response_override: Some(response),
            ..Default::default()
        })
        .await
        .unwrap();
        let client = Downloader::configured(
            Arc::default(),
            &ProxyConfig::parse(&proxy.endpoint).unwrap(),
            None,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("bad-proxy.bin");
        let error = run(&client, &server, &destination, &options(1))
            .await
            .unwrap_err();
        assert!(!format!("{error:#?}").contains("fixture-"));
        assert!(!destination.exists());
        assert_eq!(server.stats.logins.load(Ordering::SeqCst), 0);
    }
    let stalled = TestProxy::start(ProxyOptions {
        stall: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let budget = Arc::new(ConnectionBudget::new(2, 2));
    let client = Downloader::configured(
        budget.clone(),
        &ProxyConfig::parse(&stalled.endpoint).unwrap(),
        None,
    )
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("cancelled.bin");
    let cancel = CancellationToken::new();
    let cancellation = cancel.clone();
    let job = tokio::spawn(async move {
        client
            .download(
                &server.url,
                &destination,
                &options(1),
                Arc::default(),
                cancellation,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while stalled.stats.accepted.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), job)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Outcome::Cancelled { .. }
    ));
    let next = TestServer::start(Config {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    let destination = directory.path().join("next.bin");
    run(&Downloader::new(budget), &next, &destination, &options(1))
        .await
        .unwrap();
    assert_content(&destination, MIB);
}
