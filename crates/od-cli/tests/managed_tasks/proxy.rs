use super::*;

async fn proxy_daemon(profile: &Path, endpoint: &str, bypass: &str) -> Child {
    let mut command = client(profile);
    // The environment belongs only to this child; no process-global mutation.
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ] {
        command.env_remove(name);
    }
    let mut child = command
        .arg("daemon")
        .env("HTTP_PROXY", endpoint)
        .env("NO_PROXY", bypass)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let ipc = Endpoint::for_directory(profile).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            assert!(child.try_wait().unwrap().is_none());
            if ipc.connect().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    child
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_cli_applies_system_direct_and_persisted_manual_proxy_choices() {
    let mut origin = TestServer::start(ServerConfig {
        size: 128 * 1024,
        ..Default::default()
    })
    .await
    .unwrap();
    let proxy = TestServer::start(ServerConfig {
        size: 64 * 1024,
        ..Default::default()
    })
    .await
    .unwrap();
    origin.url.set_query(Some("token=acceptance-secret"));
    let endpoint = proxy.url.join("/").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    // An empty bypass lets Windows' static list fill the gap.
    let mut child = proxy_daemon(&profile, endpoint.as_str(), "fixture-bypass.invalid").await;
    for (name, argument, value, expected_bytes) in [
        ("system.bin", "--proxy", Some("system"), 64 * 1024),
        ("direct.bin", "--proxy", Some("direct"), 128 * 1024),
        ("legacy.bin", "--no-proxy", None, 128 * 1024),
    ] {
        let mut command = client(&profile);
        command
            .args([
                "add",
                origin.url.as_str(),
                "--name",
                name,
                "--connections",
                "1",
                "--dir",
            ])
            .arg(&downloads)
            .arg(argument);
        if let Some(value) = value {
            command.arg(value);
        }
        let added = json(&mut command).await;
        let id = added["task"]["id"].as_i64().unwrap().to_string();
        wait_state(&profile, &id, "completed").await;
        let bytes = std::fs::read(downloads.join(name)).unwrap();
        assert_eq!(bytes.len(), expected_bytes);
        assert!(
            bytes
                .iter()
                .enumerate()
                .all(|(offset, &value)| value == content_byte(offset as u64))
        );
    }
    json(client(&profile).args(["settings", "--proxy", endpoint.as_str()])).await;
    let added = json(
        client(&profile)
            .args([
                "add",
                origin.url.as_str(),
                "--queued",
                "--name",
                "persisted.bin",
                "--dir",
            ])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    assert_eq!(added["task"]["options"]["proxy"]["mode"], "manual");
    json(client(&profile).args(["settings", "--proxy", "direct"])).await;
    stop(&profile, &mut child).await;
    let mut child = daemon(&profile).await;
    json(client(&profile).args(["resume", &id])).await;
    wait_state(&profile, &id, "completed").await;
    let bytes = std::fs::read(downloads.join("persisted.bin")).unwrap();
    assert_eq!(bytes.len(), 64 * 1024);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(offset, &value)| value == content_byte(offset as u64))
    );
    let invalid = client(&profile)
        .args([
            "settings",
            "--proxy",
            "http://user:acceptance-secret@127.0.0.1:1",
        ])
        .output()
        .await
        .unwrap();
    assert!(!invalid.status.success());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("acceptance-secret"));
    stop(&profile, &mut child).await;
    let mut child = proxy_daemon(&profile, endpoint.as_str(), "127.0.0.1,localhost").await;
    let bypassed = json(
        client(&profile)
            .args([
                "add",
                origin.url.as_str(),
                "--proxy",
                "system",
                "--name",
                "bypassed.bin",
                "--dir",
            ])
            .arg(&downloads),
    )
    .await;
    let id = bypassed["task"]["id"].as_i64().unwrap().to_string();
    wait_state(&profile, &id, "completed").await;
    let bytes = std::fs::read(downloads.join("bypassed.bin")).unwrap();
    assert_eq!(bytes.len(), 128 * 1024);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(offset, &value)| value == content_byte(offset as u64))
    );
    stop(&profile, &mut child).await;
    assert_eq!(proxy.stats.requests.load(Ordering::SeqCst), 2);
    assert_eq!(origin.stats.requests.load(Ordering::SeqCst), 3);
}
