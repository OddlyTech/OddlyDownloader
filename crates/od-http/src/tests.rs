//! End-to-end tests against the local test server.

mod adaptive_transfers;
mod authentication;
mod completion;
mod connection_budget;
mod preview;
mod proxy;
mod replacement;
mod response_consistency;
mod source_refresh;
mod storage_safety;
mod strict_resume;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::download::{META_SUFFIX, PART_SUFFIX};
use crate::test_server::{Fault, ServerConfig, TestServer, content_byte};
use crate::{DownloadOptions, Outcome, Progress, client_builder, download};

const MIB: u64 = 1024 * 1024;

fn client() -> reqwest::Result<reqwest::Client> {
    client_builder().no_proxy().build()
}

fn options(connections: usize) -> DownloadOptions {
    DownloadOptions {
        connections,
        min_split: 256 * 1024,
        max_retries: 5,
        ..Default::default()
    }
}

fn assert_content(path: &Path, size: u64) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(data.len() as u64, size, "file size");
    if let Some(offset) = data
        .iter()
        .enumerate()
        .position(|(i, byte)| *byte != content_byte(i as u64))
    {
        panic!("content differs at offset {offset}");
    }
}

fn sidecar(dest: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

async fn run(
    server: &TestServer,
    dest: &Path,
    connections: usize,
) -> anyhow::Result<(Outcome, Arc<Progress>)> {
    let progress = Arc::new(Progress::default());
    let outcome = download(
        &client()?,
        &server.url,
        dest,
        &options(connections),
        progress.clone(),
        CancellationToken::new(),
    )
    .await?;
    Ok((outcome, progress))
}

#[tokio::test]
async fn ranged_download_uses_several_connections_and_verifies() {
    let size = 6 * MIB + 12345;
    let server = TestServer::start(ServerConfig {
        size,
        per_connection_bps: Some(8 * MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let (outcome, _) = run(&server, &dest, 6).await.unwrap();
    assert_eq!(
        outcome,
        Outcome::Completed {
            bytes: size,
            ranged: true,
            resumed_bytes: 0,
            restarted: false
        }
    );
    assert_content(&dest, size);
    assert!(server.stats.max_open_connections.load(Ordering::SeqCst) > 1);
    assert!(!sidecar(&dest, PART_SUFFIX).exists());
    assert!(!sidecar(&dest, META_SUFFIX).exists());
}

#[tokio::test]
async fn server_without_ranges_falls_back_to_one_stream() {
    let size = 3 * MIB + 7;
    let server = TestServer::start(ServerConfig {
        size,
        accept_ranges: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let (outcome, _) = run(&server, &dest, 8).await.unwrap();
    assert!(matches!(outcome, Outcome::Completed { ranged: false, .. }));
    assert_content(&dest, size);
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dropped_connections_are_retried() {
    let size = 4 * MIB;
    let server = TestServer::start(ServerConfig {
        size,
        // The probe and the next two requests are cut short.
        faulty: 0..3,
        fault: Fault::DropAfter(300 * 1024),
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let (outcome, _) = run(&server, &dest, 4).await.unwrap();
    assert!(matches!(outcome, Outcome::Completed { ranged: true, .. }));
    assert_content(&dest, size);
}

#[tokio::test]
async fn transient_503_on_segment_requests_is_retried() {
    let size = 4 * MIB;
    let server = TestServer::start(ServerConfig {
        size,
        // Request 0 is the probe; the first segment requests get 503.
        faulty: 1..3,
        fault: Fault::Unavailable,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    let (outcome, _) = run(&server, &dest, 4).await.unwrap();
    assert!(matches!(outcome, Outcome::Completed { ranged: true, .. }));
    assert_content(&dest, size);
}

#[tokio::test]
async fn permanent_probe_failure_is_reported_without_retrying() {
    let server = TestServer::start(ServerConfig {
        faulty: 0..1,
        fault: Fault::Forbidden,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let error = run(&server, &dir.path().join("out.bin"), 4)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("403"), "{error:#}");
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transient_probe_failure_is_retried() {
    let server = TestServer::start(ServerConfig {
        size: MIB,
        faulty: 0..1,
        fault: Fault::Unavailable,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    run(&server, &dest, 1).await.unwrap();
    assert_content(&dest, MIB);
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn empty_resource_is_a_valid_download() {
    let server = TestServer::start(ServerConfig {
        size: 0,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("empty.bin");
    let (outcome, _) = run(&server, &dest, 8).await.unwrap();
    assert!(matches!(outcome, Outcome::Completed { bytes: 0, .. }));
    assert_content(&dest, 0);
}

#[tokio::test]
async fn unknown_length_single_stream_finishes_at_eof() {
    let server = TestServer::start(ServerConfig {
        size: MIB + 71,
        accept_ranges: false,
        unknown_length: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("stream.bin");
    let (outcome, _) = run(&server, &dest, 8).await.unwrap();
    assert!(matches!(outcome, Outcome::Completed { ranged: false, .. }));
    assert_content(&dest, MIB + 71);
}

#[tokio::test]
async fn follows_redirects_without_losing_range_support() {
    let mut server = TestServer::start(ServerConfig {
        size: MIB,
        ..Default::default()
    })
    .await
    .unwrap();
    server.url.set_path("/redirect");
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("redirect.bin");
    let (outcome, _) = run(&server, &dest, 2).await.unwrap();
    assert!(matches!(outcome, Outcome::Completed { ranged: true, .. }));
    assert_content(&dest, MIB);
}

#[tokio::test]
async fn rejects_inconsistent_segment_responses() {
    for fault in [
        Fault::WrongRange,
        Fault::ChangedTotal,
        Fault::ChangedValidator,
    ] {
        let server = TestServer::start(ServerConfig {
            size: 4 * MIB,
            per_connection_bps: Some(4 * MIB),
            faulty: 1..100,
            fault,
            ..Default::default()
        })
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("bad.bin");
        assert!(run(&server, &dest, 4).await.is_err(), "accepted {fault:?}");
        assert!(!dest.exists());
    }
}

#[tokio::test]
async fn existing_destination_is_preserved() {
    let server = TestServer::start(ServerConfig::default()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("owned.bin");
    std::fs::write(&dest, b"existing content").unwrap();
    assert!(run(&server, &dest, 4).await.is_err());
    assert_eq!(std::fs::read(dest).unwrap(), b"existing content");
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
}

fn saved_meta(server: &TestServer, size: u64, completed: u64) -> serde_json::Value {
    serde_json::json!({
        "url": server.url.as_str(), "total": size, "etag": "\"v1\"",
        "last_modified": null, "segments": [{"start": 0, "done": completed, "end": size}]
    })
}

#[tokio::test]
async fn corrupt_or_truncated_partial_state_restarts() {
    let size = 256 * 1024;
    let server = TestServer::start(ServerConfig {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    for fault in 0..6 {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("bad-checkpoint.bin");
        let file_len = if fault == 4 { size / 2 } else { size };
        std::fs::write(sidecar(&dest, PART_SUFFIX), vec![0_u8; file_len as usize]).unwrap();
        let mut meta = saved_meta(&server, size, size / 2);
        match fault {
            0 => meta["segments"][0]["start"] = 1.into(),
            1 => meta["segments"][0]["done"] = (size + 1).into(),
            2 => meta["segments"][0]["end"] = (size - 1).into(),
            3 => meta["segments"] = serde_json::json!([]),
            5 => meta["version"] = 999.into(),
            _ => {}
        }
        std::fs::write(
            sidecar(&dest, META_SUFFIX),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
        let (outcome, _) = run(&server, &dest, 2).await.unwrap();
        assert!(matches!(
            outcome,
            Outcome::Completed {
                restarted: true,
                resumed_bytes: 0,
                ..
            }
        ));
        assert_content(&dest, size);
    }
}

#[tokio::test]
async fn complete_checkpoint_is_published_without_downloading_again() {
    let size = MIB;
    let server = TestServer::start(ServerConfig {
        size,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("complete.bin");
    let data: Vec<_> = (0..size).map(content_byte).collect();
    std::fs::write(sidecar(&dest, PART_SUFFIX), data).unwrap();
    std::fs::write(
        sidecar(&dest, META_SUFFIX),
        serde_json::to_vec(&saved_meta(&server, size, size)).unwrap(),
    )
    .unwrap();
    let (outcome, progress) = run(&server, &dest, 4).await.unwrap();
    assert!(
        matches!(outcome, Outcome::Completed { resumed_bytes, restarted: false, .. } if resumed_bytes == size)
    );
    assert_eq!(progress.received.load(Ordering::Relaxed), 0);
    assert_content(&dest, size);
}

#[tokio::test]
async fn unvalidated_partial_state_is_not_resumed() {
    let size = MIB;
    let server = TestServer::start(ServerConfig {
        size,
        etag: String::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("unvalidated.bin");
    std::fs::write(sidecar(&dest, PART_SUFFIX), vec![0_u8; size as usize]).unwrap();
    let mut meta = saved_meta(&server, size, size / 2);
    meta["etag"] = serde_json::Value::Null;
    std::fs::write(
        sidecar(&dest, META_SUFFIX),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();
    let (outcome, _) = run(&server, &dest, 2).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Completed {
            restarted: true,
            resumed_bytes: 0,
            ..
        }
    ));
    assert_content(&dest, size);
}

#[tokio::test]
async fn date_only_legacy_checkpoint_restarts_without_response_date() {
    let size = MIB;
    let modified = "Wed, 21 Oct 2015 07:28:00 GMT";
    let server = TestServer::start(ServerConfig {
        size,
        etag: String::new(),
        last_modified: Some(modified.to_owned()),
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("modified.bin");
    let mut data = vec![0_u8; size as usize];
    crate::test_server::fill_content(0, &mut data[..(size / 2) as usize]);
    std::fs::write(sidecar(&dest, PART_SUFFIX), data).unwrap();
    let mut meta = saved_meta(&server, size, size / 2);
    meta["etag"] = serde_json::Value::Null;
    meta["last_modified"] = modified.into();
    std::fs::write(
        sidecar(&dest, META_SUFFIX),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();
    let legacy = crate::storage::read_meta(&sidecar(&dest, META_SUFFIX)).unwrap();
    assert_eq!(legacy.date, None);
    let (outcome, _) = run(&server, &dest, 1).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Completed {
            restarted: true,
            resumed_bytes: 0,
            ..
        }
    ));
    assert_eq!(server.stats.if_range_requests.load(Ordering::SeqCst), 0);
    assert_content(&dest, size);
}

#[tokio::test]
async fn request_errors_do_not_expose_credentials_or_queries() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let url = url::Url::parse(&format!(
        "http://user-secret:password-secret@{address}/file?token=query-secret"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let error = download(
        &client().unwrap(),
        &url,
        &dir.path().join("out.bin"),
        &DownloadOptions {
            max_retries: 0,
            ..Default::default()
        },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    let diagnostic = format!("{error:#}");
    assert!(!diagnostic.contains("secret"), "{diagnostic}");
    assert!(!diagnostic.contains("http://"), "{diagnostic}");
}

#[tokio::test]
async fn cancelled_download_resumes_without_refetching() {
    let size = 8 * MIB;
    let server = TestServer::start(ServerConfig {
        size,
        per_connection_bps: Some(4 * MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");

    // First run: cancel after roughly a third of the file.
    let progress = Arc::new(Progress::default());
    let cancel = CancellationToken::new();
    let watcher = {
        let progress = progress.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            while progress.completed.load(Ordering::Relaxed) < size / 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        })
    };
    let outcome = download(
        &client().unwrap(),
        &server.url,
        &dest,
        &options(4),
        progress.clone(),
        cancel,
    )
    .await
    .unwrap();
    watcher.await.unwrap();
    let Outcome::Cancelled { completed } = outcome else {
        panic!("expected cancellation, got {outcome:?}");
    };
    assert!(completed >= size / 3 && completed < size);
    assert!(sidecar(&dest, META_SUFFIX).exists());
    let sent_before = server.stats.body_bytes.load(Ordering::SeqCst);

    // Second run picks up the persisted segments.
    let (outcome, _) = run(&server, &dest, 4).await.unwrap();
    let Outcome::Completed {
        resumed_bytes,
        restarted,
        ..
    } = outcome
    else {
        panic!("expected completion, got {outcome:?}");
    };
    assert!(!restarted);
    assert_eq!(resumed_bytes, completed);
    assert_content(&dest, size);
    let sent_after = server.stats.body_bytes.load(Ordering::SeqCst) - sent_before;
    // Only the missing part (plus in-flight slack) is transferred again.
    assert!(
        sent_after < size - completed + 4 * MIB,
        "refetched {sent_after} bytes"
    );
}

#[tokio::test]
async fn changed_resource_restarts_from_scratch() {
    let size = 4 * MIB;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    {
        let server = TestServer::start(ServerConfig {
            size,
            per_connection_bps: Some(2 * MIB),
            ..Default::default()
        })
        .await
        .unwrap();
        let progress = Arc::new(Progress::default());
        let cancel = CancellationToken::new();
        let stopper = {
            let cancel = cancel.clone();
            let progress = progress.clone();
            tokio::spawn(async move {
                while progress.completed.load(Ordering::Relaxed) < MIB {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                cancel.cancel();
            })
        };
        let outcome = download(
            &client().unwrap(),
            &server.url,
            &dest,
            &options(2),
            progress,
            cancel,
        )
        .await
        .unwrap();
        stopper.await.unwrap();
        assert!(matches!(outcome, Outcome::Cancelled { .. }));
    }
    // Same URL path on a new server with a different ETag: the old partial
    // file must not be reused. The new server has a new port, so make the
    // resume metadata point at it to model "same URL, changed content".
    let server = TestServer::start(ServerConfig {
        size,
        etag: "\"v2\"".to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    let meta_path = sidecar(&dest, META_SUFFIX);
    let meta = std::fs::read_to_string(&meta_path).unwrap();
    let old_url = serde_json::from_str::<serde_json::Value>(&meta).unwrap()["url"]
        .as_str()
        .unwrap()
        .to_owned();
    std::fs::write(&meta_path, meta.replace(&old_url, server.url.as_str())).unwrap();

    let (outcome, _) = run(&server, &dest, 4).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Completed {
            ranged: true,
            restarted: true,
            resumed_bytes: 0,
            ..
        }
    ));
    assert_content(&dest, size);
}
