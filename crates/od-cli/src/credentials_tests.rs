//! Real HTTP and SQLite with an injected keychain; CI never modifies the OS store.

#[path = "credentials_tests/ftp.rs"]
mod ftp;

use super::*;
use od_core::engine::Engine;
use od_core::model::{NewTask, TaskOptions, TaskState};
use od_core::protocol::Response;
use od_core::secrets::{SecretError, SecretId, SecretStore};
use od_http::test_server::{ServerConfig, TestServer, content_byte};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct FixtureSecrets(Mutex<BTreeMap<SecretId, zeroize::Zeroizing<Vec<u8>>>>);

impl SecretStore for FixtureSecrets {
    fn put(&self, id: &SecretId, value: &[u8]) -> Result<(), SecretError> {
        self.0
            .lock()
            .unwrap()
            .insert(id.clone(), zeroize::Zeroizing::new(value.to_vec()));
        Ok(())
    }
    fn get(&self, id: &SecretId) -> Result<zeroize::Zeroizing<Vec<u8>>, SecretError> {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(SecretError::Missing)
    }
    fn delete(&self, id: &SecretId) -> Result<(), SecretError> {
        self.0.lock().unwrap().remove(id);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_proxy_credentials_and_routing_survive_restart_and_are_erased_on_removal() {
    use od_core::proxy::{ProxyConfig, ProxyLoginInput};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let origin = TestServer::start(ServerConfig::default()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let proxy = tokio::spawn(async move {
        let mut accepted = 0;
        let mut rejected = 0;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
                assert!(head.len() <= 32 * 1024);
            }
            let head = String::from_utf8(head).unwrap();
            // Base64 of the synthetic proxy-user:fixture-proxy-password pair.
            if head.to_ascii_lowercase().contains("proxy-authorization:")
                && head.contains("cHJveHktdXNlcjpmaXh0dXJlLXByb3h5LXBhc3N3b3Jk")
            {
                accepted += 1;
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                stream.write_all(&[123; 4096]).await.unwrap();
            } else {
                rejected += 1;
                stream.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            }
        }
        (accepted, rejected)
    });
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(&directory.path().join("profile")).unwrap();
    let vault = Arc::new(FixtureSecrets::default());
    let make_engine = || {
        Engine::with_secret_store(
            paths.clone(),
            Arc::new(od_service::HttpDriver::default()),
            vault.clone(),
        )
        .unwrap()
    };
    let engine = make_engine();
    let Response::ProxyLogin { login } = engine
        .handle
        .execute(Command::PutProxyLogin {
            login: ProxyLoginInput {
                endpoint: endpoint.clone(),
                username: "proxy-user".into(),
                password: SecretText::new("fixture-proxy-password".into()),
            },
        })
        .await
        .unwrap()
    else {
        panic!("proxy login expected")
    };
    let Response::Settings { mut settings } =
        engine.handle.execute(Command::GetSettings).await.unwrap()
    else {
        panic!("settings expected")
    };
    settings.proxy = ProxyConfig::parse(&endpoint).unwrap();
    engine
        .handle
        .execute(Command::UpdateSettings { settings })
        .await
        .unwrap();
    stop(engine).await;
    assert!(
        !String::from_utf8_lossy(&std::fs::read(paths.database()).unwrap())
            .contains("fixture-proxy-password")
    );
    let engine = make_engine();
    for (name, expected) in [
        ("proxied.bin", TaskState::Completed),
        ("no-password.bin", TaskState::Failed),
    ] {
        let Response::Task { task } = engine
            .handle
            .execute(Command::AddTask {
                task: NewTask {
                    interactive_name: false,
                    category_id: None,
                    source: origin.url.to_string(),
                    save_dir: directory.path().join("downloads"),
                    file_name: Some(name.into()),
                    options: None,
                    headers: Default::default(),
                    start: true,
                },
            })
            .await
            .unwrap()
        else {
            panic!("task expected")
        };
        assert_eq!(task.options.proxy, ProxyConfig::parse(&endpoint).unwrap());
        let task = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let Response::Task { task } = engine
                    .handle
                    .execute(Command::Info { id: task.id })
                    .await
                    .unwrap()
                else {
                    panic!("task expected")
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
            assert_eq!(
                std::fs::read(directory.path().join("downloads").join(name)).unwrap(),
                vec![123; 4096]
            );
            engine
                .handle
                .execute(Command::RemoveProxyLogin { id: login.id })
                .await
                .unwrap();
        } else {
            assert_eq!(
                task.error_code.as_deref(),
                Some("proxy_authentication_failed")
            );
        }
    }
    stop(engine).await;
    assert!(vault.0.lock().unwrap().is_empty());
    assert_eq!(origin.stats.requests.load(Ordering::SeqCst), 0);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), proxy)
            .await
            .unwrap()
            .unwrap(),
        (1, 1)
    );
}

