//! Exercise the real CLI, background controller, IPC and HTTP checkpoint files.

#[path = "managed_tasks/source_refresh.rs"]
mod source_refresh;

#[path = "managed_tasks/response_names.rs"]
mod response_names;

#[path = "managed_tasks/completion.rs"]
mod completion;

#[path = "managed_tasks/proxy.rs"]
mod proxy;

#[path = "managed_tasks/ftp.rs"]
mod ftp;

#[path = "managed_tasks/ftp_proxy.rs"]
mod ftp_proxy;

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;

use od_core::PROTOCOL_VERSION;
use od_core::protocol::{Command as EngineCommand, CommandEnvelope, CommandError, ReplyEnvelope};
use od_http::download::{META_SUFFIX, sidecar};
use od_http::test_server::{ServerConfig, TestServer, content_byte};
use od_platform::ipc::{self, Endpoint};
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};

const MIB: u64 = 1024 * 1024;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restores_host_cooldown_and_persists_further_backoff() {
    use od_core::settings::AppPaths;
    use od_core::store::TaskStore;
    use od_http::test_server::Fault;
    let mut server = TestServer::start(ServerConfig {
        size: 64 * 1024,
        faulty: 0..2,
        fault: Fault::Unavailable,
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_query(Some("token=acceptance-secret"));
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let downloads = directory.path().join("downloads");
    let mut child = daemon(&paths.data_dir).await;
    let added = json(
        client(&paths.data_dir)
            .args([
                "add",
                server.url.as_str(),
                "--retries",
                "0",
                "--no-proxy",
                "--dir",
            ])
            .arg(&downloads)
            .args(["--name", "cooldown.bin"]),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    wait_state(&paths.data_dir, &id, "failed").await;
    stop(&paths.data_dir, &mut child).await;
    {
        let store = TaskStore::open(&paths.database()).unwrap();
        let profiles = store.host_profiles().unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].host, "127.0.0.1");
        assert_eq!(profiles[0].cap_connections, Some(2));
    }
    let mut child = daemon(&paths.data_dir).await;
    json(client(&paths.data_dir).args(["resume", &id])).await;
    wait_state(&paths.data_dir, &id, "failed").await;
    stop(&paths.data_dir, &mut child).await;
    {
        let store = TaskStore::open(&paths.database()).unwrap();
        assert_eq!(store.host_profiles().unwrap()[0].cap_connections, Some(1));
    }
    let mut child = daemon(&paths.data_dir).await;
    json(client(&paths.data_dir).args(["resume", &id])).await;
    wait_state(&paths.data_dir, &id, "completed").await;
    stop(&paths.data_dir, &mut child).await;
    let data = std::fs::read(downloads.join("cooldown.bin")).unwrap();
    assert_eq!(data.len(), 64 * 1024);
    assert!(
        data.iter()
            .enumerate()
            .all(|(offset, &byte)| byte == content_byte(offset as u64))
    );
}

fn client(profile: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_od-cli"));
    command
        .arg("--data-dir")
        .arg(profile)
        .arg("--no-start")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", "od_http=debug")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

async fn json(command: &mut Command) -> Value {
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .expect("CLI command timed out")
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("acceptance-secret"));
    assert!(output.status.success(), "CLI failed: {stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("acceptance-secret"));
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn daemon(profile: &Path) -> Child {
    let mut child = client(profile)
        .arg("daemon")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let endpoint = Endpoint::for_directory(profile).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let mut error = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    stderr.read_to_string(&mut error).await.unwrap();
                }
                panic!("daemon exited before readiness: {status}: {error}");
            }
            if endpoint.connect().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("daemon did not expose its endpoint");
    child
}

async fn stop(profile: &Path, child: &mut Child) {
    json(client(profile).arg("shutdown")).await;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    let mut error = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        stderr.read_to_string(&mut error).await.unwrap();
    }
    assert!(!error.contains("acceptance-secret"));
}

