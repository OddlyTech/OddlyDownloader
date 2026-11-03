use super::*;
use od_http::ftp::proxy_test_server::{Config as ProxyConfig, TestProxy};
use od_http::ftp::test_server::{Config, TestServer as FtpServer, fill};

async fn system_daemon(profile: &Path, endpoint: &str, bypass: &str) -> Child {
    let mut command = client(profile);
    for key in [
        "FTP_PROXY",
        "ftp_proxy",
        "FTPS_PROXY",
        "ftps_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        command.env_remove(key);
    }
    let mut child = command
        .arg("daemon")
        .env("FTP_PROXY", endpoint)
        .env("NO_PROXY", bypass)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let endpoint = Endpoint::for_directory(profile).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            assert!(child.try_wait().unwrap().is_none());
            if endpoint.connect().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    child
}

fn content(path: &Path, size: u64) {
    let mut expected = vec![0; size as usize];
    fill(0, &mut expected, 0);
    assert_eq!(std::fs::read(path).unwrap(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_manual_proxy_selection_survives_restart_and_global_setting_changes() {
    for socks in [false, true] {
        let size = 3 * MIB + 7;
        let mut server = FtpServer::start(Config {
            size,
            ..Default::default()
        })
        .await
        .unwrap();
        server.url.set_host(Some("origin.invalid")).unwrap();
        let proxy = TestProxy::start(ProxyConfig {
            socks,
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("profile");
        let downloads = directory.path().join("downloads");
        let mut child = daemon(&profile).await;
        json(client(&profile).args(["settings", "--proxy", &proxy.endpoint])).await;
        let added = json(
            client(&profile)
                .args([
                    "add",
                    server.url.as_str(),
                    "--queued",
                    "--connections",
                    "2",
                    "--dir",
                ])
                .arg(&downloads),
        )
        .await;
        let id = added["task"]["id"].as_i64().unwrap().to_string();
        assert_eq!(added["task"]["options"]["proxy"]["mode"], "manual");
        assert_eq!(proxy.stats.accepted.load(Ordering::SeqCst), 0);
        json(client(&profile).args(["settings", "--proxy", "direct"])).await;
        stop(&profile, &mut child).await;
        let mut child = daemon(&profile).await;
        json(client(&profile).args(["resume", &id])).await;
        let complete = wait_state(&profile, &id, "completed").await;
        content(
            &downloads.join(complete["task"]["file_name"].as_str().unwrap()),
            size,
        );
        assert!(
            proxy
                .stats
                .targets
                .lock()
                .unwrap()
                .iter()
                .any(|(_, _, port)| Some(*port) != server.url.port())
        );
        stop(&profile, &mut child).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_system_proxy_and_no_proxy_apply_to_the_control_and_data_connections() {
    let size = MIB + 11;
    let server = FtpServer::start(Config {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    let proxy = TestProxy::start(ProxyConfig::default()).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let mut proxied = server.url.clone();
    proxied.set_host(Some("origin.invalid")).unwrap();
    let mut child = system_daemon(&profile, &proxy.endpoint, "unrelated.invalid").await;
    let added = json(
        client(&profile)
            .args(["add", proxied.as_str(), "--name", "system.bin", "--dir"])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    wait_state(&profile, &id, "completed").await;
    content(&downloads.join("system.bin"), size);
    stop(&profile, &mut child).await;
    let targets = proxy.stats.targets.lock().unwrap().len();
    assert!(targets >= 3);
    let mut child = system_daemon(&profile, &proxy.endpoint, "127.0.0.0/8").await;
    let added = json(
        client(&profile)
            .args(["add", server.url.as_str(), "--name", "bypass.bin", "--dir"])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    wait_state(&profile, &id, "completed").await;
    content(&downloads.join("bypass.bin"), size);
    assert_eq!(proxy.stats.targets.lock().unwrap().len(), targets);
    stop(&profile, &mut child).await;
}