async fn stop(engine: Engine) {
    engine.handle.execute(Command::Shutdown).await.unwrap();
    tokio::task::spawn_blocking(move || engine.join())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_session_headers_support_real_segmented_download_and_engine_restart() {
    const SIZE: u64 = 16 * 1024 * 1024;
    let headers: RequestHeaders = serde_json::from_str(
        r#"{"Cookie":"session=synthetic-cookie-secret","X-Api-Key":"synthetic-cookie-secret"}"#,
    )
    .unwrap();
    let server = TestServer::start(ServerConfig {
        size: SIZE,
        per_connection_bps: Some(2 * 1024 * 1024),
        required_headers: headers.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(&directory.path().join("profile")).unwrap();
    let downloads = directory.path().join("downloads");
    let vault = Arc::new(FixtureSecrets::default());
    let engine = Engine::with_secret_store(
        paths.clone(),
        Arc::new(od_service::HttpDriver::default()),
        vault.clone(),
    )
    .unwrap();
    let added = engine
        .handle
        .execute(Command::AddTask {
            task: NewTask {
                interactive_name: false,
                category_id: None,
                source: server.url.to_string(),
                save_dir: downloads.clone(),
                file_name: Some("session.bin".into()),
                options: Some(TaskOptions {
                    connections: Some(4),
                    no_proxy: true,
                    ..Default::default()
                }),
                headers,
                start: true,
            },
        })
        .await
        .unwrap();
    assert!(
        !serde_json::to_string(&added)
            .unwrap()
            .contains("synthetic-cookie-secret")
    );
    let Response::Task { task } = added else {
        panic!("unexpected reply")
    };
    let id = task.id;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Response::Task { task } =
                engine.handle.execute(Command::Info { id }).await.unwrap()
            else {
                panic!("unexpected reply")
            };
            assert_ne!(task.state, TaskState::Failed);
            if task.done_bytes >= 1024 * 1024 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let Response::Task { task } = engine.handle.execute(Command::Pause { id }).await.unwrap()
    else {
        panic!("unexpected reply")
    };
    assert_eq!(task.state, TaskState::Paused);
    assert!(task.has_request_headers);
    stop(engine).await;
    assert!(
        !String::from_utf8_lossy(&std::fs::read(paths.database()).unwrap())
            .contains("synthetic-cookie-secret")
    );
    let engine = Engine::with_secret_store(
        paths,
        Arc::new(od_service::HttpDriver::default()),
        vault.clone(),
    )
    .unwrap();
    engine.handle.execute(Command::Start { id }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let Response::Task { task } =
                engine.handle.execute(Command::Info { id }).await.unwrap()
            else {
                panic!("unexpected reply")
            };
            assert_ne!(task.state, TaskState::Failed);
            if task.state == TaskState::Completed {
                assert!(!task.has_request_headers);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    stop(engine).await;
    assert!(vault.0.lock().unwrap().is_empty());
    assert_eq!(server.stats.rejected_credentials.load(Ordering::SeqCst), 0);
    assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
    assert!(server.stats.requests.load(Ordering::SeqCst) >= 4);
    let bytes = std::fs::read(downloads.join("session.bin")).unwrap();
    assert_eq!(bytes.len() as u64, SIZE);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(offset, &byte)| byte == content_byte(offset as u64))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_site_passwords_authenticate_after_restart_and_rejections_remain_task_failures() {
    use od_http::test_server::{AuthConfig, AuthScheme};
    for scheme in [
        AuthScheme::Basic,
        AuthScheme::Digest {
            algorithm: "SHA-256".into(),
            qop: Some("auth".into()),
        },
    ] {
        let server = TestServer::start(ServerConfig {
            size: 2 * 1024 * 1024,
            authentication: Some(AuthConfig {
                scheme,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::in_directory(&directory.path().join("profile")).unwrap();
        let vault = Arc::new(FixtureSecrets::default());
        let create_engine = || {
            Engine::with_secret_store(
                paths.clone(),
                Arc::new(od_service::HttpDriver::default()),
                vault.clone(),
            )
            .unwrap()
        };
        let engine = create_engine();
        let mut login_ids = Vec::new();
        for (prefix, password) in [
            (server.url.join("/").unwrap(), "incorrect-root-password"),
            (server.url.clone(), "fixture-password"),
        ] {
            let Response::SiteLogin { login } = engine
                .handle
                .execute(Command::PutSiteLogin {
                    login: SiteLoginInput {
                        url_prefix: prefix.to_string(),
                        username: "fixture-user".into(),
                        password: SecretText::new(password.into()),
                    },
                })
                .await
                .unwrap()
            else {
                panic!("site login expected")
            };
            login_ids.push(login.id);
        }
        stop(engine).await;
        let engine = create_engine();
        let mut failed_id = 0;
        for (name, state) in [
            ("accepted.bin", TaskState::Completed),
            ("rejected.bin", TaskState::Failed),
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
                            connections: Some(3),
                            no_proxy: true,
                            max_retries: 0,
                            ..Default::default()
                        }),
                        headers: Default::default(),
                        start: true,
                    },
                })
                .await
                .unwrap()
            else {
                panic!("task expected")
            };
            let id = task.id;
            let task = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let Response::Task { task } =
                        engine.handle.execute(Command::Info { id }).await.unwrap()
                    else {
                        panic!("task expected")
                    };
                    if matches!(task.state, TaskState::Completed | TaskState::Failed) {
                        break task;
                    }
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(task.state, state);
            if state == TaskState::Completed {
                let bytes = std::fs::read(directory.path().join("downloads").join(name)).unwrap();
                assert_eq!(bytes.len(), 2 * 1024 * 1024);
                assert!(
                    bytes
                        .iter()
                        .enumerate()
                        .all(|(offset, &value)| value == content_byte(offset as u64))
                );
                engine
                    .handle
                    .execute(Command::RemoveSiteLogin { id: login_ids[1] })
                    .await
                    .unwrap();
            } else {
                assert_eq!(task.error_code.as_deref(), Some("authentication_failed"));
                failed_id = id;
            }
        }
        stop(engine).await;
        let engine = create_engine();
        let Response::Task { task } = engine
            .handle
            .execute(Command::Info { id: failed_id })
            .await
            .unwrap()
        else {
            panic!("task expected")
        };
        assert_eq!(task.error_code.as_deref(), Some("authentication_failed"));
        engine
            .handle
            .execute(Command::RemoveSiteLogin { id: login_ids[0] })
            .await
            .unwrap();
        stop(engine).await;
        assert!(vault.0.lock().unwrap().is_empty());
    }
}
