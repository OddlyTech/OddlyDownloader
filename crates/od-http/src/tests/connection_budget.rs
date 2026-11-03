use super::*;
use crate::Downloader;
use crate::budget::ConnectionBudget;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_downloads_share_their_host_budget_and_still_complete_exactly() {
    let server = TestServer::start(ServerConfig {
        size: 4 * MIB,
        per_connection_bps: Some(4 * MIB),
        ..Default::default()
    })
    .await
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first.bin");
    let second = directory.path().join("second.bin");
    let third = directory.path().join("third.bin");
    let downloader = Downloader::new(client().unwrap(), Arc::new(ConnectionBudget::new(3, 2)));
    // Complete each response here. A split intentionally cancels the old response,
    // whose peer can continue counting it until the TCP close reaches its write loop.
    let options = DownloadOptions {
        min_split: 8 * MIB,
        ..options(8)
    };
    let (left, middle, right) = tokio::join!(
        downloader.download(
            &server.url,
            &first,
            &options,
            Arc::new(Progress::default()),
            CancellationToken::new()
        ),
        downloader.download(
            &server.url,
            &second,
            &options,
            Arc::new(Progress::default()),
            CancellationToken::new()
        ),
        downloader.download(
            &server.url,
            &third,
            &options,
            Arc::new(Progress::default()),
            CancellationToken::new()
        ),
    );
    left.unwrap();
    middle.unwrap();
    right.unwrap();
    assert_content(&first, 4 * MIB);
    assert_content(&second, 4 * MIB);
    assert_content(&third, 4 * MIB);
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 3);
    assert_eq!(server.stats.max_active_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cancelled_probe_waiting_for_a_slot_never_sends_a_request() {
    let server = TestServer::start(ServerConfig::default()).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let budget = Arc::new(ConnectionBudget::new(1, 1));
    let _busy = budget
        .acquire(&server.url, &CancellationToken::new())
        .await
        .unwrap();
    let downloader = Downloader::new(client().unwrap(), budget);
    let cancel = CancellationToken::new();
    let cancelled = cancel.clone();
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancelled.cancel();
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        downloader.download(
            &server.url,
            &directory.path().join("waiting.bin"),
            &options(4),
            Arc::new(Progress::default()),
            cancel,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    timer.await.unwrap();
    assert!(matches!(outcome, Outcome::Cancelled { completed: 0 }));
    assert_eq!(server.stats.requests.load(Ordering::SeqCst), 0);
}
