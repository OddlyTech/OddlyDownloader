use super::*;
use od_http::ftp::test_server::{Config, TestServer as FtpServer, fill};

async fn logged_daemon(profile: &Path, log: &Path) -> Child {
    let mut child = client(profile)
        .arg("daemon")
        .env("RUST_LOG", "trace")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(log).unwrap())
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

async fn disconnected(server: &FtpServer) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while server.stats.active_controls.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_tasks_survive_pause_and_daemon_crash_without_exposing_control_logs() {
    let size = 12 * MIB;
    let mut server = FtpServer::start(Config {
        size,
        bytes_per_second: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_path("/中文 下载.bin");
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let first_log = directory.path().join("first.log");
    let second_log = directory.path().join("second.log");
    let mut child = logged_daemon(&profile, &first_log).await;
    let added = json(
        client(&profile)
            .args([
                "add",
                server.url.as_str(),
                "--connections",
                "2",
                "--no-proxy",
                "--dir",
            ])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    let destination = downloads.join(added["task"]["file_name"].as_str().unwrap());
    assert_eq!(destination.file_name().unwrap(), "中文 下载.bin");
    let checkpoint = sidecar(&destination, META_SUFFIX);
    wait_checkpoint(&checkpoint, 2 * MIB).await;
    let paused = json(client(&profile).args(["pause", &id])).await;
    assert_eq!(paused["task"]["state"], "paused");
    let paused_saved = wait_checkpoint(&checkpoint, 2 * MIB).await;
    disconnected(&server).await;
    let wire_at_resume = server.stats.sent.load(Ordering::SeqCst);
    json(client(&profile).args(["resume", &id])).await;
    wait_checkpoint(&checkpoint, paused_saved + 2 * MIB).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    disconnected(&server).await;
    let crash_saved = wait_checkpoint(&checkpoint, paused_saved + 2 * MIB).await;
    assert!(crash_saved < size);
    let metadata: Value = serde_json::from_slice(&std::fs::read(&checkpoint).unwrap()).unwrap();
    assert_eq!(metadata["ftp"]["checksum"]["algorithm"], "sha256");
    let mut child = logged_daemon(&profile, &second_log).await;
    let task = json(client(&profile).args(["info", &id])).await;
    assert_eq!(task["task"]["state"], "paused");
    assert_eq!(task["task"]["error_code"], "interrupted");
    json(client(&profile).args(["resume", &id])).await;
    let completed = wait_state(&profile, &id, "completed").await;
    assert_eq!(completed["task"]["done_bytes"], size);
    let mut expected = vec![0; size as usize];
    fill(0, &mut expected, 0);
    assert_eq!(std::fs::read(&destination).unwrap(), expected);
    disconnected(&server).await;
    let wire = server.stats.sent.load(Ordering::SeqCst) - wire_at_resume;
    assert!(
        wire.saturating_sub(size - paused_saved) <= 2 * MIB + 2 * MIB,
        "FTP crash caused excessive retransmission: {wire}"
    );
    assert!(!checkpoint.exists());
    assert!(!od_core::files::sibling(&destination, od_core::files::RECEIPT_SUFFIX).exists());
    assert!(
        server
            .stats
            .rest_offsets
            .lock()
            .unwrap()
            .iter()
            .any(|offset| *offset > 1)
    );
    stop(&profile, &mut child).await;
    for path in [first_log, second_log] {
        let log = std::fs::read_to_string(path).unwrap();
        for secret in ["PASS ", "CC OUT", "CC IN", "oddlydownloader@"] {
            assert!(!log.contains(secret));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ftp_tasks_reject_http_headers_and_can_publish_empty_files() {
    let server = FtpServer::start(Config {
        size: 0,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let mut child = daemon(&profile).await;
    let headers = directory.path().join("headers.json");
    std::fs::write(&headers, br#"{"Cookie":"acceptance-secret"}"#).unwrap();
    let rejected = client(&profile)
        .args(["add", server.url.as_str(), "--no-proxy", "--headers-file"])
        .arg(&headers)
        .arg("--dir")
        .arg(&downloads)
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("acceptance-secret"));
    assert!(
        json(client(&profile).arg("list")).await["tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    let added = json(
        client(&profile)
            .args(["add", server.url.as_str(), "--no-proxy", "--dir"])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    let complete = wait_state(&profile, &id, "completed").await;
    assert_eq!(complete["task"]["done_bytes"], 0);
    assert_eq!(complete["task"]["total_bytes"], 0);
    assert_eq!(
        std::fs::metadata(downloads.join(complete["task"]["file_name"].as_str().unwrap()))
            .unwrap()
            .len(),
        0
    );
    stop(&profile, &mut child).await;
}
