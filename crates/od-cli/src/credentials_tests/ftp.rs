use super::*;
use od_core::proxy::{ProxyConfig, ProxyLoginInput};
use od_http::ftp::proxy_test_server::{Config as ProxyOptions, TestProxy};
use od_http::ftp::test_server::{Config, TestServer as FtpServer, fill};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_site_and_proxy_credentials_remain_separate_after_restart() {
    const SIZE: u64 = 3 * 1024 * 1024 + 23;
    let mut server = FtpServer::start(Config {
        size: SIZE,
        credentials: Some(("fixture-site-user".into(), "fixture-site-secret".into())),
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_path("/private/file.bin");
    server.url.set_host(Some("origin.invalid")).unwrap();
    let proxy = TestProxy::start(ProxyOptions {
        credentials: Some(("fixture-proxy-user".into(), "fixture-proxy-secret".into())),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(&directory.path().join("profile")).unwrap();
    let vault = Arc::new(FixtureSecrets::default());
    let create = || {
        Engine::with_secret_store(
            paths.clone(),
            Arc::new(od_service::HttpDriver::default()),
            vault.clone(),
        )
        .unwrap()
    };
    let engine = create();
    let Response::SiteLogin { login: site } = engine
        .handle
        .execute(Command::PutSiteLogin {
            login: SiteLoginInput {
                url_prefix: server.url.join("/private/").unwrap().to_string(),
                username: "fixture-site-user".into(),
                password: SecretText::new("fixture-site-secret".into()),
            },
        })
        .await
        .unwrap()
    else {
        panic!("site login expected");
    };
    let Response::ProxyLogin { login: proxy_login } = engine
        .handle
        .execute(Command::PutProxyLogin {
            login: ProxyLoginInput {
                endpoint: proxy.endpoint.clone(),
                username: "fixture-proxy-user".into(),
                password: SecretText::new("fixture-proxy-secret".into()),
            },
        })
        .await
        .unwrap()
    else {
        panic!("proxy login expected");
    };
    stop(engine).await;
    let database = std::fs::read(paths.database()).unwrap();
    for secret in ["fixture-site-secret", "fixture-proxy-secret"] {
        assert!(!String::from_utf8_lossy(&database).contains(secret));
    }
    let engine = create();
    for (name, expected) in [
        ("valid.bin", TaskState::Completed),
        ("missing-proxy.bin", TaskState::Failed),
    ] {
        let Response::Task { task } = engine
            .handle
            .execute(Command::AddTask {
                task: NewTask {
                    interactive_name: false,
                    category_id: None,
                    source: server.url.to_string(),
                    save_dir: directory.path().join("downloads"),
                    file_name: Some(name.into()),
                    options: Some(TaskOptions {
                        connections: Some(2),
                        max_retries: 0,
                        proxy: ProxyConfig::parse(&proxy.endpoint).unwrap(),
                        ..Default::default()
                    }),
                    headers: Default::default(),
                    start: true,
                },
            })
            .await
            .unwrap()
        else {
            panic!("task expected");
        };
        let id = task.id;
        let task = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let Response::Task { task } =
                    engine.handle.execute(Command::Info { id }).await.unwrap()
                else {
                    panic!("task expected");
                };
                if matches!(task.state, TaskState::Completed | TaskState::Failed) {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(task.state, expected);
        if expected == TaskState::Completed {
            let mut bytes = vec![0; SIZE as usize];
            fill(0, &mut bytes, 0);
            assert_eq!(
                std::fs::read(directory.path().join("downloads").join(name)).unwrap(),
                bytes
            );
            assert!(proxy.stats.authenticated.load(Ordering::SeqCst) >= 5);
            engine
                .handle
                .execute(Command::RemoveProxyLogin { id: proxy_login.id })
                .await
                .unwrap();
        } else {
            assert_eq!(
                task.error_code.as_deref(),
                Some("proxy_authentication_failed")
            );
        }
    }
    engine
        .handle
        .execute(Command::RemoveSiteLogin { id: site.id })
        .await
        .unwrap();
    stop(engine).await;
    assert!(vault.0.lock().unwrap().is_empty());
}