async fn wait_checkpoint(path: &Path, minimum: u64) -> u64 {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(bytes) = tokio::fs::read(path).await {
                let metadata: Value = serde_json::from_slice(&bytes).unwrap();
                let saved = metadata["segments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|segment| {
                        segment["done"].as_u64().unwrap() - segment["start"].as_u64().unwrap()
                    })
                    .sum::<u64>();
                if saved >= minimum {
                    return saved;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("durable checkpoint did not advance")
}

async fn wait_state(profile: &Path, id: &str, expected: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let response = json(client(profile).args(["info", id])).await;
            if response["task"]["state"] == expected {
                return response;
            }
            assert_ne!(response["task"]["state"], "failed", "{response}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("persistent task did not reach its expected state")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_task_pauses_survives_daemon_crash_and_resumes() {
    let server = TestServer::start(ServerConfig {
        size: 12 * MIB,
        per_connection_bps: Some(MIB),
        ..ServerConfig::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let downloads = directory.path().join("downloads");
    let mut child = daemon(&profile).await;
    let url = format!("{}?token=acceptance-secret", server.url);
    let added = json(
        client(&profile)
            .args(["add", &url, "--connections", "2", "--no-proxy", "--dir"])
            .arg(&downloads),
    )
    .await;
    let id = added["task"]["id"].as_i64().unwrap().to_string();
    let destination = downloads.join(added["task"]["file_name"].as_str().unwrap());
    let metadata = sidecar(&destination, META_SUFFIX);
    wait_checkpoint(&metadata, 2 * MIB).await;
    let paused = json(client(&profile).args(["pause", &id])).await;
    assert_eq!(paused["task"]["state"], "paused");
    let saved = wait_checkpoint(&metadata, 2 * MIB).await;
    assert!(!destination.exists());
    json(client(&profile).args(["resume", &id])).await;
    wait_checkpoint(&metadata, saved + 2 * MIB).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    while server.stats.open_connections.load(Ordering::SeqCst) != 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut child = daemon(&profile).await;
    let recovered = json(client(&profile).args(["info", &id])).await;
    assert_eq!(recovered["task"]["state"], "paused");
    assert_eq!(recovered["task"]["error_code"], "interrupted");
    json(client(&profile).args(["resume", &id])).await;
    let completed = wait_state(&profile, &id, "completed").await;
    assert_eq!(completed["task"]["done_bytes"], 12 * MIB);
    let bytes = std::fs::read(&destination).unwrap();
    assert_eq!(bytes.len() as u64, 12 * MIB);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| *byte == content_byte(index as u64))
    );
    assert!(!metadata.exists());
    assert!(server.stats.if_range_requests.load(Ordering::SeqCst) > 0);
    json(client(&profile).args(["remove", &id])).await;
    assert!(destination.exists());
    assert!(
        json(client(&profile).arg("list")).await["tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        json(client(&profile).args(["list", "--all"])).await["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        json(client(&profile).args(["restore", &id])).await["task"]["state"],
        "completed"
    );
    json(client(&profile).args(["remove", &id, "--delete-files"])).await;
    assert!(!destination.exists());
    assert_eq!(
        json(client(&profile).args(["restore", &id])).await["task"]["state"],
        "paused"
    );
    stop(&profile, &mut child).await;
}

async fn raw_reply(endpoint: &Endpoint, bytes: &[u8]) -> ReplyEnvelope {
    let mut stream = endpoint.connect().await.unwrap();
    ipc::write_packet(&mut stream, bytes, ipc::MAX_COMMAND_BYTES)
        .await
        .unwrap();
    let bytes = ipc::read_packet(&mut stream, ipc::MAX_REPLY_BYTES)
        .await
        .unwrap();
    stream.write_all(&[0]).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_clients_do_not_mutate_or_stop_the_engine() {
    let directory = tempfile::tempdir().unwrap();
    let mut child = daemon(directory.path()).await;
    let endpoint = Endpoint::for_directory(directory.path()).unwrap();
    let bytes = serde_json::to_vec(&CommandEnvelope {
        v: PROTOCOL_VERSION + 1,
        command: EngineCommand::GetSettings,
    })
    .unwrap();
    assert_eq!(
        raw_reply(&endpoint, &bytes).await.result.unwrap_err(),
        CommandError::Version
    );
    assert_eq!(
        raw_reply(&endpoint, b"{invalid").await.result.unwrap_err(),
        CommandError::InvalidRequest
    );
    let mut stream = endpoint.connect().await.unwrap();
    stream
        .write_all(&((ipc::MAX_COMMAND_BYTES + 1) as u32).to_le_bytes())
        .await
        .unwrap();
    let mut byte = [0];
    let closed = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
        .await
        .unwrap();
    assert!(closed.is_err() || closed.unwrap() == 0);
    drop(stream);
    assert!(
        json(client(directory.path()).arg("list")).await["tasks"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let duplicate = client(directory.path())
        .arg("daemon")
        .output()
        .await
        .unwrap();
    assert!(!duplicate.status.success());
    stop(directory.path(), &mut child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_starts_a_hidden_engine_for_queued_tasks() {
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_od-cli"));
            command
                .arg("--data-dir")
                .arg(&self.0)
                .args(["--no-start", "shutdown"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                command.creation_flags(0x0800_0000);
            }
            let _ = command.status();
        }
    }
    let directory = tempfile::Builder::new()
        .prefix("od auto-start \u{540E}\u{53F0} ")
        .tempdir()
        .unwrap();
    let _cleanup = Cleanup(directory.path().to_owned());
    let mut command = Command::new(env!("CARGO_BIN_EXE_od-cli"));
    command
        .arg("--data-dir")
        .arg(directory.path())
        .args([
            "add",
            "https://example.test/queued.zip?token=acceptance-secret",
            "--queued",
            "--dir",
        ])
        .arg(directory.path().join("downloads"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let added = json(&mut command).await;
    assert_eq!(added["task"]["state"], "paused");
    let listed = json(client(directory.path()).arg("list")).await;
    assert_eq!(listed["tasks"][0]["id"], added["task"]["id"]);
    json(client(directory.path()).arg("shutdown")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idm_can_add_silently_and_start_the_default_queue() {
    let server = TestServer::start(ServerConfig {
        size: 128 * 1024,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let mut child = daemon(directory.path()).await;
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        client(directory.path())
            .args([
                "/D",
                server.url.as_str(),
                "/a",
                "/n",
                "/f",
                "idm file.bin",
                "/p",
            ])
            .arg(directory.path().join("download directory"))
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let tasks = json(client(directory.path()).arg("list")).await;
    assert_eq!(tasks["tasks"][0]["state"], "paused");
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    let id = tasks["tasks"][0]["id"].as_i64().unwrap().to_string();
    json(client(directory.path()).arg("/s")).await;
    wait_state(directory.path(), &id, "completed").await;
    let bytes = std::fs::read(directory.path().join("download directory/idm file.bin")).unwrap();
    assert_eq!(bytes.len(), 128 * 1024);
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(offset, &byte)| byte == content_byte(offset as u64))
    );
    stop(directory.path(), &mut child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_published_before_database_completion_requires_valid_proof() {
    use od_core::files::{RECEIPT_SUFFIX, prepare_completion, sibling};
    use od_core::model::{NewTask, TaskState};
    use od_core::settings::AppPaths;
    use od_core::store::TaskStore;

    for changed_file in [false, true] {
        let server = TestServer::start(ServerConfig {
            size: 4096,
            ..Default::default()
        })
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths::in_directory(&directory.path().join("profile")).unwrap();
        let mut store = TaskStore::open(&paths.database()).unwrap();
        let task = store
            .add(
                NewTask {
                    interactive_name: false,
                    category_id: None,
                    source: server.url.to_string(),
                    save_dir: directory.path().join("downloads"),
                    file_name: Some("published.bin".into()),
                    options: None,
                    headers: Default::default(),
                    start: true,
                },
                1,
            )
            .unwrap();
        store.transition(task.id, TaskState::Running, 2).unwrap();
        let destination = task.destination();
        let part = sibling(&destination, ".odpart");
        let data: Vec<u8> = (0..4096).map(content_byte).collect();
        std::fs::write(&part, &data).unwrap();
        prepare_completion(&part, &destination, &task.source).unwrap();
        std::fs::rename(&part, &destination).unwrap();
        if changed_file {
            std::fs::write(&destination, vec![0; 4096]).unwrap();
        }
        drop(store);
        // These are the durable artifacts left by a crash immediately after publication.
        let mut child = daemon(&paths.data_dir).await;
        let id = task.id.to_string();
        assert_eq!(
            json(client(&paths.data_dir).args(["info", &id])).await["task"]["state"],
            "paused"
        );
        json(client(&paths.data_dir).args(["resume", &id])).await;
        if changed_file {
            let failed = wait_state(&paths.data_dir, &id, "failed").await;
            assert_eq!(failed["task"]["error_code"], "destination_exists");
            assert_eq!(std::fs::read(&destination).unwrap(), vec![0; 4096]);
        } else {
            wait_state(&paths.data_dir, &id, "completed").await;
            assert_eq!(std::fs::read(&destination).unwrap(), data);
            assert!(!sibling(&destination, RECEIPT_SUFFIX).exists());
        }
        assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
        stop(&paths.data_dir, &mut child).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_independent_cli_process_cannot_write_a_leased_destination() {
    let server = TestServer::start(ServerConfig {
        size: 4096,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("leased.bin");
    let _lease = od_core::files::DestinationLease::acquire(&destination).unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        client(directory.path())
            .args(["http", server.url.as_str(), "--out"])
            .arg(&destination)
            .arg("--no-proxy")
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
    assert!(!destination.exists());
}
