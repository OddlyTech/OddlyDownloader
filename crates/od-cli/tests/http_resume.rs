//! Kill the actual CLI process; cooperative cancellation cannot cover this.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;

use od_http::download::{META_SUFFIX, PART_SUFFIX, sidecar};
use od_http::test_server::{ServerConfig, TestServer, content_byte};
use tokio::process::Command;

const MIB: u64 = 1024 * 1024;

fn command(url: &str, dest: &Path, connections: usize) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_od-cli"));
    command
        .args(["http", url, "--connections"])
        .arg(connections.to_string())
        .args(["--no-proxy", "--out"])
        .arg(dest)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

fn completed(meta: &serde_json::Value) -> u64 {
    meta["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|segment| segment["done"].as_u64().unwrap() - segment["start"].as_u64().unwrap())
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_process_resumes_with_bounded_retransmission() {
    for connections in [1, 4, 8] {
        crash_resume(connections).await;
    }
}

async fn crash_resume(connections: usize) {
    tokio::time::timeout(Duration::from_secs(90), async {
        let size = 24 * MIB;
        let server = TestServer::start(ServerConfig {
            size,
            per_connection_bps: Some(2 * MIB),
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = match std::env::var_os("OD_TEST_DOWNLOAD_DIR") {
            Some(path) => tempfile::Builder::new().prefix("od-crash-").tempdir_in(path).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let destination = directory.path().join("crash.bin");
        let metadata_path = sidecar(&destination, META_SUFFIX);
        let mut child = command(server.url.as_str(), &destination, connections)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("CLI exited before checkpoint: {status}");
            }
            if let Ok(bytes) = tokio::fs::read(&metadata_path).await {
                // Atomic replacement must never expose a partial JSON document.
                let meta: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if completed(&meta) >= connections as u64 * MIB {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        child.kill().await.unwrap();
        let _ = child.wait().await.unwrap();
        assert!(!destination.exists());
        assert!(sidecar(&destination, PART_SUFFIX).exists());
        let meta: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&metadata_path).await.unwrap()).unwrap();
        let saved = completed(&meta);
        assert!(saved >= connections as u64 * MIB && saved < size);
        while server.stats.open_connections.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let output = command(server.url.as_str(), &destination, connections)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], "completed");
        assert_eq!(report["resumed_bytes"], saved);
        assert_eq!(report["restarted"], false);
        let data = std::fs::read(&destination).unwrap();
        assert_eq!(data.len() as u64, size);
        assert!(
            data.iter()
                .enumerate()
                .all(|(offset, byte)| *byte == content_byte(offset as u64))
        );
        assert!(!metadata_path.exists());
        assert!(!sidecar(&destination, PART_SUFFIX).exists());
        let transferred = server.stats.body_bytes.load(Ordering::SeqCst);
        let repeated = transferred.saturating_sub(size);
        let limit = connections as u64 * MIB + 2 * MIB;
        assert!(
            repeated <= limit,
            "repeated {repeated} of {transferred} bytes; saved {saved}"
        );
        assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
        eprintln!(
            "crash-resume: connections={connections}; saved={saved} bytes; repeated={repeated} bytes; limit={limit} bytes"
        );
    })
    .await
    .expect("crash/resume experiment timed out");
}
