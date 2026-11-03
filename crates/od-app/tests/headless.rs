//! Exercise the actual desktop executable without initializing a native window.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use od_core::model::TaskState;
use od_core::protocol::{Command, Event, Response};
use od_core::settings::AppPaths;
use od_http::test_server::{ServerConfig, TestServer, content_byte};
use od_platform::ipc::Endpoint;
use od_service::Client;
use od_service::desktop::{DesktopSession, DesktopStartup};
use tokio::process::{Child, Command as Process};

fn process(profile: &Path) -> Process {
    let mut process = Process::new(env!("CARGO_BIN_EXE_oddlydownloader"));
    process
        .arg("--data-dir")
        .arg(profile)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_PROXY", "127.0.0.1,localhost")
        .kill_on_drop(true);
    #[cfg(windows)]
    process.creation_flags(0x0800_0000);
    process
}

async fn finished(process: &mut Process) {
    let output = tokio::time::timeout(Duration::from_secs(20), process.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "application failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("acceptance-private"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("acceptance-private"));
}

async fn ready(profile: &Path, child: &mut Child) -> Client {
    let client = Client::Remote(Endpoint::for_directory(profile).unwrap());
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "application exited before readiness"
            );
            if client.execute(Command::GetSettings).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    client
}

async fn next(events: &async_channel::Receiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_entry_downloads_through_the_shared_service_and_exits_cleanly() {
    let server = TestServer::start(ServerConfig {
        size: 512 * 1024,
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    let downloads = directory.path().join("downloads");
    let source = format!("{}?token=acceptance-private", server.url);
    let mut child = process(&paths.data_dir)
        .arg("--headless")
        .arg(&source)
        .arg("--dir")
        .arg(&downloads)
        .args(["--name", "下载.bin", "--queued"])
        .spawn()
        .unwrap();
    let client = ready(&paths.data_dir, &mut child).await;
    let events = client.subscribe().await.unwrap();
    let task = loop {
        match next(&events).await {
            Event::Snapshot { tasks, .. } if !tasks.is_empty() => break tasks[0].clone(),
            Event::TaskAdded { task } => break *task,
            _ => {}
        }
    };
    assert_eq!(task.state, TaskState::Paused);
    assert!(!task.source.contains("acceptance-private"));
    client
        .execute(Command::Start { id: task.id })
        .await
        .unwrap();
    loop {
        if let Event::TaskChanged { task } = next(&events).await {
            assert_ne!(
                task.state,
                TaskState::Failed,
                "download failed: {:?}",
                task.error_code
            );
            if task.state == TaskState::Completed {
                break;
            }
        }
    }
    client.execute(Command::Shutdown).await.unwrap();
    assert!(matches!(
        next(&events).await,
        Event::EngineStopped { clean: true }
    ));
    assert!(
        tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let data = std::fs::read(downloads.join("下载.bin")).unwrap();
    assert_eq!(data.len(), 512 * 1024);
    assert!(
        data.iter()
            .enumerate()
            .all(|(offset, &byte)| byte == content_byte(offset as u64))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_process_forwards_native_and_idm_arguments_without_opening_a_window() {
    let directory = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_directory(directory.path()).unwrap();
    // Owning the real desktop lease guarantees both child invocations take the
    // secondary, non-graphical branch. The test never calls a GUI entry point.
    let DesktopStartup::Primary(desktop) = DesktopSession::open(paths.clone()).await.unwrap()
    else {
        panic!("expected primary lease");
    };
    let events = desktop.client.subscribe().await.unwrap();
    assert!(matches!(next(&events).await, Event::Snapshot { .. }));
    finished(
        process(&paths.data_dir)
            .arg("https://example.test/native?token=acceptance-private")
            .arg("--dir")
            .arg(directory.path())
            .args(["--name", "native.bin", "--queued"]),
    )
    .await;
    assert!(
        matches!(next(&events).await, Event::TaskAdded { task } if task.file_name == "native.bin" && task.state == TaskState::Paused)
    );
    assert!(matches!(next(&events).await, Event::ShowWindow));
    finished(
        process(&paths.data_dir)
            .args([
                "/d",
                "https://example.test/idm?token=acceptance-private",
                "/p",
            ])
            .arg(directory.path())
            .args(["/f", "队列 file.bin", "/n", "/a"]),
    )
    .await;
    assert!(
        matches!(next(&events).await, Event::TaskAdded { task } if task.file_name == "队列 file.bin" && task.state == TaskState::Paused)
    );
    let Response::Tasks { tasks } = desktop
        .client
        .execute(Command::List {
            include_removed: true,
        })
        .await
        .unwrap()
    else {
        panic!("missing tasks");
    };
    assert_eq!(tasks.len(), 2);
    assert!(
        events.try_recv().is_err(),
        "silent invocation raised a window"
    );
    drop(events);
    desktop.finish().await.unwrap();
}

#[tokio::test]
async fn invalid_launch_arguments_are_rejected_without_echoing_secrets() {
    let directory = tempfile::tempdir().unwrap();
    let output = process(directory.path())
        .args([
            "--headless",
            "https://user:acceptance-private@example.test/file",
        ])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("acceptance-private"));
    assert!(
        std::fs::read_dir(directory.path())
            .unwrap()
            .next()
            .is_none()
    );
}
